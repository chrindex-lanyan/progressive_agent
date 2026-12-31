//! Linux fork/exec descriptor handoff, outside the unsafe-free tool layer.
use nix::fcntl::{FcntlArg, FdFlag, fcntl};
use std::{fs::File, os::unix::process::CommandExt, process::Command};

/// Pass owned CLOEXEC descriptors through the Bubblewrap exec. Mount inputs
/// are consumed by Bubblewrap; other descriptors can reach its target. Keep
/// the parent copies owned by the command until spawn.
pub fn pass_to_bwrap(command: &mut Command, sources: Vec<File>) {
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
