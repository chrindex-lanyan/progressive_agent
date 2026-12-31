//! Linux Bubblewrap launch helpers and Core-only test fixtures.
pub(crate) use pa_linux_sandbox::pass_to_bwrap;
#[cfg(test)]
use std::process::Command;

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
