use crate::files::{Args, Workspace, text_result};
use anyhow::{Context, Result, bail, ensure};
use rmcp::model::CallToolResult;
use serde_json::{Value, json};
use std::{
    ffi::OsString,
    os::{
        fd::OwnedFd,
        unix::{net::UnixStream, process::ExitStatusExt},
    },
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::{io::AsyncReadExt, process::Command, time::timeout};
use tokio_util::sync::CancellationToken;

const MAX_OUTPUT: usize = 64 * 1024;

pub async fn execute(
    workspace: &Workspace,
    args: Args,
    resident: bool,
    cancel: CancellationToken,
) -> Result<CallToolResult> {
    let cmd = args.text("cmd")?;
    ensure!(!cmd.trim().is_empty(), "cmd must be nonempty.");
    let time = args.number("timeout_seconds", 30, 120)? as u64;
    let relative = args.optional_text("workdir", ".")?;
    let root = &workspace.root;
    let dir = if relative == "." {
        root.clone()
    } else {
        root.join(workspace.resolve(relative)?)
    };
    ensure!(dir.is_dir(), "workdir must be an existing directory.");
    let result = if resident {
        capture(bubblewrap(root, &dir, cmd)?, time, cancel).await?
    } else {
        docker(root, &dir, cmd, time, cancel).await?
    };
    text_result(result)
}

fn bubblewrap(root: &Path, dir: &Path, shell: &str) -> Result<Command> {
    let helper = std::env::current_exe()?.with_file_name("command-init");
    ensure!(helper.is_file(), "Missing command sandbox helper.");
    let mut cmd = Command::new("/usr/bin/bwrap");
    cmd.env_clear().args([
        "--unshare-all",
        "--unshare-user",
        "--die-with-parent",
        "--new-session",
        "--cap-drop",
        "ALL",
        "--ro-bind",
        "/usr",
        "/usr",
        "--ro-bind",
        "/etc",
        "/etc",
        "--symlink",
        "usr/bin",
        "/bin",
        "--symlink",
        "usr/sbin",
        "/sbin",
        "--symlink",
        "usr/lib",
        "/lib",
    ]);
    if Path::new("/lib64").is_dir() {
        cmd.args(["--symlink", "usr/lib64", "/lib64"]);
    }
    cmd.arg("--ro-bind")
        .arg(helper)
        .arg("/command-init")
        .args([
            "--dev", "/dev", "--size", "67108864", "--tmpfs", "/tmp", "--bind",
        ])
        .arg(root)
        .arg(root)
        .args(["--remount-ro", "/", "--chdir"])
        .arg(dir)
        .args([
            "--clearenv",
            "--setenv",
            "HOME",
            "/tmp",
            "--setenv",
            "PATH",
            "/usr/local/bin:/usr/bin:/bin",
            "--setenv",
            "LANG",
            "C.UTF-8",
            "--",
            "/command-init",
        ])
        .arg(shell);
    Ok(cmd)
}

async fn capture(mut cmd: Command, seconds: u64, cancel: CancellationToken) -> Result<Value> {
    let (read, write) = UnixStream::pair()?;
    read.set_nonblocking(true)?;
    let mut reader = tokio::net::UnixStream::from_std(read)?;
    cmd.kill_on_drop(true)
        .stdin(Stdio::null())
        .stdout(Stdio::from(OwnedFd::from(write.try_clone()?)))
        .stderr(Stdio::from(OwnedFd::from(write)));
    let mut process = cmd.spawn().context("Cannot start the command sandbox")?;
    drop(cmd);
    let mut output = Vec::new();
    let mut truncated = false;
    let finish = async {
        let mut buffer = [0; 8192];
        loop {
            let len = reader.read(&mut buffer).await?;
            if len == 0 {
                break;
            }
            let keep = len.min(MAX_OUTPUT - output.len());
            output.extend_from_slice(&buffer[..keep]);
            truncated |= keep < len;
        }
        process.wait().await
    };
    let result = tokio::select! {
        result = timeout(Duration::from_secs(seconds),finish) => result.ok().transpose()?,
        _ = cancel.cancelled() => None,
    };
    let timed_out = result.is_none();
    let status = match result {
        Some(s) => s,
        None => {
            let _ = process.start_kill();
            process.wait().await?
        }
    };
    ensure!(!cancel.is_cancelled(), "Command cancelled.");
    Ok(
        json!({"exit_code":status.code().or_else(||status.signal().map(|s| -s)),
        "output":String::from_utf8_lossy(&output),"truncated":truncated,"timed_out":timed_out}),
    )
}

// Native-host deployments use an explicitly selected Docker engine. The resident service never opens its socket.
async fn docker(
    root: &Path,
    dir: &Path,
    shell: &str,
    seconds: u64,
    cancel: CancellationToken,
) -> Result<Value> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    let executable = std::env::split_paths(&path)
        .filter(|p| p.is_absolute())
        .map(|p| p.join("docker"))
        .find(|p| p.is_file())
        .context("The local Docker sandbox is unavailable.")?;
    let socket = PathBuf::from(
        std::env::var_os("LOCAL_MCP_DOCKER_SOCKET")
            .unwrap_or_else(|| "/var/run/docker.sock".into()),
    );
    ensure!(
        socket.is_absolute(),
        "Docker socket must be an absolute path."
    );
    let mut endpoint = OsString::from("unix://");
    endpoint.push(socket);
    let home = tempfile::tempdir()?;
    let cli = || {
        let mut cmd = Command::new(&executable);
        cmd.env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", home.path())
            .env("DOCKER_CONFIG", home.path())
            .arg("--host")
            .arg(&endpoint)
            .kill_on_drop(true);
        cmd
    };
    let name = format!("remote-tools-{}", uuid::Uuid::new_v4().simple());
    let path = root
        .to_str()
        .context("Workspace must have a UTF-8 path")?
        .replace('"', "\"\"");
    let mount = format!("type=bind,\"src={path}\",\"dst={path}\",bind-recursive=disabled");
    // SAFETY: these libc getters have no preconditions.
    let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
    let user = format!(
        "{}:{}",
        if uid == 0 { 65534 } else { uid },
        if gid == 0 { 65534 } else { gid }
    );
    let result = async {
        let created = timeout(
            Duration::from_secs(15),
            cli()
                .args([
                    "create",
                    "--name",
                    &name,
                    "--rm",
                    "--pull=never",
                    "--log-driver=none",
                    "--network=none",
                    "--read-only",
                    "--cap-drop=ALL",
                    "--security-opt=no-new-privileges",
                    "--pids-limit=128",
                    "--memory=512m",
                    "--cpus=2",
                    "--user",
                    &user,
                    "--mount",
                    &mount,
                    "--workdir",
                ])
                .arg(dir)
                .args([
                    "--tmpfs",
                    "/tmp:rw,nosuid,nodev,size=64m,mode=1777",
                    "--env",
                    "HOME=/tmp",
                    "--entrypoint",
                    "/usr/bin/timeout",
                    "python:3.12-slim",
                    "--signal=KILL",
                    &(seconds + 5).to_string(),
                    "/bin/sh",
                    "-c",
                    shell,
                ])
                .output(),
        )
        .await??;
        ensure!(
            created.status.success(),
            "Cannot create sandbox: {}",
            String::from_utf8_lossy(&created.stderr)
        );
        let mut start = cli();
        start.args(["start", "--attach", &name]);
        capture(start, seconds, cancel).await
    }
    .await;
    let removed = timeout(
        Duration::from_secs(15),
        cli().args(["rm", "--force", &name]).output(),
    )
    .await??;
    if !removed.status.success()
        && !String::from_utf8_lossy(&removed.stderr).contains("No such container")
    {
        bail!("Docker could not confirm sandbox cleanup.");
    }
    result
}
