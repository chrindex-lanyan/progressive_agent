//! Global settings owned by the workbench, never by its workspace workers.
use super::registry::{Registry, check_file, current_uid, no_follow};
#[cfg(unix)]
use super::registry::{check_private_directory, fd_path};
use pa_plugin_protocol::{self as wire, RpcError};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Value, json};
#[cfg(windows)]
use std::path::Path;
use std::{
    fs::{self, File},
    io::{self, Read, Write},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};
use uuid::Uuid;

const FILE: &str = "global-settings.json";
const VERSION: u32 = 1;
const MAX_BYTES: u64 = 4096;
const MAX_REVISION: u64 = (1 << 53) - 1;

fn default_blackboard_enabled() -> bool {
    true
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub(super) struct Snapshot {
    revision: u64,
    team_enabled_by_default: bool,
    blackboard_enabled_by_default: bool,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Disk {
    version: u32,
    revision: u64,
    team_enabled_by_default: bool,
    #[serde(default = "default_blackboard_enabled")]
    blackboard_enabled_by_default: bool,
    /// Retired fields accepted on load from older global-settings.json files.
    #[serde(default, skip_serializing, rename = "ai_approval")]
    _ai_approval: bool,
    #[serde(default, skip_serializing, rename = "reminders")]
    _reminders: Option<Value>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Save {
    expected_revision: u64,
    #[serde(default, deserialize_with = "patch_value")]
    team_enabled_by_default: Option<bool>,
    #[serde(default, deserialize_with = "patch_value")]
    blackboard_enabled_by_default: Option<bool>,
}

fn patch_value<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    deserializer: D,
) -> Result<Option<T>, D::Error> {
    T::deserialize(deserializer).map(Some)
}

enum Publication {
    Ready(Snapshot),
    Unavailable,
    // Keep workers from reading the renamed file until the host exits.
    #[cfg(unix)]
    DurabilityUnknown {
        _fence: File,
    },
}

impl Publication {
    fn snapshot(&self) -> Result<Snapshot, RpcError> {
        match self {
            Self::Ready(snapshot) => Ok(*snapshot),
            Self::Unavailable => Err(unavailable()),
            #[cfg(unix)]
            Self::DurabilityUnknown { .. } => Err(unavailable()),
        }
    }
}

pub(super) struct Settings {
    state: Mutex<Publication>,
    // Release any retained publication fence before dropping the registry lock.
    registry: Arc<Registry>,
    team_enabled_by_default: AtomicBool,
    blackboard_enabled_by_default: AtomicBool,
}

impl Settings {
    pub fn open(
        registry: Arc<Registry>,
        startup_team_default: bool,
        startup_blackboard_default: bool,
    ) -> Self {
        #[cfg(unix)]
        let loaded = registry.socket_directory().and_then(|dir| load(&dir));
        #[cfg(windows)]
        let loaded = registry
            .verified_data_dir()
            .and_then(|dir| load_windows(&dir));
        let snapshot = match loaded {
            Ok(snapshot) => Some(snapshot.unwrap_or(Snapshot {
                revision: 0,
                team_enabled_by_default: startup_team_default,
                blackboard_enabled_by_default: startup_blackboard_default,
            })),
            Err(_) => {
                log::warn!("global settings file unusable; session defaults disabled");
                None
            }
        };
        Self {
            registry,
            state: Mutex::new(snapshot.map_or(Publication::Unavailable, Publication::Ready)),
            team_enabled_by_default: AtomicBool::new(
                snapshot.is_some_and(|snapshot| snapshot.team_enabled_by_default),
            ),
            blackboard_enabled_by_default: AtomicBool::new(
                snapshot.is_some_and(|snapshot| snapshot.blackboard_enabled_by_default),
            ),
        }
    }

    pub fn team_enabled(&self) -> bool {
        self.team_enabled_by_default.load(Ordering::Acquire)
    }

    pub fn blackboard_enabled(&self) -> bool {
        self.blackboard_enabled_by_default.load(Ordering::Acquire)
    }

    pub fn get(&self) -> Result<Snapshot, RpcError> {
        self.state.lock().map_err(|_| unavailable())?.snapshot()
    }

    pub fn view(&self, snapshot: Snapshot) -> Value {
        json!({
            "revision": snapshot.revision,
            "team_enabled_by_default": snapshot.team_enabled_by_default,
            "blackboard_enabled_by_default": snapshot.blackboard_enabled_by_default,
        })
    }

    pub fn save(&self, args: Save) -> Result<Snapshot, RpcError> {
        #[cfg(unix)]
        {
            self.save_with_directory_sync(args, File::sync_all)
        }
        #[cfg(windows)]
        {
            self.save_windows(args)
        }
    }

    #[cfg(unix)]
    fn save_with_directory_sync(
        &self,
        args: Save,
        sync_directory: impl FnOnce(&File) -> io::Result<()>,
    ) -> Result<Snapshot, RpcError> {
        if args.expected_revision > MAX_REVISION {
            return Err(RpcError::invalid_params(
                "global settings revision out of range",
            ));
        }
        if args.team_enabled_by_default.is_none() && args.blackboard_enabled_by_default.is_none() {
            return Err(RpcError::invalid_params("global settings patch is empty"));
        }
        let mut state = self.state.lock().map_err(|_| unavailable())?;
        let current = state.snapshot()?;
        if current.revision != args.expected_revision {
            return Err(
                RpcError::new(wire::CONFLICT, "global settings revision mismatch").with_data(
                    json!({
                        "code": "settings_revision_mismatch",
                        "current_revision": current.revision,
                    }),
                ),
            );
        }
        let revision = current.revision + 1;
        if revision > MAX_REVISION {
            return Err(RpcError::invalid_params(
                "global settings revision exhausted",
            ));
        }
        let next = Snapshot {
            revision,
            team_enabled_by_default: args
                .team_enabled_by_default
                .unwrap_or(current.team_enabled_by_default),
            blackboard_enabled_by_default: args
                .blackboard_enabled_by_default
                .unwrap_or(current.blackboard_enabled_by_default),
        };
        let dir = self
            .registry
            .socket_directory()
            .map_err(|_| unavailable())?;
        dir.lock().map_err(|_| unavailable())?;
        if load(&dir).map_err(|_| unavailable())? != (current.revision != 0).then_some(current) {
            return Err(unavailable());
        }
        let directory = fd_path(&dir);
        let temporary = directory.join(format!(".global-settings-{}.tmp", Uuid::new_v4()));
        let bytes = serde_json::to_vec(&Disk {
            version: VERSION,
            revision,
            team_enabled_by_default: next.team_enabled_by_default,
            blackboard_enabled_by_default: next.blackboard_enabled_by_default,
            _ai_approval: false,
            _reminders: None,
        })
        .map_err(|_| unavailable())?;
        let mut file = no_follow()
            .create_new(true)
            .write(true)
            .open(&temporary)
            .map_err(|_| unavailable())?;
        let uid = current_uid();
        let result = check_file(&file, uid)
            .and_then(|_| file.write_all(&bytes))
            .and_then(|_| file.sync_all())
            .and_then(|_| fs::rename(&temporary, directory.join(FILE)));
        if result.is_err() {
            let _ = fs::remove_file(&temporary);
            return Err(unavailable());
        }
        if sync_directory(&dir).is_err() {
            *state = Publication::DurabilityUnknown { _fence: dir };
            self.team_enabled_by_default.store(false, Ordering::Release);
            self.blackboard_enabled_by_default
                .store(false, Ordering::Release);
            return Err(
                RpcError::new(wire::STORAGE_ERROR, "global settings durability unknown")
                    .with_data(json!({"code": "settings_durability_unknown"})),
            );
        }
        *state = Publication::Ready(next);
        self.team_enabled_by_default
            .store(next.team_enabled_by_default, Ordering::Release);
        self.blackboard_enabled_by_default
            .store(next.blackboard_enabled_by_default, Ordering::Release);
        Ok(next)
    }

    #[cfg(windows)]
    fn save_windows(&self, args: Save) -> Result<Snapshot, RpcError> {
        if args.expected_revision > MAX_REVISION {
            return Err(RpcError::invalid_params(
                "global settings revision out of range",
            ));
        }
        if args.team_enabled_by_default.is_none() && args.blackboard_enabled_by_default.is_none() {
            return Err(RpcError::invalid_params("global settings patch is empty"));
        }
        let mut state = self.state.lock().map_err(|_| unavailable())?;
        let current = state.snapshot()?;
        if current.revision != args.expected_revision {
            return Err(
                RpcError::new(wire::CONFLICT, "global settings revision mismatch").with_data(
                    json!({
                        "code": "settings_revision_mismatch",
                        "current_revision": current.revision,
                    }),
                ),
            );
        }
        let revision = current.revision + 1;
        if revision > MAX_REVISION {
            return Err(RpcError::invalid_params(
                "global settings revision exhausted",
            ));
        }
        let next = Snapshot {
            revision,
            team_enabled_by_default: args
                .team_enabled_by_default
                .unwrap_or(current.team_enabled_by_default),
            blackboard_enabled_by_default: args
                .blackboard_enabled_by_default
                .unwrap_or(current.blackboard_enabled_by_default),
        };
        let dir = self
            .registry
            .verified_data_dir()
            .map_err(|_| unavailable())?;
        let lock_path = dir.join(".global-settings.lock");
        if let Ok(meta) = fs::symlink_metadata(&lock_path)
            && crate::platform::is_reparse_point(&meta)
        {
            return Err(unavailable());
        }
        let lock_file = match crate::platform::create_private_file(&lock_path, true) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => no_follow()
                .read(true)
                .write(true)
                .open(&lock_path)
                .map_err(|_| unavailable())?,
            Err(_) => return Err(unavailable()),
        };
        check_file(&lock_file, current_uid()).map_err(|_| unavailable())?;
        lock_file.lock().map_err(|_| unavailable())?;
        if load_windows(&dir).map_err(|_| unavailable())?
            != (current.revision != 0).then_some(current)
        {
            return Err(unavailable());
        }
        let temporary = dir.join(format!(".global-settings-{}.tmp", Uuid::new_v4()));
        let bytes = serde_json::to_vec(&Disk {
            version: VERSION,
            revision,
            team_enabled_by_default: next.team_enabled_by_default,
            blackboard_enabled_by_default: next.blackboard_enabled_by_default,
            _ai_approval: false,
            _reminders: None,
        })
        .map_err(|_| unavailable())?;
        let uid = current_uid();
        let result = (|| -> io::Result<()> {
            let mut file = crate::platform::create_private_file(&temporary, false)?;
            check_file(&file, uid)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
            drop(file);
            crate::platform::replace_file(&temporary, &dir.join(FILE))
        })();
        if result.is_err() {
            let _ = fs::remove_file(&temporary);
            return Err(unavailable());
        }
        let _ = lock_file.unlock();
        *state = Publication::Ready(next);
        self.team_enabled_by_default
            .store(next.team_enabled_by_default, Ordering::Release);
        self.blackboard_enabled_by_default
            .store(next.blackboard_enabled_by_default, Ordering::Release);
        Ok(next)
    }
}

fn parse_settings_file(file: File, uid: u32) -> io::Result<Snapshot> {
    let invalid = || io::Error::other("invalid global settings file");
    if check_file(&file, uid)?.len() > MAX_BYTES {
        return Err(invalid());
    }
    let mut bytes = Vec::new();
    file.take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err(invalid());
    }
    let disk: Disk = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
    if disk.version != VERSION || !(1..=MAX_REVISION).contains(&disk.revision) {
        return Err(invalid());
    }
    Ok(Snapshot {
        revision: disk.revision,
        team_enabled_by_default: disk.team_enabled_by_default,
        blackboard_enabled_by_default: disk.blackboard_enabled_by_default,
    })
}

