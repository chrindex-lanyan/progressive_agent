//! Durable ingress/plugin settings overlay at <data_dir>/ingress-settings.json.
//!
//! The overlay is a startup input: a successful save never mutates the running
//! plugin and always requires a Core restart. The file is strict JSON, private
//! 0600, atomically published and bounded. Argument and environment values are
//! stored only as configured but are never logged or used in diagnostics.

use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::config::IngressConfig;

pub const SETTINGS_FILE: &str = "ingress-settings.json";
pub const SETTINGS_VERSION: u32 = 1;
pub const MAX_SETTINGS_BYTES: usize = 1024 * 1024;
pub const MAX_ARGS: usize = 128;
pub const MAX_ARG_BYTES: usize = 16_384;
pub const MAX_ARGS_BYTES: usize = 131_072;
pub const MAX_CONFIG_BYTES: usize = 256 * 1024;
const RESERVED_ENVIRONMENT: &str = "reserved_environment";
const TEMPORARY_PREFIX: &str = ".ingress-settings.pending-";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IngressSource {
    Settings,
    Config,
}

impl IngressSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Settings => "settings",
            Self::Config => "config",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SettingsError {
    kind: &'static str,
    rejected_revision: Option<u64>,
}

impl SettingsError {
    const fn new(kind: &'static str) -> Self {
        Self {
            kind,
            rejected_revision: None,
        }
    }

    pub fn kind(self) -> &'static str {
        self.kind
    }

    pub(crate) fn rejected_revision(self) -> Option<u64> {
        self.rejected_revision
    }

    pub fn warning_code(self) -> String {
        format!("ingress_settings_file_{}", self.kind)
    }
}

impl fmt::Display for SettingsError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "ingress settings file is {}", self.kind)
    }
}

impl std::error::Error for SettingsError {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ValidationError {
    field: &'static str,
    code: &'static str,
}

impl ValidationError {
    const fn new(field: &'static str, code: &'static str) -> Self {
        Self { field, code }
    }

    pub fn field(self) -> &'static str {
        self.field
    }

    pub fn code(self) -> &'static str {
        self.code
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IngressSettingsFile {
    pub version: u32,
    pub revision: u64,
    #[serde(serialize_with = "serialize_overlay_ingress")]
    pub ingress: IngressConfig,
}

fn serialize_overlay_ingress<S>(ingress: &IngressConfig, serializer: S) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    // Keep the on-disk v1 overlay transport-free, independently of the
    // effective config returned by load/save or serialized as startup config.
    let mut fields = serde_json::to_value(ingress).map_err(serde::ser::Error::custom)?;
    if let serde_json::Value::Object(fields) = &mut fields {
        fields.remove("transport");
    }
    fields.serialize(serializer)
}

/// CAS precondition for the overlay, not the running ingress. An absent
/// overlay has effective revision 0. Rejected and effective revisions with
/// the same number never compare equal. The tagged decimal representation
/// round-trips through JavaScript without rounding; numeric input stays valid.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", from = "IngressRevisionInput")]
pub enum IngressRevision {
    Effective(#[serde(serialize_with = "serialize_revision")] u64),
    #[serde(untagged)]
    Rejected {
        #[serde(serialize_with = "serialize_revision")]
        rejected: u64,
    },
}

#[derive(Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum IngressRevisionInput {
    Legacy(u64),
    Effective {
        #[serde(deserialize_with = "deserialize_revision")]
        effective: u64,
    },
    Rejected {
        #[serde(deserialize_with = "deserialize_rejected_revision")]
        rejected: u64,
    },
}

impl From<IngressRevisionInput> for IngressRevision {
    fn from(input: IngressRevisionInput) -> Self {
        match input {
            IngressRevisionInput::Legacy(revision)
            | IngressRevisionInput::Effective {
                effective: revision,
            } => Self::Effective(revision),
            IngressRevisionInput::Rejected { rejected } => Self::Rejected { rejected },
        }
    }
}

impl IngressRevision {
    fn number(self) -> u64 {
        match self {
            Self::Effective(revision) | Self::Rejected { rejected: revision } => revision,
        }
    }
}

fn serialize_revision<S>(revision: &u64, serializer: S) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    serializer.collect_str(revision)
}

fn deserialize_revision<'de, D>(deserializer: D) -> Result<u64, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let text = String::deserialize(deserializer)?;
    match text.parse::<u64>() {
        Ok(revision) if text == revision.to_string() => Ok(revision),
        _ => Err(serde::de::Error::custom("invalid ingress revision")),
    }
}

