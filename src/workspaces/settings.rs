//! Global settings owned by the workbench, never by its workspace workers.
use super::registry::{
    Registry, check_file, check_private_directory, directory_handle, fd_path, no_follow,
};
use crate::runtime::ReminderSettings;
#[cfg(target_os = "linux")]
use crate::runtime::{WorkbenchSettingsReader, WorkbenchStepSettings};
use pa_plugin_protocol::{self as wire, RpcError};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::json;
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub(super) struct Snapshot {
    revision: u64,
    team_enabled_by_default: bool,
    ai_approval: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    reminders: Option<ReminderSettings>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Disk {
    version: u32,
    revision: u64,
    team_enabled_by_default: bool,
    ai_approval: bool,
    #[serde(
        default,
        deserialize_with = "patch_value",
        skip_serializing_if = "Option::is_none"
    )]
    reminders: Option<ReminderSettings>,
}

// The AI approval switch was added after the first global-settings files were
// published. Accept only that exact old shape and default the missing switch to
// off; any other missing or unknown field remains a corrupt file.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyDisk {
    version: u32,
    revision: u64,
    team_enabled_by_default: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Save {
    expected_revision: u64,
    #[serde(default, deserialize_with = "patch_value")]
    team_enabled_by_default: Option<bool>,
    #[serde(default, deserialize_with = "patch_value")]
    ai_approval: Option<bool>,
    #[serde(default, deserialize_with = "patch_value")]
    reminders: Option<ReminderSettings>,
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
    DurabilityUnknown { _fence: File },
}

impl Publication {
    fn snapshot(&self) -> Result<Snapshot, RpcError> {
        match self {
            Self::Ready(snapshot) => Ok(*snapshot),
            Self::Unavailable | Self::DurabilityUnknown { .. } => Err(unavailable()),
        }
    }
}

pub(super) struct Settings {
    state: Mutex<Publication>,
    // Release any retained publication fence before dropping the registry lock.
    registry: Arc<Registry>,
    team_enabled_by_default: AtomicBool,
    startup_reminders: ReminderSettings,
}

impl Settings {
    pub fn open(
        registry: Arc<Registry>,
        startup_default: bool,
        startup_reminders: ReminderSettings,
    ) -> Self {
        let snapshot = match registry.socket_directory().and_then(|dir| load(&dir)) {
            Ok(snapshot) => Some(snapshot.unwrap_or(Snapshot {
                revision: 0,
                team_enabled_by_default: startup_default,
                ai_approval: false,
                reminders: None,
            })),
            Err(_) => {
                log::warn!(
                    "global settings file unusable; team, AI approval and periodic reminders are disabled"
                );
                None
            }
        };
        Self {
            registry,
            state: Mutex::new(snapshot.map_or(Publication::Unavailable, Publication::Ready)),
            team_enabled_by_default: AtomicBool::new(
                snapshot.is_some_and(|snapshot| snapshot.team_enabled_by_default),
            ),
            startup_reminders,
        }
    }

    pub fn team_enabled(&self) -> bool {
        self.team_enabled_by_default.load(Ordering::Acquire)
    }

    pub fn get(&self) -> Result<Snapshot, RpcError> {
        self.state.lock().map_err(|_| unavailable())?.snapshot()
    }

    pub fn view(&self, snapshot: Snapshot) -> serde_json::Value {
        json!({
            "revision": snapshot.revision,
            "team_enabled_by_default": snapshot.team_enabled_by_default,
            "ai_approval": snapshot.ai_approval,
            "reminders": snapshot.reminders.unwrap_or(self.startup_reminders),
            "reminders_source": if snapshot.reminders.is_some() { "global" } else { "runtime" },
            "reminder_bounds": self.startup_reminders.bounds(),
        })
    }

