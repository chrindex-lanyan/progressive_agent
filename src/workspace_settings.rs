//! Durable single-folder workspace selection overlay.
//!
//! The overlay is a startup input: a successful save never changes the live
//! Storage or ToolHost. It stores one canonical absolute directory as strict
//! JSON, is private 0600, atomically published, revision-CAS guarded, and falls
//! back to the TOML/ENV baseline when unreadable or invalid.

use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

pub const SETTINGS_FILE: &str = "workspace-settings.json";
pub const SETTINGS_VERSION: u32 = 1;
pub const MAX_SETTINGS_BYTES: usize = 1024 * 1024;
pub const MAX_PATH_BYTES: usize = 8192;
const TEMPORARY_PREFIX: &str = ".workspace-settings.pending-";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WorkspaceSource {
    Settings,
    Config,
}

impl WorkspaceSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Settings => "settings",
            Self::Config => "config",
        }
    }
}

/// Static file-level diagnostic; never contains a path or content.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SettingsError {
    kind: &'static str,
}

impl SettingsError {
    const fn new(kind: &'static str) -> Self {
        Self { kind }
    }

    pub fn kind(self) -> &'static str {
        self.kind
    }

    pub fn warning_code(self) -> String {
        format!("workspace_settings_file_{}", self.kind)
    }
}

impl fmt::Display for SettingsError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "workspace settings file is {}", self.kind)
    }
}

impl std::error::Error for SettingsError {}

/// Static path validation failure. Never repeats the submitted path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PathError {
    Empty,
    NotAbsolute,
    TooLong,
    Control,
    NotUtf8,
    NotFound,
    NotDirectory,
    Unreadable,
    Root,
    IdentityChanged,
    DataDirOverlap,
}