fn deserialize_rejected_revision<'de, D>(deserializer: D) -> Result<u64, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let revision = deserialize_revision(deserializer)?;
    if revision == 0 {
        return Err(serde::de::Error::custom(
            "invalid rejected ingress revision",
        ));
    }
    Ok(revision)
}

#[derive(Clone)]
pub struct IngressSettings {
    data_dir: PathBuf,
    base: IngressConfig,
    write_lock: Arc<Mutex<()>>,
}

impl IngressSettings {
    pub fn new(data_dir: impl Into<PathBuf>, base: IngressConfig) -> Self {
        Self {
            data_dir: data_dir.into(),
            base,
            write_lock: Arc::new(Mutex::new(())),
        }
    }

    pub fn path(&self) -> PathBuf {
        self.data_dir.join(SETTINGS_FILE)
    }

    pub fn base(&self) -> &IngressConfig {
        &self.base
    }

    pub fn load(&self) -> Result<Option<IngressSettingsFile>, SettingsError> {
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
        let mut file: IngressSettingsFile =
            serde_json::from_slice(&bytes).map_err(|_| SettingsError::new("invalid"))?;
        if file.version != SETTINGS_VERSION || file.revision == 0 {
            return Err(SettingsError::new("invalid"));
        }
        // Only a private, well-formed v1 overlay rejected solely for the new
        // reserved name has a recoverable revision; its values are never used.
        validate_ingress_fields(&file.ingress).map_err(|_| SettingsError::new("invalid"))?;
        file.ingress
            .validate_reserved_environment()
            .map_err(|_| SettingsError {
                kind: RESERVED_ENVIRONMENT,
                rejected_revision: Some(file.revision),
            })?;
        file.ingress.transport = self.base.transport;
        Ok(Some(file))
    }

    pub fn startup(&self) -> (IngressConfig, IngressSource, Option<String>) {
        match self.load() {
            Ok(Some(file)) => (file.ingress, IngressSource::Settings, None),
            Ok(None) => (self.base.clone(), IngressSource::Config, None),
            Err(error) => (
                self.base.clone(),
                IngressSource::Config,
                Some(error.warning_code()),
            ),
        }
    }

    pub fn revision(&self) -> Result<u64, SettingsError> {
        Ok(self.load()?.map_or(0, |file| file.revision))
    }

    fn cas_revision(&self) -> Result<IngressRevision, SettingsError> {
        match self.revision() {
            Ok(revision) => Ok(IngressRevision::Effective(revision)),
            Err(error) => error
                .rejected_revision()
                .map(|rejected| IngressRevision::Rejected { rejected })
                .ok_or(error),
        }
    }

    pub fn save(
        &self,
        ingress: &IngressConfig,
        expected_revision: Option<IngressRevision>,
    ) -> Result<IngressSettingsFile, SaveError> {
        validate_ingress(ingress).map_err(SaveError::Invalid)?;
        let _guard = self
            .write_lock
            .lock()
            .map_err(|_| SaveError::File(SettingsError::new("write_failed")))?;
        let current = self.cas_revision().map_err(SaveError::File)?;
        match (expected_revision, current) {
            (Some(expected), _) if expected != current => {
                return Err(SaveError::Conflict(current.number()));
            }
            (None, IngressRevision::Rejected { .. }) => {
                return Err(SaveError::File(SettingsError::new(RESERVED_ENVIRONMENT)));
            }
            _ => {}
        }
        let revision = current
            .number()
            .checked_add(1)
            .ok_or(SaveError::File(SettingsError::new("write_failed")))?;
        let file = IngressSettingsFile {
            version: SETTINGS_VERSION,
            revision,
            ingress: IngressConfig {
                transport: self.base.transport,
                ..ingress.clone()
            },
        };
        let bytes = serde_json::to_vec_pretty(&file)
            .map_err(|_| SaveError::File(SettingsError::new("invalid")))?;
        if bytes.len() > MAX_SETTINGS_BYTES {
            return Err(SaveError::File(SettingsError::new("oversized")));
        }
        publish(&self.data_dir, &bytes).map_err(SaveError::File)?;
        Ok(file)
    }

    pub fn reset(&self, expected_revision: Option<IngressRevision>) -> Result<(), ResetError> {
        let _guard = self
            .write_lock
            .lock()
            .map_err(|_| ResetError::File(SettingsError::new("write_failed")))?;
        // Only an explicitly unconditional reset may discard an unreadable or
        // corrupt overlay. A CAS reset must recognize the exact kind and revision.
        if let Some(expected) = expected_revision {
            let current = self.cas_revision().map_err(ResetError::File)?;
            if expected != current {
                return Err(ResetError::Conflict(current.number()));
            }
        }
        match fs::remove_file(self.path()) {
            Ok(()) => sync_dir(&self.data_dir).map_err(ResetError::File),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(_) => Err(ResetError::File(SettingsError::new("write_failed"))),
        }
    }
}

