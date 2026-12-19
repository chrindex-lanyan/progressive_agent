#![forbid(unsafe_code)]
//! Strict local host-key persistence with explicit TOFU confirmation and
//! fail-closed mismatch detection.

use std::{
    collections::BTreeMap,
    fs::{self, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    sync::Mutex,
    time::{SystemTime, UNIX_EPOCH},
};

use pa_plugin_protocol::workspace::HostKeyInfo;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

const STORE_VERSION: u32 = 1;
const MAX_STORE_BYTES: u64 = 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct KnownHostEntry {
    algorithm: String,
    sha256_fingerprint: String,
    first_seen_unix: u64,
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct KnownHostsDoc {
    version: u32,
    #[serde(default)]
    hosts: BTreeMap<String, KnownHostEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostKeyOutcome {
    Verified,
    TrustedAndSaved,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostKeyFailure {
    Untrusted(HostKeyInfo),
    Mismatch(HostKeyInfo),
    Storage(String),
}

pub struct KnownHostsStore {
    path: PathBuf,
    lock_path: PathBuf,
    lock: Mutex<()>,
}

impl KnownHostsStore {
    pub fn new(data_dir: &Path) -> Self {
        Self {
            path: data_dir.join("known_hosts.json"),
            lock_path: data_dir.join("known_hosts.lock"),
            lock: Mutex::new(()),
        }
    }

    fn acquire_file_lock(&self) -> Result<fs::File, HostKeyFailure> {
        if let Some(parent) = self.lock_path.parent() {
            fs::create_dir_all(parent).map_err(|err| {
                HostKeyFailure::Storage(format!("failed to create known_hosts dir: {err}"))
            })?;
        }
        let mut opts = fs::OpenOptions::new();
        opts.create(true).read(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let file = opts.open(&self.lock_path).map_err(|err| {
            HostKeyFailure::Storage(format!("failed to open known_hosts lock: {err}"))
        })?;
        file.lock().map_err(|err| {
            HostKeyFailure::Storage(format!("failed to lock known_hosts file: {err}"))
        })?;
        Ok(file)
    }

    pub fn verify_or_trust(
        &self,
        host_id: &str,
        algorithm: &str,
        fingerprint: &str,
        trusted_fingerprint: Option<&str>,
    ) -> Result<HostKeyOutcome, HostKeyFailure> {
        let _guard = self
            .lock
            .lock()
            .map_err(|_| HostKeyFailure::Storage("known_hosts lock poisoned".into()))?;
        let _file_lock = self.acquire_file_lock()?;
        let mut doc = self.load_locked()?;

        if let Some(existing) = doc.hosts.get(host_id) {
            if existing.sha256_fingerprint == fingerprint {
                return Ok(HostKeyOutcome::Verified);
            }
            // Fail closed on key change: never silently overwrite an existing entry,
            // even if the caller supplied a new trust_host_key_sha256.
            return Err(HostKeyFailure::Mismatch(HostKeyInfo {
                host_id: host_id.to_string(),
                algorithm: algorithm.to_string(),
                sha256_fingerprint: fingerprint.to_string(),
                expected_fingerprint: Some(existing.sha256_fingerprint.clone()),
            }));
        }

        let info = HostKeyInfo {
            host_id: host_id.to_string(),
            algorithm: algorithm.to_string(),
            sha256_fingerprint: fingerprint.to_string(),
            expected_fingerprint: None,
        };
        match trusted_fingerprint.map(str::trim) {
            Some(expected) if expected == fingerprint => {
                let now = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                doc.hosts.insert(
                    host_id.to_string(),
                    KnownHostEntry {
                        algorithm: algorithm.to_string(),
                        sha256_fingerprint: fingerprint.to_string(),
                        first_seen_unix: now,
                    },
                );
                self.save_locked(&doc)?;
                Ok(HostKeyOutcome::TrustedAndSaved)
            }
            _ => Err(HostKeyFailure::Untrusted(info)),
        }
    }

    fn load_locked(&self) -> Result<KnownHostsDoc, HostKeyFailure> {
        let meta = match fs::symlink_metadata(&self.path) {
            Ok(meta) => meta,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                if !self.restore_legacy_backup_if_present()? {
                    return Ok(KnownHostsDoc {
                        version: STORE_VERSION,
                        hosts: BTreeMap::new(),
                    });
                }
                fs::symlink_metadata(&self.path).map_err(|err| {
                    HostKeyFailure::Storage(format!(
                        "failed to stat restored known_hosts: {}",
                        err.kind()
                    ))
                })?
            }
            Err(err) => {
                return Err(HostKeyFailure::Storage(format!(
                    "failed to stat known_hosts: {}",
                    err.kind()
                )));
            }
        };
        if meta.file_type().is_symlink() || is_reparse_point(&meta) || !meta.is_file() {
            return Err(HostKeyFailure::Storage(
                "known_hosts path must be a regular file".into(),
            ));
        }
        if meta.len() > MAX_STORE_BYTES {
            return Err(HostKeyFailure::Storage(
                "known_hosts file exceeds size bound".into(),
            ));
        }
        let bytes = fs::read(&self.path).map_err(|err| {
            HostKeyFailure::Storage(format!("failed to read known_hosts: {}", err.kind()))
        })?;
        let doc: KnownHostsDoc = serde_json::from_slice(&bytes)
            .map_err(|_| HostKeyFailure::Storage("corrupt known_hosts.json".into()))?;
        if doc.version != STORE_VERSION {
            return Err(HostKeyFailure::Storage(
                "unsupported known_hosts version".into(),
            ));
        }
        Ok(doc)
    }

    /// Recovers a backup left behind by the old two-step Windows rename
    /// (`dst -> .bak`, then `src -> dst`) when a crash landed between the two
    /// renames. Only called while holding the store lock and after the primary
    /// file was found missing.
    fn restore_legacy_backup_if_present(&self) -> Result<bool, HostKeyFailure> {
        let Some(parent) = self.path.parent() else {
            return Ok(false);
        };
        let entries = match fs::read_dir(parent) {
            Ok(entries) => entries,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(err) => {
                return Err(HostKeyFailure::Storage(format!(
                    "failed to scan known_hosts dir: {}",
                    err.kind()
                )));
            }
        };
        let mut backups: Vec<(SystemTime, PathBuf)> = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|err| {
                HostKeyFailure::Storage(format!("failed to scan known_hosts dir: {}", err.kind()))
            })?;
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            let is_legacy_backup = name
                .strip_prefix(".known_hosts.")
                .and_then(|rest| rest.strip_suffix(".bak"))
                .is_some_and(|id| Uuid::parse_str(id).is_ok());
            if !is_legacy_backup {
                continue;
            }
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_symlink() || is_reparse_point(&meta) || !meta.is_file() {
                continue;
            }
            backups.push((meta.modified().unwrap_or(UNIX_EPOCH), path));
        }
        if backups.is_empty() {
            return Ok(false);
        }
        // Pick the most recently written backup deterministically.
        backups.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
        let backup = &backups[0].1;
        fs::rename(backup, &self.path).map_err(|err| {
            HostKeyFailure::Storage(format!(
                "failed to restore legacy known_hosts backup: {}",
                err.kind()
            ))
        })?;
        Ok(true)
    }

    fn save_locked(&self, doc: &KnownHostsDoc) -> Result<(), HostKeyFailure> {
        let parent = self
            .path
            .parent()
            .ok_or_else(|| HostKeyFailure::Storage("invalid known_hosts parent".into()))?;
        ensure_private_dir(parent)?;
        let bytes = serde_json::to_vec_pretty(doc)
            .map_err(|_| HostKeyFailure::Storage("failed to serialize known_hosts".into()))?;
        let tmp = parent.join(format!(".known_hosts.{}.tmp", Uuid::new_v4()));
        let write_res = (|| -> std::io::Result<()> {
            let mut opts = OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            let mut file = opts.open(&tmp)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
            drop(file);
            replace_file(&tmp, &self.path)?;
            #[cfg(unix)]
            if let Ok(dir) = fs::File::open(parent) {
                let _ = dir.sync_all();
            }
            Ok(())
        })();
        if let Err(err) = write_res {
            let _ = fs::remove_file(&tmp);
            return Err(HostKeyFailure::Storage(format!(
                "failed to persist known_hosts: {}",
                err.kind()
            )));
        }
        Ok(())
    }
}

fn ensure_private_dir(dir: &Path) -> Result<(), HostKeyFailure> {
    if !dir.exists() {
        fs::create_dir_all(dir).map_err(|err| {
            HostKeyFailure::Storage(format!("failed to create data dir: {}", err.kind()))
        })?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

fn is_reparse_point(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
    }
    #[cfg(not(windows))]
    {
        let _ = meta;
        false
    }
}

fn replace_file(src: &Path, dst: &Path) -> std::io::Result<()> {
    // `std::fs::rename` maps to `MoveFileExW` with `MOVEFILE_REPLACE_EXISTING`
    // on Windows, so a single rename atomically replaces an existing `dst`.
    // A two-step `dst -> .bak` / `src -> dst` dance is both unnecessary and
    // crash-unsafe because a crash between the renames loses `dst`.
    fs::rename(src, dst)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tofu_persists_key_and_rejects_mismatch_fail_closed() {
        let dir = tempfile::tempdir().unwrap();
        let store = KnownHostsStore::new(dir.path());

        let err = store
            .verify_or_trust("10.0.0.1:22", "ssh-ed25519", "SHA256:aaa", None)
            .unwrap_err();
        assert!(matches!(err, HostKeyFailure::Untrusted(_)));

        let saved = store
            .verify_or_trust(
                "10.0.0.1:22",
                "ssh-ed25519",
                "SHA256:aaa",
                Some("SHA256:aaa"),
            )
            .unwrap();
        assert_eq!(saved, HostKeyOutcome::TrustedAndSaved);

        let verified = store
            .verify_or_trust("10.0.0.1:22", "ssh-ed25519", "SHA256:aaa", None)
            .unwrap();
        assert_eq!(verified, HostKeyOutcome::Verified);

        // Changed key must fail closed even if trust_host_key_sha256 matches the new key.
        let mismatch = store
            .verify_or_trust(
                "10.0.0.1:22",
                "ssh-ed25519",
                "SHA256:bbb",
                Some("SHA256:bbb"),
            )
            .unwrap_err();
        match mismatch {
            HostKeyFailure::Mismatch(info) => {
                assert_eq!(info.expected_fingerprint.as_deref(), Some("SHA256:aaa"));
                assert_eq!(info.sha256_fingerprint, "SHA256:bbb");
            }
            other => panic!("expected mismatch, got {other:?}"),
        }
    }

    #[test]
    fn replace_file_replaces_existing_destination_without_backup_residue() {
        let dir = tempfile::tempdir().unwrap();
        let dst = dir.path().join("known_hosts.json");
        let src = dir
            .path()
            .join(format!(".known_hosts.{}.tmp", Uuid::new_v4()));
        fs::write(&dst, b"old-store").unwrap();
        fs::write(&src, b"new-store").unwrap();

        replace_file(&src, &dst).unwrap();

        assert_eq!(fs::read(&dst).unwrap(), b"new-store");
        assert!(!src.exists(), "source temp file must be moved away");
        let leftover_bak = fs::read_dir(dir.path()).unwrap().any(|entry| {
            entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .ends_with(".bak")
        });
        assert!(
            !leftover_bak,
            "atomic replacement must not leave .bak files behind"
        );
    }

    #[test]
    fn replace_file_failure_leaves_existing_destination_intact() {
        let dir = tempfile::tempdir().unwrap();
        let dst = dir.path().join("known_hosts.json");
        let missing_src = dir
            .path()
            .join(format!(".known_hosts.{}.tmp", Uuid::new_v4()));
        fs::write(&dst, b"original-store").unwrap();

        let err = replace_file(&missing_src, &dst).unwrap_err();

        assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
        assert_eq!(fs::read(&dst).unwrap(), b"original-store");
    }

    #[test]
    fn recovers_legacy_backup_when_primary_known_hosts_is_missing() {
        let dir = tempfile::tempdir().unwrap();
        let store = KnownHostsStore::new(dir.path());
        let saved = store
            .verify_or_trust(
                "10.0.0.1:22",
                "ssh-ed25519",
                "SHA256:aaa",
                Some("SHA256:aaa"),
            )
            .unwrap();
        assert_eq!(saved, HostKeyOutcome::TrustedAndSaved);

        let main = dir.path().join("known_hosts.json");
        let bytes = fs::read(&main).unwrap();
        fs::remove_file(&main).unwrap();
        let bak = dir
            .path()
            .join(format!(".known_hosts.{}.bak", Uuid::new_v4()));
        fs::write(&bak, &bytes).unwrap();

        let verified = store
            .verify_or_trust("10.0.0.1:22", "ssh-ed25519", "SHA256:aaa", None)
            .unwrap();
        assert_eq!(verified, HostKeyOutcome::Verified);
        assert!(
            main.exists(),
            "legacy backup must be restored to primary path"
        );
        assert!(!bak.exists(), "restored backup must be renamed away");
    }

    #[test]
    fn rejects_symlink_or_reparse_known_hosts_path() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real.json");
        fs::write(&real, br#"{"version":1,"hosts":{}}"#).unwrap();
        let link = dir.path().join("known_hosts.json");
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&real, &link).unwrap();
            let meta = fs::symlink_metadata(&link).unwrap();
            assert!(!is_reparse_point(&meta));
        }
        #[cfg(windows)]
        {
            match std::os::windows::fs::symlink_file(&real, &link) {
                Ok(()) => {
                    let meta = fs::symlink_metadata(&link).unwrap();
                    assert!(is_reparse_point(&meta));
                }
                Err(_) => return, // Symlink creation needs Developer Mode/privilege.
            }
        }

        let store = KnownHostsStore::new(dir.path());
        let err = store
            .verify_or_trust(
                "10.0.0.1:22",
                "ssh-ed25519",
                "SHA256:aaa",
                Some("SHA256:aaa"),
            )
            .unwrap_err();
        assert!(
            matches!(&err, HostKeyFailure::Storage(msg) if msg.contains("regular file")),
            "unexpected result: {err:?}"
        );
    }
}
