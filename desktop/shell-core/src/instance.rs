//! Advisory instance-lock probe.
//!
//! Core takes an exclusive `flock` on `<data>/instance.lock` for its lifetime.
//! The shell probes that lock before spawning so a second desktop instance can
//! explain the conflict instead of entering a crash/restart loop. The probe
//! never creates the lock file: an absent file means no Core has run yet.

use std::fs::OpenOptions;
use std::path::Path;

use fs2::FileExt;

use crate::{Error, Result};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InstanceState {
    Available,
    InUse,
    /// The probe could not open or lock the file (for example permissions).
    /// The caller should attempt a normal start and let Core report the truth.
    Unknown,
}

pub fn probe_instance_lock(data_dir: &Path) -> Result<InstanceState> {
    let path = data_dir.join("instance.lock");
    let file = match OpenOptions::new().read(true).write(true).open(&path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(InstanceState::Available);
        }
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
            return Ok(InstanceState::Unknown);
        }
        Err(error) => return Err(Error::Io(error)),
    };
    match FileExt::try_lock_exclusive(&file) {
        Ok(()) => {
            let _ = FileExt::unlock(&file);
            Ok(InstanceState::Available)
        }
        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => Ok(InstanceState::InUse),
        Err(_) => Ok(InstanceState::Unknown),
    }
}

#[cfg(test)]
mod tests {
    use std::fs::File;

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
        drop(holder);
        assert_eq!(
            probe_instance_lock(dir.path()).unwrap(),
            InstanceState::Available
        );
    }
}
