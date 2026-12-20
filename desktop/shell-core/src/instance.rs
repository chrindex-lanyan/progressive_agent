//! Advisory instance-lock probe.
//!
//! Core takes an exclusive `flock` on `<data>/workspaces/registry.lock` in the
//! default Linux multi-workspace mode, and on `<data>/instance.lock` in legacy
//! single-workspace mode. The shell probes both locks before spawning so a
//! second desktop instance can explain the conflict instead of entering a
//! crash/restart loop. The probe never creates any lock file: absent files
//! mean no Core has locked them.

use std::fs::{OpenOptions, TryLockError};
use std::path::Path;

use crate::{Error, Result};

/// Stderr substrings emitted by Core when another instance already owns the
/// workbench registry or standalone storage lock.
pub const INSTANCE_LOCK_STDERR_MARKERS: [&str; 2] = [
    "workbench state is in use",
    "storage is already locked by another instance",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InstanceState {
    Available,
    InUse,
    /// The probe could not open or lock the file (for example permissions).
    /// The caller should attempt a normal start and let Core report the truth.
    Unknown,
}

fn probe_single_lock(path: &Path) -> Result<InstanceState> {
    let file = match OpenOptions::new().read(true).write(true).open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(InstanceState::Available);
        }
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
            return Ok(InstanceState::Unknown);
        }
        Err(error) => return Err(Error::Io(error)),
    };
    match file.try_lock() {
        Ok(()) => {
            let _ = file.unlock();
            Ok(InstanceState::Available)
        }
        Err(TryLockError::WouldBlock) => Ok(InstanceState::InUse),
        Err(TryLockError::Error(_)) => Ok(InstanceState::Unknown),
    }
}

pub fn probe_instance_lock(data_dir: &Path) -> Result<InstanceState> {
    let mut saw_unknown = false;
    for path in [
        data_dir.join("workspaces").join("registry.lock"),
        data_dir.join("registry.lock"),
        data_dir.join("instance.lock"),
    ] {
        match probe_single_lock(&path)? {
            InstanceState::InUse => return Ok(InstanceState::InUse),
            InstanceState::Unknown => saw_unknown = true,
            InstanceState::Available => {}
        }
    }
    Ok(if saw_unknown {
        InstanceState::Unknown
    } else {
        InstanceState::Available
    })
}

/// Inspect Core stderr bytes captured for a single startup attempt and report
/// whether Core exited because another instance already holds the state lock.
pub fn stderr_indicates_instance_in_use(bytes: &[u8]) -> bool {
    let text = String::from_utf8_lossy(bytes);
    INSTANCE_LOCK_STDERR_MARKERS
        .iter()
        .any(|marker| text.contains(marker))
}

#[cfg(test)]
mod tests {
    use std::fs::{self, File};

    use fs2::FileExt;

    use super::*;

    #[test]
    fn absent_lock_file_is_available() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            probe_instance_lock(dir.path()).unwrap(),
            InstanceState::Available
        );
        assert!(!dir.path().join("instance.lock").exists());
        assert!(!dir.path().join("workspaces/registry.lock").exists());
    }

    #[test]
    fn held_lock_is_reported_in_use() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("instance.lock");
        let holder = File::create(&path).unwrap();
        FileExt::lock_exclusive(&holder).unwrap();
        assert_eq!(
            probe_instance_lock(dir.path()).unwrap(),
            InstanceState::InUse
        );
        FileExt::unlock(&holder).unwrap();
        drop(holder);
        assert_eq!(
            probe_instance_lock(dir.path()).unwrap(),
            InstanceState::Available
        );
    }

    #[test]
    fn held_workbench_registry_lock_is_reported_in_use() {
        let dir = tempfile::tempdir().unwrap();
        let workspaces = dir.path().join("workspaces");
        fs::create_dir_all(&workspaces).unwrap();
        let path = workspaces.join("registry.lock");
        let holder = File::create(&path).unwrap();
        holder.lock().unwrap();
        assert_eq!(
            probe_instance_lock(dir.path()).unwrap(),
            InstanceState::InUse
        );
        holder.unlock().unwrap();
        drop(holder);
        assert_eq!(
            probe_instance_lock(dir.path()).unwrap(),
            InstanceState::Available
        );
    }

    #[test]
    fn stderr_markers_detect_workbench_and_standalone_lock_conflicts() {
        assert!(stderr_indicates_instance_in_use(
            b"progressive-agent: workbench state is in use\n"
        ));
        assert!(stderr_indicates_instance_in_use(
            b"progressive-agent: storage is already locked by another instance\n"
        ));
        assert!(!stderr_indicates_instance_in_use(
            b"progressive-agent: bind failed: address already in use\n"
        ));
    }

    #[test]
    fn held_direct_registry_lock_is_reported_in_use() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("registry.lock");
        let holder = File::create(&path).unwrap();
        FileExt::lock_exclusive(&holder).unwrap();
        assert_eq!(
            probe_instance_lock(dir.path()).unwrap(),
            InstanceState::InUse
        );
        drop(holder);
        assert_eq!(
            probe_instance_lock(dir.path()).unwrap(),
            InstanceState::Available
        );
    }
}