impl PathError {
    pub fn code(self) -> &'static str {
        match self {
            Self::Empty => "empty_path",
            Self::NotAbsolute => "absolute_path_required",
            Self::TooLong => "path_too_long",
            Self::Control => "control_character",
            Self::NotUtf8 => "not_utf8",
            Self::NotFound => "path_not_found",
            Self::NotDirectory => "not_a_directory",
            Self::Unreadable => "path_unreadable",
            Self::Root => "filesystem_root_not_allowed",
            Self::IdentityChanged => "path_identity_changed",
            Self::DataDirOverlap => "data_dir_overlap",
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceSettingsFile {
    pub version: u32,
    pub revision: u64,
    pub workspace_dir: String,
}

/// Owner of the durable workspace selection and the TOML/ENV reset baseline.
#[derive(Clone)]
pub struct WorkspaceSettings {
    data_dir: PathBuf,
    base: PathBuf,
    /// Clones share the same load-compare-publish critical section.
    write_lock: Arc<Mutex<()>>,
}

impl WorkspaceSettings {
    pub fn new(data_dir: impl Into<PathBuf>, base: impl Into<PathBuf>) -> Self {
        Self {
            data_dir: data_dir.into(),
            base: base.into(),
            write_lock: Arc::new(Mutex::new(())),
        }
    }

    pub fn path(&self) -> PathBuf {
        self.data_dir.join(SETTINGS_FILE)
    }

    pub fn base(&self) -> &Path {
        &self.base
    }

    /// Structural read only. Path existence/canonical identity is checked by
    /// startup/view/save so a temporarily missing folder can still be repaired.
    pub fn load(&self) -> Result<Option<WorkspaceSettingsFile>, SettingsError> {
        let path = self.path();
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err(SettingsError::new("unreadable")),
        };
        if !metadata.is_file() || metadata.file_type().is_symlink() {
            return Err(SettingsError::new("insecure"));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if metadata.nlink() != 1 || metadata.mode() & 0o077 != 0 {
                return Err(SettingsError::new("insecure"));
            }
        }
        let length = usize::try_from(metadata.len()).unwrap_or(usize::MAX);
        if length > MAX_SETTINGS_BYTES {
            return Err(SettingsError::new("oversized"));
        }
        let bytes = fs::read(&path).map_err(|_| SettingsError::new("unreadable"))?;
        if bytes.len() > MAX_SETTINGS_BYTES {
            return Err(SettingsError::new("oversized"));
        }
        let file: WorkspaceSettingsFile =
            serde_json::from_slice(&bytes).map_err(|_| SettingsError::new("invalid"))?;
        if file.version != SETTINGS_VERSION
            || file.revision == 0
            || structural_path(&file.workspace_dir).is_err()
        {
            return Err(SettingsError::new("invalid"));
        }
        Ok(Some(file))
    }

    /// Effective startup path and static warning. A valid overlay must name an
    /// existing canonical directory whose identity has not changed.
    pub fn startup(&self) -> (PathBuf, WorkspaceSource, Option<String>) {
        match self.load() {
            Ok(Some(file)) => match self.validate_stored(&file.workspace_dir) {
                Ok(path) => (PathBuf::from(path), WorkspaceSource::Settings, None),
                Err(_) => (
                    self.base.clone(),
                    WorkspaceSource::Config,
                    Some("workspace_settings_path_invalid".to_owned()),
                ),
            },
            Ok(None) => (self.base.clone(), WorkspaceSource::Config, None),
            Err(error) => (
                self.base.clone(),
                WorkspaceSource::Config,
                Some(error.warning_code()),
            ),
        }
    }

    /// Read-only view for the settings API. An invalid overlay keeps its
    /// revision so the client can repair it with a CAS save, but the effective
    /// path falls back to the configured baseline.
    pub fn view(&self) -> (String, WorkspaceSource, u64, Vec<String>) {
        match self.load() {
            Ok(Some(file)) => match self.validate_stored(&file.workspace_dir) {
                Ok(path) => (path, WorkspaceSource::Settings, file.revision, Vec::new()),
                Err(_) => (
                    display_path(&self.base),
                    WorkspaceSource::Config,
                    file.revision,
                    vec!["workspace_settings_path_invalid".to_owned()],
                ),
            },
            Ok(None) => (
                display_path(&self.base),
                WorkspaceSource::Config,
                0,
                Vec::new(),
            ),
            Err(error) => (
                display_path(&self.base),
                WorkspaceSource::Config,
                0,
                vec![error.warning_code()],
            ),
        }
    }

    pub fn save(
        &self,
        workspace_dir: &str,
        expected_revision: Option<u64>,
    ) -> Result<WorkspaceSettingsFile, SaveError> {
        let canonical = self
            .validate_user_path(workspace_dir)
            .map_err(SaveError::Invalid)?;
        let _guard = self.write_lock.lock().unwrap_or_else(|e| e.into_inner());
        // A corrupt/unusable overlay reports revision 0 in view(). Allowing a
        // CAS-0 or unguarded save to replace it gives the UI a recovery path;
        // the write is still atomic/private and never touches user content.
        let current = match self.load() {
            Ok(current) => current,
            Err(_) if expected_revision.is_none() || expected_revision == Some(0) => None,
            Err(error) => return Err(SaveError::File(error)),
        };
        let current_revision = current.as_ref().map_or(0, |file| file.revision);
        if current.is_some() && expected_revision.is_none() {
            return Err(SaveError::Conflict(current_revision));
        }
        if let Some(expected) = expected_revision
            && expected != current_revision
        {
            return Err(SaveError::Conflict(current_revision));
        }
        let revision = current_revision
            .checked_add(1)
            .ok_or(SaveError::File(SettingsError::new("write_failed")))?;
        let file = WorkspaceSettingsFile {
            version: SETTINGS_VERSION,
            revision,
            workspace_dir: canonical,
        };
        let bytes = serde_json::to_vec_pretty(&file)
            .map_err(|_| SaveError::File(SettingsError::new("invalid")))?;
        if bytes.len() > MAX_SETTINGS_BYTES {
            return Err(SaveError::File(SettingsError::new("oversized")));
        }
        publish(&self.data_dir, &bytes).map_err(SaveError::File)?;
        Ok(file)
    }

    pub fn reset(&self, expected_revision: Option<u64>) -> Result<(), ResetError> {
        let _guard = self.write_lock.lock().unwrap_or_else(|e| e.into_inner());
        let current = self.load();
        let current_revision = match current {
            Ok(Some(file)) => {
                if expected_revision.is_none() {
                    return Err(ResetError::Conflict(file.revision));
                }
                Some(file.revision)
            }
            Ok(None) => Some(0),
            Err(error) => {
                if expected_revision.is_some_and(|expected| expected != 0) {
                    return Err(ResetError::File(error));
                }
                None
            }
        };
        if let (Some(expected), Some(current)) = (expected_revision, current_revision)
            && expected != current
        {
            return Err(ResetError::Conflict(current));
        }
        match fs::remove_file(self.path()) {
            Ok(()) => sync_dir(&self.data_dir).map_err(ResetError::File),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(_) => Err(ResetError::File(SettingsError::new("write_failed"))),
        }
    }

    pub(crate) fn validate_user_path(&self, submitted: &str) -> Result<String, PathError> {
        structural_path(submitted)?;
        self.validate_fs_path(Path::new(submitted), true)
    }

    fn validate_stored(&self, stored: &str) -> Result<String, PathError> {
        structural_path(stored)?;
        self.validate_fs_path(Path::new(stored), false)
    }

    fn validate_fs_path(&self, path: &Path, allow_symlink: bool) -> Result<String, PathError> {
        let canonical = fs::canonicalize(path).map_err(|_| PathError::NotFound)?;
        let metadata = fs::metadata(&canonical).map_err(|_| PathError::Unreadable)?;
        if !metadata.is_dir() {
            return Err(PathError::NotDirectory);
        }
        if canonical.parent().is_none() {
            return Err(PathError::Root);
        }
        if !allow_symlink
            && fs::symlink_metadata(path).is_ok_and(|item| item.file_type().is_symlink())
        {
            return Err(PathError::IdentityChanged);
        }
        let canonical = canonical.to_str().ok_or(PathError::NotUtf8)?.to_owned();
        if !allow_symlink && canonical != path.to_str().unwrap_or("") {
            return Err(PathError::IdentityChanged);
        }
        if fs::read_dir(&canonical).is_err() {
            return Err(PathError::Unreadable);
        }
        let data_dir = fs::canonicalize(&self.data_dir).unwrap_or_else(|_| self.data_dir.clone());
        let canonical_path = Path::new(&canonical);
        if canonical_path == data_dir || canonical_path.starts_with(&data_dir) {
            return Err(PathError::DataDirOverlap);
        }
        Ok(canonical)
    }
}

fn structural_path(value: &str) -> Result<(), PathError> {
    if value.is_empty() {
        return Err(PathError::Empty);
    }
    if value.len() > MAX_PATH_BYTES {
        return Err(PathError::TooLong);
    }
    if value.chars().any(char::is_control) {
        return Err(PathError::Control);
    }
    let path = Path::new(value);
    if !path.is_absolute() {
        return Err(PathError::NotAbsolute);
    }
    Ok(())
}

fn display_path(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

pub fn limits() -> Value {
    json!({
        "max_path_bytes": MAX_PATH_BYTES,
        "must_exist": true,
        "directory_only": true,
    })
}

#[derive(Debug)]
pub enum SaveError {
    Invalid(PathError),
    Conflict(u64),
    File(SettingsError),
}

#[derive(Debug)]
pub enum ResetError {
    Conflict(u64),
    File(SettingsError),
}

fn publish(data_dir: &Path, bytes: &[u8]) -> Result<(), SettingsError> {
    ensure_private_dir(data_dir)?;
    let target = data_dir.join(SETTINGS_FILE);
    let temporary = data_dir.join(format!("{TEMPORARY_PREFIX}{}", Uuid::new_v4()));
    let result = write_private(&temporary, bytes)
        .and_then(|()| {
            fs::rename(&temporary, &target).map_err(|_| SettingsError::new("write_failed"))
        })
        .and_then(|()| sync_dir(data_dir));
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

fn write_private(path: &Path, bytes: &[u8]) -> Result<(), SettingsError> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(path)
        .map_err(|_| SettingsError::new("write_failed"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(0o600))
            .map_err(|_| SettingsError::new("write_failed"))?;
    }
    file.write_all(bytes)
        .map_err(|_| SettingsError::new("write_failed"))?;
    file.sync_all()
        .map_err(|_| SettingsError::new("write_failed"))?;
    Ok(())
}

fn ensure_private_dir(path: &Path) -> Result<(), SettingsError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            if !metadata.is_dir() || metadata.file_type().is_symlink() {
                return Err(SettingsError::new("insecure"));
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                if metadata.mode() & 0o077 != 0 {
                    return Err(SettingsError::new("insecure"));
                }
            }
            Ok(())
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let mut builder = fs::DirBuilder::new();
            builder.recursive(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            builder
                .create(path)
                .map_err(|_| SettingsError::new("write_failed"))
        }
        Err(_) => Err(SettingsError::new("unreadable")),
    }
}

fn sync_dir(path: &Path) -> Result<(), SettingsError> {
    #[cfg(unix)]
    {
        File::open(path)
            .and_then(|directory| directory.sync_all())
            .map_err(|_| SettingsError::new("write_failed"))
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Ok(())
    }
}

#[cfg(test)]
#[path = "../tests/unit/workspace_settings.rs"]
mod tests;