    pub fn save(&self, args: Save) -> Result<Snapshot, RpcError> {
        self.save_with_directory_sync(args, File::sync_all)
    }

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
        if args.team_enabled_by_default.is_none()
            && args.ai_approval.is_none()
            && args.reminders.is_none()
        {
            return Err(RpcError::invalid_params("global settings patch is empty"));
        }
        if let Some(field) = args.reminders.and_then(ReminderSettings::invalid_threshold) {
            return Err(RpcError::invalid_params(
                "global reminder threshold is outside supported bounds",
            )
            .with_data(json!({"section":"reminders","field":field,"code":"out_of_range"})));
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
            ai_approval: args.ai_approval.unwrap_or(current.ai_approval),
            reminders: args.reminders.or(current.reminders),
        };
        let dir = self
            .registry
            .socket_directory()
            .map_err(|_| unavailable())?;
        // Renaming makes the bytes visible before they are durable. Readers must
        // not use them until both directory sync and host publication succeed.
        dir.lock().map_err(|_| unavailable())?;
        // Do not overwrite an existing malformed file or an out-of-band change.
        if load(&dir).map_err(|_| unavailable())? != (current.revision != 0).then_some(current) {
            return Err(unavailable());
        }
        let directory = fd_path(&dir);
        let temporary = directory.join(format!(".global-settings-{}.tmp", Uuid::new_v4()));
        let bytes = serde_json::to_vec(&Disk {
            version: VERSION,
            revision,
            team_enabled_by_default: next.team_enabled_by_default,
            ai_approval: next.ai_approval,
            reminders: next.reminders,
        })
        .map_err(|_| unavailable())?;
        let mut file = no_follow()
            .create_new(true)
            .write(true)
            .open(&temporary)
            .map_err(|_| unavailable())?;
        let uid = nix::unistd::geteuid().as_raw();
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
            return Err(
                RpcError::new(wire::STORAGE_ERROR, "global settings durability unknown")
                    .with_data(json!({"code": "settings_durability_unknown"})),
            );
        }
        *state = Publication::Ready(next);
        self.team_enabled_by_default
            .store(next.team_enabled_by_default, Ordering::Release);
        Ok(next)
    }
}

#[cfg(target_os = "linux")]
pub(crate) fn worker_settings_reader(
    path: &std::path::Path,
    device: u64,
    inode: u64,
) -> io::Result<WorkbenchSettingsReader> {
    use std::os::unix::fs::MetadataExt;

    let dir = directory_handle(path)?;
    let md = dir.metadata()?;
    check_private_directory(&md, nix::unistd::geteuid().as_raw())?;
    if md.dev() != device || md.ino() != inode || fs::read_link(fd_path(&dir))? != path {
        return Err(io::Error::other(
            "worker global settings directory identity changed",
        ));
    }
    // Pin the directory, not the file: the host atomically replaces the file
    // on each save and workers must observe it even without another frontend RPC.
    Ok(Arc::new(move || {
        // Reopen the pinned inode with a separate file description for each
        // read. Duplicating the fd would share lock ownership among callers.
        let read_dir = directory_handle(&fd_path(&dir).join(".")).ok()?;
        read_dir.try_lock_shared().ok()?;
        let snapshot = load(&read_dir).ok()?;
        Some(WorkbenchStepSettings {
            ai_approval: snapshot.is_some_and(|s| s.ai_approval),
            reminders: snapshot.and_then(|s| s.reminders),
        })
    }))
}

fn load(dir: &File) -> io::Result<Option<Snapshot>> {
    let uid = nix::unistd::geteuid().as_raw();
    check_private_directory(&dir.metadata()?, uid)?;
    let file = match no_follow().read(true).open(fd_path(dir).join(FILE)) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let invalid = || io::Error::other("invalid global settings file");
    if check_file(&file, uid)?.len() > MAX_BYTES {
        return Err(invalid());
    }
    let mut bytes = Vec::new();
    file.take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err(invalid());
    }
    let disk = match serde_json::from_slice::<Disk>(&bytes) {
        Ok(disk) => disk,
        Err(_) => {
            let legacy: LegacyDisk = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
            Disk {
                version: legacy.version,
                revision: legacy.revision,
                team_enabled_by_default: legacy.team_enabled_by_default,
                ai_approval: false,
                reminders: None,
            }
        }
    };
    if disk.version != VERSION
        || !(1..=MAX_REVISION).contains(&disk.revision)
        || disk
            .reminders
            .and_then(ReminderSettings::invalid_threshold)
            .is_some()
    {
        return Err(invalid());
    }
    Ok(Some(Snapshot {
        revision: disk.revision,
        team_enabled_by_default: disk.team_enabled_by_default,
        ai_approval: disk.ai_approval,
        reminders: disk.reminders,
    }))
}