#[cfg(unix)]
fn load(dir: &File) -> io::Result<Option<Snapshot>> {
    let uid = current_uid();
    check_private_directory(&dir.metadata()?, uid)?;
    let file = match no_follow().read(true).open(fd_path(dir).join(FILE)) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    parse_settings_file(file, uid).map(Some)
}

#[cfg(windows)]
fn load_windows(dir: &Path) -> io::Result<Option<Snapshot>> {
    let uid = current_uid();
    let path = dir.join(FILE);
    match fs::symlink_metadata(&path) {
        Ok(meta) if crate::platform::is_reparse_point(&meta) => {
            return Err(io::Error::other("invalid global settings file"));
        }
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    }
    let file = match no_follow().read(true).open(&path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    parse_settings_file(file, uid).map(Some)
}

fn unavailable() -> RpcError {
    RpcError::new(wire::STORAGE_ERROR, "global settings unavailable")
}

#[cfg(all(test, any(target_os = "linux", windows)))]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;

    fn registry(root: &Path) -> Arc<Registry> {
        #[cfg(unix)]
        fs::set_permissions(root, fs::Permissions::from_mode(0o700)).unwrap();
        let registry = Arc::new(Registry::open(root, Vec::new(), Vec::new(), None).unwrap());
        #[cfg(unix)]
        registry.socket_directory().unwrap();
        #[cfg(windows)]
        registry.verified_data_dir().unwrap();
        registry
    }

    fn open(registry: Arc<Registry>, team: bool) -> Settings {
        Settings::open(registry, team, true)
    }

    fn patch(settings: &Settings, body: Value) -> Result<Value, RpcError> {
        let save: Save =
            serde_json::from_value(body).map_err(|_| RpcError::invalid_params("bad"))?;
        Ok(settings.view(settings.save(save)?))
    }

    #[test]
    fn persists_team_default_with_cas_and_legacy_file_compat() {
        let dir = tempfile::tempdir().unwrap();
        let reg = registry(dir.path());
        let settings = open(reg.clone(), false);
        assert_eq!(
            settings.view(settings.get().unwrap()),
            json!({"revision": 0, "team_enabled_by_default": false, "blackboard_enabled_by_default": true})
        );
        assert!(settings.blackboard_enabled());
        let saved = patch(
            &settings,
            json!({"expected_revision": 0, "team_enabled_by_default": true}),
        )
        .unwrap();
        assert_eq!(
            saved,
            json!({"revision": 1, "team_enabled_by_default": true, "blackboard_enabled_by_default": true})
        );
        assert!(settings.team_enabled());
        let saved_bb = patch(
            &settings,
            json!({"expected_revision": 1, "blackboard_enabled_by_default": false}),
        )
        .unwrap();
        assert_eq!(
            saved_bb,
            json!({"revision": 2, "team_enabled_by_default": true, "blackboard_enabled_by_default": false})
        );
        assert!(!settings.blackboard_enabled());
        assert_eq!(
            patch(
                &settings,
                json!({"expected_revision": 0, "team_enabled_by_default": false})
            )
            .unwrap_err()
            .code,
            wire::CONFLICT
        );
        // Reopen and also verify legacy file without blackboard_enabled_by_default still loads as true.
        let legacy = br#"{"version":1,"revision":3,"team_enabled_by_default":true,"ai_approval":true,"reminders":{"clock_notice_enabled":true}}"#;
        fs::write(reg.data.join(FILE), legacy).unwrap();
        #[cfg(unix)]
        fs::set_permissions(reg.data.join(FILE), fs::Permissions::from_mode(0o600)).unwrap();
        let reopened = open(reg, false);
        assert_eq!(
            reopened.view(reopened.get().unwrap()),
            json!({"revision": 3, "team_enabled_by_default": true, "blackboard_enabled_by_default": true})
        );
        assert!(reopened.team_enabled());
        assert!(reopened.blackboard_enabled());
    }

    #[test]
    fn rejects_empty_patch_and_unknown_fields() {
        let dir = tempfile::tempdir().unwrap();
        let settings = open(registry(dir.path()), false);
        assert!(patch(&settings, json!({"expected_revision": 0})).is_err());
        assert!(
            patch(
                &settings,
                json!({"expected_revision": 0, "ai_approval": true})
            )
            .is_err()
        );
    }

    #[cfg(unix)]
    #[test]
    fn directory_sync_failure_fails_closed() {
        let dir = tempfile::tempdir().unwrap();
        let settings = open(registry(dir.path()), true);
        let err = settings
            .save_with_directory_sync(
                Save {
                    expected_revision: 0,
                    team_enabled_by_default: Some(false),
                    blackboard_enabled_by_default: None,
                },
                |_| Err(io::Error::other("sync failed")),
            )
            .unwrap_err();
        assert_eq!(err.code, wire::STORAGE_ERROR);
        assert!(!settings.team_enabled());
        assert!(!settings.blackboard_enabled());
        assert!(settings.get().is_err());
    }
}
