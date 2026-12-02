// Run against a disposable resident instance with exec_command enabled and its workspace mounted.
use serde_json::{Value, json};
use std::{
    fs,
    io::Write,
    os::unix::fs::symlink,
    path::PathBuf,
    process::{Command, Stdio},
    thread,
    time::Duration,
};

#[test]
#[ignore = "requires LOCAL_MCP_TEST_PORT and LOCAL_MCP_TEST_WORKSPACE for a resident test instance"]
fn resident_isolation_and_lifetime() {
    let port: u16 = std::env::var("LOCAL_MCP_TEST_PORT")
        .unwrap()
        .parse()
        .unwrap();
    let root = PathBuf::from(std::env::var_os("LOCAL_MCP_TEST_WORKSPACE").unwrap());
    let workspace = tempfile::tempdir_in(&root).unwrap();
    let workdir = workspace.path().file_name().unwrap().to_str().unwrap();
    let outside = tempfile::NamedTempFile::new().unwrap();
    symlink(outside.path(), workspace.path().join("outside")).unwrap();
    let call = |cmd: &str, seconds: u64| -> Value {
        let mut curl = Command::new("curl")
            .args([
                "--noproxy",
                "*",
                "-fsS",
                "--max-time",
                "12",
                "-H",
                "Accept: application/json, text/event-stream",
                "-H",
                "Content-Type: application/json",
                "--data-binary",
                "@-",
            ])
            .arg(format!("http://127.0.0.1:{port}/mcp"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        write!(curl.stdin.take().unwrap(),"{}",json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"exec_command","arguments":{"cmd":cmd,"workdir":workdir,"timeout_seconds":seconds}}})).unwrap();
        let output = curl.wait_with_output().unwrap();
        assert!(output.status.success());
        let rpc: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(rpc["result"]["isError"], false, "{rpc}");
        serde_json::from_str(rpc["result"]["content"][0]["text"].as_str().unwrap()).unwrap()
    };
    let result = call(
        r#"set -eu
test ! -e outside
test ! -e /proc/1
test ! -e /opt/remote-tools/remote-tools
test ! -e /run/remote-tools-config/tools.json
test ! -e /var/run/docker.sock
touch /tmp/call-marker
printf saved > saved.txt
python - <<'PY'
import errno, socket
try:
    socket.socket(socket.AF_INET, socket.SOCK_STREAM)
except OSError as error:
    assert error.errno == errno.ENETUNREACH
else:
    raise AssertionError("unexpected IP socket")
PY
printf out
printf err >&2
exit 7"#,
        5,
    );
    assert_eq!(result["exit_code"], 7, "{result}");
    assert_eq!(result["output"], "outerr");
    assert_eq!(
        fs::read_to_string(workspace.path().join("saved.txt")).unwrap(),
        "saved"
    );
    assert_eq!(call("test ! -e /tmp/call-marker", 5)["exit_code"], 0);
    let long = call("yes x | head -c 80000", 5);
    assert_eq!(long["truncated"], true);
    assert_eq!(long["output"].as_str().unwrap().len(), 65536);
    let background = "setsid sh -c 'sleep 2; touch orphan' </dev/null >/dev/null 2>&1 &";
    assert_eq!(call(&format!("{background} exit 0"), 5)["exit_code"], 0);
    assert_eq!(
        call(&format!("{background} sleep 10"), 1)["timed_out"],
        true
    );
    thread::sleep(Duration::from_millis(2200));
    assert!(!workspace.path().join("orphan").exists());
}