fn unavailable() -> RpcError {
    RpcError::new(wire::STORAGE_ERROR, "global settings unavailable")
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use serde_json::Value;
    use std::{
        os::unix::fs::{MetadataExt, PermissionsExt},
        path::Path,
    };

    fn registry(root: &Path) -> Arc<Registry> {
        Arc::new(Registry::open(&root.join("state"), Vec::new(), Vec::new(), None).unwrap())
    }

    fn worker_reader(path: &Path) -> Arc<dyn Fn() -> bool + Send + Sync> {
        let md = fs::metadata(path).unwrap();
        let reader = worker_settings_reader(path, md.dev(), md.ino()).unwrap();
        Arc::new(move || reader().is_some_and(|s| s.ai_approval))
    }

    fn open_settings(registry: Arc<Registry>, team: bool) -> Settings {
        Settings::open(registry, team, ReminderSettings::default())
    }

    fn patch(settings: &Settings, args: Value) -> Result<Snapshot, RpcError> {
        settings.save(serde_json::from_value(args).unwrap())
    }

    fn assert_snapshot(snapshot: Snapshot, revision: u64, team: bool, approval: bool) {
        assert_eq!(
            serde_json::to_value(snapshot).unwrap(),
            json!({"revision": revision, "team_enabled_by_default": team, "ai_approval": approval}),
        );
    }

    fn write_fixture(dir: &Path, bytes: &[u8]) {
        let file = dir.join(FILE);
        fs::write(&file, bytes).unwrap();
        fs::set_permissions(file, fs::Permissions::from_mode(0o600)).unwrap();
    }

    #[test]
    fn global_patches_share_cas_and_all_worker_readers_observe_commits() {
        let tmp = tempfile::tempdir().unwrap();
        let registry = registry(tmp.path());
        let settings = open_settings(registry.clone(), true);
        let running_worker = worker_reader(&registry.data);
        assert_snapshot(settings.get().unwrap(), 0, true, false);
        assert!(!running_worker());

        let saved = patch(
            &settings,
            json!({"expected_revision": 0, "ai_approval": true}),
        )
        .unwrap();
        assert_snapshot(saved, 1, true, true);
        assert!(settings.team_enabled());
        assert!(running_worker());
        let later_worker = worker_reader(&registry.data);
        assert!(later_worker());

        let stale = patch(
            &settings,
            json!({"expected_revision": 0, "team_enabled_by_default": false}),
        )
        .unwrap_err();
        assert_eq!(stale.code, wire::CONFLICT);
        assert_eq!(
            stale.data.unwrap(),
            json!({"code": "settings_revision_mismatch", "current_revision": 1})
        );
        assert_snapshot(settings.get().unwrap(), 1, true, true);

        let saved = patch(
            &settings,
            json!({"expected_revision": 1, "team_enabled_by_default": false}),
        )
        .unwrap();
        assert_snapshot(saved, 2, false, true);
        assert!(!settings.team_enabled());
        assert!(running_worker() && later_worker());

        let saved = patch(
            &settings,
            json!({"expected_revision": 2, "team_enabled_by_default": true, "ai_approval": false}),
        )
        .unwrap();
        assert_snapshot(saved, 3, true, false);
        assert!(settings.team_enabled());
        assert!(!running_worker() && !later_worker());
        drop(settings);
        assert_snapshot(
            open_settings(registry, false).get().unwrap(),
            3,
            true,
            false,
        );
    }

    #[test]
    fn reminder_override_validates_and_persists_without_replacing_other_preferences() {
        let tmp = tempfile::tempdir().unwrap();
        let registry = registry(tmp.path());
        let md = fs::metadata(&registry.data).unwrap();
        let running = worker_settings_reader(&registry.data, md.dev(), md.ino()).unwrap();
        let baseline = ReminderSettings {
            clock_notice_interval_minutes: 45,
            ..Default::default()
        };
        let settings = Settings::open(registry.clone(), false, baseline);
        let view = settings.view(settings.get().unwrap());
        assert_eq!(view["reminders_source"], "runtime");
        assert_eq!(view["reminders"], json!(baseline));
        assert_eq!(
            view["reminder_bounds"]["progress_reminder_steps"],
            json!({"min":1,"max":100000})
        );
        assert!(running().unwrap().reminders.is_none());

        let saved = patch(
            &settings,
            json!({"expected_revision":0,"team_enabled_by_default":true}),
        )
        .unwrap();
        assert_eq!(settings.view(saved)["reminders_source"], "runtime");
        assert!(running().unwrap().reminders.is_none());
        for value in [json!(null), json!({"clock_notice_enabled":false})] {
            assert!(
                serde_json::from_value::<Save>(json!({"expected_revision":1,"reminders":value}))
                    .is_err()
            );
        }
        let mut reminders = ReminderSettings {
            clock_notice_enabled: false,
            clock_notice_interval_minutes: 70,
            progress_reminder_enabled: true,
            progress_reminder_minutes: 37,
            progress_reminder_rounds: 3,
            progress_reminder_steps: 25,
        };
        for (field, invalid) in [
            ("clock_notice_interval_minutes", 9),
            ("progress_reminder_minutes", 121),
            ("progress_reminder_rounds", 0),
            ("progress_reminder_steps", 100_001),
        ] {
            let mut value = json!(reminders);
            value[field] = json!(invalid);
            let error =
                patch(&settings, json!({"expected_revision":1,"reminders":value})).unwrap_err();
            assert_eq!(error.code, -32602);
            assert_eq!(
                error.data.unwrap(),
                json!({"section":"reminders","field":field,"code":"out_of_range"})
            );
        }
        assert_eq!(settings.get().unwrap().revision, 1);
        assert!(running().unwrap().reminders.is_none());

        let saved = patch(
            &settings,
            json!({"expected_revision":1,"reminders":reminders}),
        )
        .unwrap();
        let view = settings.view(saved);
        assert_eq!(view["revision"], 2);
        assert_eq!(view["team_enabled_by_default"], true);
        assert_eq!(view["ai_approval"], false);
        assert_eq!(view["reminders_source"], "global");
        assert_eq!(view["reminders"], json!(reminders));
        assert_eq!(running().unwrap().reminders, Some(reminders));
        let saved = patch(&settings, json!({"expected_revision":2,"ai_approval":true})).unwrap();
        assert_eq!(saved.reminders, Some(reminders));
        drop(settings);
        let settings = open_settings(registry, false);
        let view = settings.view(settings.get().unwrap());
        assert_eq!(view["revision"], 3);
        assert_eq!(view["reminders"], json!(reminders));
        assert_eq!(running().unwrap().reminders, Some(reminders));
        reminders.progress_reminder_enabled = false;
        assert_eq!(
            patch(
                &settings,
                json!({"expected_revision":1,"reminders":reminders})
            )
            .unwrap_err()
            .code,
            wire::CONFLICT
        );
    }

    #[test]
    fn unsynced_global_settings_remain_unavailable_to_all_readers() {
        let tmp = tempfile::tempdir().unwrap();
        let registry = registry(tmp.path());
        let settings = open_settings(registry.clone(), true);
        let worker = worker_reader(&registry.data);
        let md = fs::metadata(&registry.data).unwrap();
        let reader = worker_settings_reader(&registry.data, md.dev(), md.ino()).unwrap();
        assert!(settings.team_enabled());
        assert!(!worker());
        assert!(reader().unwrap().reminders.is_none());

        let reminders = ReminderSettings {
            clock_notice_enabled: false,
            ..Default::default()
        };
        let args = serde_json::from_value(
            json!({"expected_revision": 0, "ai_approval": true, "reminders": reminders}),
        )
        .unwrap();
        let error = settings
            .save_with_directory_sync(args, |dir| {
                let renamed = load(dir).unwrap().unwrap();
                assert_eq!(renamed.revision, 1);
                assert_eq!(renamed.reminders, Some(reminders));
                assert!(
                    reader().is_none(),
                    "workers cannot use the undurable policy"
                );
                let starting_worker = worker_reader(&registry.data);
                assert!(!worker() && !starting_worker());
                Err(io::Error::other("fixture directory sync failed"))
            })
            .unwrap_err();
        assert_eq!(error.code, wire::STORAGE_ERROR);
        assert_eq!(
            error.data.unwrap(),
            json!({"code": "settings_durability_unknown"})
        );
        assert_eq!(settings.get().unwrap_err().code, wire::STORAGE_ERROR);
        assert!(!settings.team_enabled());
        assert!(!worker() && !worker_reader(&registry.data)());
        assert_eq!(
            patch(
                &settings,
                json!({"expected_revision": 0, "ai_approval": true})
            )
            .unwrap_err()
            .code,
            wire::STORAGE_ERROR
        );
    }

    #[test]
    fn empty_and_non_boolean_patches_are_invalid() {
        let tmp = tempfile::tempdir().unwrap();
        let settings = open_settings(registry(tmp.path()), false);
        assert_eq!(
            patch(&settings, json!({"expected_revision": 0}))
                .unwrap_err()
                .code,
            -32602
        );
        for invalid in [
            json!({"expected_revision": 0, "ai_approval": null, "team_enabled_by_default": true}),
            json!({"expected_revision": 0, "team_enabled_by_default": null, "ai_approval": true}),
            json!({"expected_revision": 0, "ai_approval": "true"}),
        ] {
            assert!(serde_json::from_value::<Save>(invalid).is_err());
        }
        assert_snapshot(settings.get().unwrap(), 0, false, false);
    }

    #[test]
    fn legacy_global_settings_default_ai_approval_to_off() {
        let tmp = tempfile::tempdir().unwrap();
        let registry = registry(tmp.path());
        write_fixture(
            &registry.data,
            br#"{"version":1,"revision":7,"team_enabled_by_default":true}"#,
        );
        let settings = open_settings(registry.clone(), false);
        assert_snapshot(settings.get().unwrap(), 7, true, false);
        let reader = worker_reader(&registry.data);
        assert!(!reader());
        let saved = patch(
            &settings,
            json!({"expected_revision": 7, "ai_approval": true}),
        )
        .unwrap();
        assert_snapshot(saved, 8, true, true);
        assert!(reader());
        drop(settings);
        assert_snapshot(open_settings(registry, false).get().unwrap(), 8, true, true);
    }

    #[test]
    fn incomplete_or_unknown_global_settings_are_rejected_without_guessing_defaults() {
        let tmp = tempfile::tempdir().unwrap();
        let registry = registry(tmp.path());
        for bytes in [
            r#"{"version":1,"revision":7}"#.as_bytes().to_vec(),
            r#"{"version":1,"revision":7,"team_enabled_by_default":true,"unknown":false}"#
                .as_bytes()
                .to_vec(),
            r#"{"version":2,"revision":7,"team_enabled_by_default":true}"#
                .as_bytes()
                .to_vec(),
        ] {
            write_fixture(&registry.data, &bytes);
            let settings = open_settings(registry.clone(), true);
            assert_eq!(settings.get().unwrap_err().code, wire::STORAGE_ERROR);
            assert!(!settings.team_enabled());
            assert!(!worker_reader(&registry.data)());
        }
    }

    #[test]
    fn worker_reader_uses_only_the_pinned_private_directory_and_fails_closed() {
        let tmp = tempfile::tempdir().unwrap();
        let registry = registry(tmp.path());
        let directory = &registry.data;
        let md = fs::metadata(directory).unwrap();
        let enabled =
            br#"{"version":1,"revision":1,"team_enabled_by_default":false,"ai_approval":true}"#;
        write_fixture(directory, enabled);
        let reader = worker_reader(directory);
        assert!(reader());

        let pinned = tmp.path().join("pinned-state");
        fs::rename(directory, &pinned).unwrap();
        fs::create_dir(directory).unwrap();
        fs::set_permissions(directory, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(worker_settings_reader(directory, md.dev(), md.ino()).is_err());
        assert!(reader());

        let mut oversized = enabled.to_vec();
        oversized.resize(MAX_BYTES as usize + 1, b' ');
        write_fixture(&pinned, &oversized);
        assert!(!reader());
        write_fixture(&pinned, b"not JSON");
        assert!(!reader());
        write_fixture(&pinned, enabled);
        assert!(reader());
        fs::set_permissions(&pinned, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(worker_settings_reader(&pinned, md.dev(), md.ino()).is_err());
        assert!(!reader());
        fs::set_permissions(&pinned, fs::Permissions::from_mode(0o700)).unwrap();
        fs::remove_file(pinned.join(FILE)).unwrap();
        assert!(!reader());
    }
}