#[derive(Debug)]
pub enum SaveError {
    Invalid(ValidationError),
    Conflict(u64),
    File(SettingsError),
}

#[derive(Debug)]
pub enum ResetError {
    Conflict(u64),
    File(SettingsError),
}

pub fn validate_ingress(ingress: &IngressConfig) -> Result<(), ValidationError> {
    ingress
        .validate_reserved_environment()
        .map_err(|error| ValidationError::new(error.field(), RESERVED_ENVIRONMENT))?;
    validate_ingress_fields(ingress)
}

fn validate_ingress_fields(ingress: &IngressConfig) -> Result<(), ValidationError> {
    if ingress.name.trim().is_empty()
        || ingress.name.len() > 512
        || ingress.name.chars().any(char::is_control)
    {
        return Err(ValidationError::new("name", "invalid_name"));
    }
    if ingress.startup_timeout_ms == 0 {
        return Err(ValidationError::new("startup_timeout_ms", "out_of_range"));
    }
    if ingress.shutdown_timeout_ms == 0 {
        return Err(ValidationError::new("shutdown_timeout_ms", "out_of_range"));
    }
    if ingress.args.len() > MAX_ARGS {
        return Err(ValidationError::new("args", "too_many"));
    }
    let mut argument_bytes = 0usize;
    for argument in &ingress.args {
        if argument.len() > MAX_ARG_BYTES || argument.as_bytes().contains(&0) {
            return Err(ValidationError::new("args", "invalid_arg"));
        }
        argument_bytes = argument_bytes.saturating_add(argument.len());
    }
    if argument_bytes > MAX_ARGS_BYTES {
        return Err(ValidationError::new("args", "too_large"));
    }
    if let Some(command) = ingress.command.as_ref() {
        validate_absolute_path(command, "command")?;
    }
    if let Some(cwd) = ingress.cwd.as_ref() {
        validate_absolute_path(cwd, "cwd")?;
    }
    if ingress.env_allowlist.len() > 128 {
        return Err(ValidationError::new("env_allowlist", "too_many"));
    }
    for name in &ingress.env_allowlist {
        if !valid_environment_name(name) || unsafe_ingress_environment(name) {
            return Err(ValidationError::new("env_allowlist", "unsafe_environment"));
        }
    }
    if !ingress.config.is_object() {
        return Err(ValidationError::new("config", "not_object"));
    }
    let bytes = serde_json::to_vec(&ingress.config)
        .map_err(|_| ValidationError::new("config", "not_serializable"))?;
    if bytes.len() > MAX_CONFIG_BYTES {
        return Err(ValidationError::new("config", "too_large"));
    }
    Ok(())
}

fn validate_absolute_path(path: &Path, field: &'static str) -> Result<(), ValidationError> {
    if !path.is_absolute() {
        return Err(ValidationError::new(field, "relative_path"));
    }
    let bytes = path.as_os_str().as_encoded_bytes();
    if bytes.iter().any(|byte| *byte < 0x20 || *byte == 0x7f)
        || path.to_string_lossy().chars().any(char::is_control)
    {
        return Err(ValidationError::new(field, "control_character"));
    }
    Ok(())
}

fn valid_environment_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        && !name.as_bytes()[0].is_ascii_digit()
}

fn unsafe_ingress_environment(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    const EXACT: [&str; 20] = [
        "ENV",
        "IFS",
        "SHELLOPTS",
        "BASHOPTS",
        "GCONV_PATH",
        "LOCPATH",
        "SSLKEYLOGFILE",
        "ZDOTDIR",
        "CDPATH",
        "FPATH",
        "PROMPT_COMMAND",
        "PS4",
        "COMSPEC",
        "PERL5OPT",
        "PERL5LIB",
        "RUBYOPT",
        "NODE_OPTIONS",
        "NODE_PATH",
        "GIT_CONFIG",
        "GIT_CONFIG_GLOBAL",
    ];
    const PREFIXES: [&str; 12] = [
        "LD_", "DYLD_", "BASH", "PYTHON", "PERL", "RUBY", "NODE_", "JAVA_", "DOTNET_", "MONO_",
        "BUNDLE_", "NPM_",
    ];
    EXACT.contains(&upper.as_str()) || PREFIXES.iter().any(|prefix| upper.starts_with(prefix))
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
#[path = "../tests/unit/ingress_settings.rs"]
mod tests;
