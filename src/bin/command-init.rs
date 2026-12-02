//! Trusted first process inside bubblewrap. Install the command policy before starting the shell.
#[cfg(target_os = "linux")]
fn main() -> anyhow::Result<()> {
    use anyhow::{Context, ensure};
    use seccompiler::{
        BpfProgram, SeccompAction, SeccompCmpArgLen, SeccompCmpOp, SeccompCondition, SeccompFilter,
        SeccompRule,
    };
    use std::{collections::BTreeMap, os::unix::process::CommandExt, process::Command};

    fn deny(rules: BTreeMap<i64, Vec<SeccompRule>>, errno: i32) -> anyhow::Result<()> {
        let program: BpfProgram = SeccompFilter::new(
            rules,
            SeccompAction::Allow,
            SeccompAction::Errno(errno as u32),
            std::env::consts::ARCH.try_into()?,
        )?
        .try_into()?;
        seccompiler::apply_filter(&program)?;
        Ok(())
    }
    let command = std::env::args_os().nth(1).context("missing command")?;
    ensure!(!command.is_empty(), "empty command");
    let mut setup: BTreeMap<_, _> = [
        libc::SYS_unshare,
        libc::SYS_setns,
        libc::SYS_mount,
        libc::SYS_umount2,
        libc::SYS_pivot_root,
        libc::SYS_chroot,
    ]
    .into_iter()
    .map(|nr| (nr, vec![]))
    .collect();
    let userns = libc::CLONE_NEWUSER as u64;
    setup.insert(
        libc::SYS_clone,
        vec![SeccompRule::new(vec![SeccompCondition::new(
            0,
            SeccompCmpArgLen::Qword,
            SeccompCmpOp::MaskedEq(userns),
            userns,
        )?])?],
    );
    deny(setup, libc::EPERM)?;
    // Returning ENOSYS lets libc use clone for ordinary threads and subprocesses.
    deny(BTreeMap::from([(libc::SYS_clone3, vec![])]), libc::ENOSYS)?;
    let non_unix = SeccompRule::new(vec![SeccompCondition::new(
        0,
        SeccompCmpArgLen::Dword,
        SeccompCmpOp::Ne,
        libc::AF_UNIX as u64,
    )?])?;
    deny(
        BTreeMap::from([(libc::SYS_socket, vec![non_unix])]),
        libc::ENETUNREACH,
    )?;
    Err(Command::new("/bin/sh").arg("-c").arg(command).exec().into())
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("command-init requires Linux");
    std::process::exit(1);
}
