//! Linux fork/exec descriptor handoff, outside the unsafe-free tool layer.
use nix::fcntl::{FcntlArg, FdFlag, fcntl};
use std::{fs::File, os::unix::process::CommandExt, process::Command};

/// Pass owned CLOEXEC descriptors through the Bubblewrap exec. Mount inputs
/// are consumed by Bubblewrap; other descriptors can reach its target. Keep
/// the parent copies owned by the command until spawn.
pub(crate) fn pass_to_bwrap(command: &mut Command, sources: Vec<File>) {
    if sources.is_empty() {
        return;
    }
    // SAFETY: The child hook only calls async-signal-safe fcntl on its copies
    // of owned descriptors. Converting Errno to io::Error does not allocate.
    unsafe {
        command.pre_exec(move || {
            for source in &sources {
                fcntl(source, FcntlArg::F_SETFD(FdFlag::empty()))?;
            }
            Ok(())
        });
    }
}

// This fault fixture is scoped to one Core test future. It cannot select a
// real program or affect another test's Bubblewrap invocation.
#[cfg(test)]
tokio::task_local! {
    pub(crate) static BASH_VIEW_MISSING_TARGET: ();
}

#[cfg(test)]
pub(crate) const BASH_VIEW_MISSING_TARGET_PATH: &str = "/.pa-test-missing-bash-target";

// Check the installed tool independently of production view preparation, so
// an old Bubblewrap can skip live tests but a supported one exposes regressions.
#[cfg(test)]
pub(crate) fn bwrap_advertises_read_only_fd_mounts() -> bool {
    let help = Command::new("/usr/bin/bwrap")
        .arg("--help")
        .output()
        .unwrap();
    assert!(help.status.success());
    String::from_utf8_lossy(&help.stdout).contains("--ro-bind-fd ")
}
