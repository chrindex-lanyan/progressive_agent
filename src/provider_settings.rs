//! Durable provider catalog overlay at `<data_dir>/provider-catalog.json`.
//!
//! The file contains exactly the same [`ProviderCatalog`] JSON shape the manual
//! TOML catalog describes, so the UI can edit a catalog that already survived
//! startup. It never contains a credential value: a provider names the
//! environment variable to read in `api_key_env`, and transport secrets are
//! referenced by environment variable name as well. Writes are validated first,
//! published atomically with mode 0600, and only a complete file is ever
//! visible. A missing or unusable file falls back to the TOML-derived base
//! catalog, which is also retained for an explicit reset.

use std::collections::BTreeSet;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::providers::catalog::{ContextWindowSource, MaxOutputSource, ProviderCatalog};

/// File name relative to the storage data directory. Clients receive only this
/// name; a resolved filesystem path is never part of an RPC payload.
pub const SETTINGS_FILE: &str = "provider-catalog.json";

/// Upper bound for the parsed JSON file and for one atomic publication.
const MAX_SETTINGS_BYTES: usize = 4 * 1024 * 1024;
/// Directory below the data directory holding only managed credential files.
pub const MANAGED_KEY_DIR: &str = "provider-keys";
/// A directly submitted API key is bounded before it can become an asset.
pub const MAX_API_KEY_BYTES: usize = 8192;
const KEY_TEMPORARY_PREFIX: &str = ".provider-key.pending-";
/// Temporary names are unique per write and removed on failure. They never
/// carry a suffix a client could mistake for the settings file.
const TEMPORARY_PREFIX: &str = ".provider-catalog.pending-";

/// Where the live catalog came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CatalogSource {
    /// The durable settings file below the data directory.
    Settings,
    /// The TOML (or legacy provider) catalog loaded at startup.
    Config,
}

impl CatalogSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Settings => "settings",
            Self::Config => "config",
        }
    }
}

/// Static, non-secret diagnostics for the settings file. No path, catalog
/// value or environment variable value is ever part of an error.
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
}

impl fmt::Display for SettingsError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "provider settings file is {}", self.kind)
    }
}

impl std::error::Error for SettingsError {}

/// Resolve an existing reference, or stage a missing ordinary suffix under its
/// nearest existing ancestor. Dangling aliases and other lookup failures must
/// not be mistaken for an absent leaf. Never read the file.
pub(crate) fn resolve_credential_reference(path: &Path) -> std::io::Result<PathBuf> {
    use std::{io, path::Component};

    let unavailable = || io::Error::other("cannot resolve configured credential reference");
    if !path.is_absolute() {
        return Err(unavailable());
    }
    for ancestor in path.ancestors() {
        match ancestor.canonicalize() {
            Ok(resolved) => {
                let suffix = path.strip_prefix(ancestor).map_err(|_| unavailable())?;
                if !suffix
                    .components()
                    .all(|part| matches!(part, Component::Normal(_)))
                {
                    return Err(unavailable());
                }
                return Ok(resolved.join(suffix));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                match fs::symlink_metadata(ancestor) {
                    Err(error) if error.kind() == io::ErrorKind::NotFound => (),
                    Ok(_) => return Err(error),
                    Err(error) => return Err(error),
                }
            }
            Err(_) => return Err(unavailable()),
        }
    }
    Err(unavailable())
}

/// Owner of the durable catalog overlay and of the TOML base catalog a reset
/// restores. Persistence itself is stateless: callers serialize concurrent
/// save/reset operations around this value, never inside a filesystem helper.
#[derive(Clone)]
pub struct ProviderSettings {
    data_dir: PathBuf,
    base: ProviderCatalog,
    workbench_credentials: Option<std::sync::Arc<WorkbenchCredentials>>,
}

enum RegistryBoundary {
    Separate,
    Nested(PathBuf),
    SharedRoot { managed_dir: PathBuf },
}

struct WorkbenchCredentials {
    data: PathBuf,
    registry: RegistryBoundary,
    reserved_files: BTreeSet<String>,
}

pub(crate) fn valid_workbench_reference_name(path: &Path) -> bool {
    path.is_absolute()
        && !path
            .components()
            .any(|part| matches!(part, std::path::Component::ParentDir))
}

/// Compare the original and resolved names, not file contents.
pub(crate) fn credential_reference_binding(original: &Path, resolved: &Path) -> String {
    let mut hash = Sha256::new();
    for path in [original, resolved] {
        let bytes = path.as_os_str().as_encoded_bytes();
        hash.update((bytes.len() as u64).to_le_bytes());
        hash.update(bytes);
    }
    format!("{:x}", hash.finalize())
}

/// The editable RPC shape always contains concrete numeric limits. In the
/// durable overlay, omit only internally known fallbacks so loading the same
/// shape reconstructs their provenance without adding user-editable fields.
fn persisted_value(catalog: &ProviderCatalog) -> serde_json::Result<serde_json::Value> {
    let mut value = serde_json::to_value(catalog)?;
    for (provider_id, provider) in &catalog.providers {
        for (model_id, model) in &provider.models {
            let Some(model_value) = value
                .get_mut("providers")
                .and_then(|providers| providers.get_mut(provider_id.as_str()))
                .and_then(|provider| provider.get_mut("models"))
                .and_then(|models| models.get_mut(model_id.as_str()))
                .and_then(|model| model.as_object_mut())
            else {
                continue;
            };
            if model.context_window_source == ContextWindowSource::DefaultFallback {
                model_value.remove("context_window");
            }
            if model.max_output_source == MaxOutputSource::DefaultFallback {
                model_value.remove("max_output_tokens");
            }
        }
    }
    Ok(value)
}

impl ProviderSettings {
    /// The base catalog is validated by the caller before startup wiring; a
    /// reset publishes a fresh registry from it and never touches the network.
    pub fn new(data_dir: impl Into<PathBuf>, base: ProviderCatalog) -> Self {
        Self {
            data_dir: data_dir.into(),
            base,
            workbench_credentials: None,
        }
    }

    /// Keep managed workers from publishing a late external reference that a
    /// different, already-running worker can see. Only this private DataDir
    /// and the external file references reserved by the workbench at startup
    /// are eligible. Explicit per-worker overlays cannot reserve new files.
    #[doc(hidden)]
    pub fn pin_workbench_credentials(
        &mut self,
        reserved_pairs: &[(PathBuf, PathBuf)],
        registry: Option<&Path>,
    ) -> std::io::Result<()> {
        use crate::providers::catalog::MAX_PROVIDERS;
        if reserved_pairs.len() > MAX_PROVIDERS * 2
            || reserved_pairs.iter().any(|(original, registered)| {
                !valid_workbench_reference_name(original)
                    || !valid_workbench_reference_name(registered)
            })
        {
            return Err(std::io::Error::other(
                "invalid workbench credential reservations",
            ));
        }
        let data = self.data_dir.canonicalize()?;
        let registry = match registry.map(Path::canonicalize).transpose()? {
            Some(registry) if registry == data => RegistryBoundary::SharedRoot {
                // Explicit `[workspaces]` mode shares `<data>` between the registry
                // and host-global settings (`provider-catalog.json`, `provider-keys/`).
                // Only strict children of `<data>/provider-keys/` are eligible private
                // credentials; everything else under `<data>` (such as `ingress-token`,
                // `ingress-settings.json`, `custom.key`, or `workers/`) overlaps host state.
                managed_dir: data.join(MANAGED_KEY_DIR),
            },
            Some(registry) if registry.starts_with(&data) => RegistryBoundary::Nested(registry),
            _ => RegistryBoundary::Separate,
        };
        self.workbench_credentials = Some(std::sync::Arc::new(WorkbenchCredentials {
            data,
            registry,
            reserved_files: reserved_pairs
                .iter()
                .map(|(original, registered)| credential_reference_binding(original, registered))
                .collect(),
        }));
        Ok(())
    }

    /// Apply the same managed-workbench admission before startup and hot publication.
    /// Errors identify the field and decision, never a filesystem name.
    pub fn check_workbench_credentials(
        &self,
        catalog: &ProviderCatalog,
    ) -> Result<(), crate::wire::RpcError> {
        let Some(boundary) = &self.workbench_credentials else {
            return Ok(());
        };
        for path in catalog.credential_file_paths() {
            let fail = |code, message| {
                crate::wire::RpcError::invalid_params(message)
                    .with_data(serde_json::json!({"field": "api_key_file", "code": code}))
            };
            if !valid_workbench_reference_name(path) {
                return Err(fail(
                    "invalid_workbench_credential_reference",
                    "managed workbench credential reference must be absolute and must not contain parent directory components",
                ));
            }
            let current = resolve_credential_reference(path).map_err(|_| {
                fail(
                    "credential_reference_unavailable",
                    "provider credential reference cannot be resolved",
                )
            })?;
            let private_child = |candidate: &Path| match &boundary.registry {
                RegistryBoundary::SharedRoot { managed_dir } => {
                    candidate != managed_dir && candidate.starts_with(managed_dir)
                }
                RegistryBoundary::Separate | RegistryBoundary::Nested(_) => {
                    candidate != boundary.data && candidate.starts_with(&boundary.data)
                }
            };
            // A shared owner can contain the registry, but the parent rejects
            // credential exclusions inside its registry. Apply the same rule
            // before a hot save; in explicit shared-root mode only strict
            // children of `<data>/provider-keys/` are exempt.
            let overlaps_registry = match &boundary.registry {
                RegistryBoundary::Separate => false,
                RegistryBoundary::Nested(registry) => {
                    path.starts_with(registry) || current.starts_with(registry)
                }
                RegistryBoundary::SharedRoot { .. } => {
                    (path.starts_with(&boundary.data) && !private_child(path))
                        || (current.starts_with(&boundary.data) && !private_child(&current))
                }
            };
            if overlaps_registry {
                return Err(fail(
                    "credential_reference_overlaps_workbench_state",
                    "provider credential reference must be outside the shared workbench registry",
                ));
            }
            if private_child(path) && private_child(&current) {
                continue;
            }
            if !private_child(path)
                && boundary
                    .reserved_files
                    .contains(&credential_reference_binding(path, &current))
            {
                continue;
            }
            return Err(fail(
                "credential_reference_requires_workbench_startup",
                "external credential files must be reserved at workbench startup; use a managed key or an environment variable for a hot update",
            ));
        }
        Ok(())
    }

    /// `<data_dir>/provider-catalog.json`.
    pub fn path(&self) -> PathBuf {
        self.data_dir.join(SETTINGS_FILE)
    }

    /// Load the validated durable overlay, or retain the configured baseline.
    pub fn startup(&self) -> (ProviderCatalog, CatalogSource) {
        match self.load() {
            Ok(Some(catalog)) if catalog.validate().is_ok() => (catalog, CatalogSource::Settings),
            Ok(Some(_)) => {
                log::warn!("provider settings file is invalid; using the configured catalog");
                (self.base.clone(), CatalogSource::Config)
            }
            Ok(None) => (self.base.clone(), CatalogSource::Config),
            Err(error) => {
                log::warn!(
                    "provider settings file is unusable ({}); using the configured catalog",
                    error.kind()
                );
                (self.base.clone(), CatalogSource::Config)
            }
        }
    }

    /// TOML-derived catalog kept for reset.
    pub fn base(&self) -> &ProviderCatalog {
        &self.base
    }

    /// Legacy managed credential path, retained for existing catalog references.
    /// New writes use immutable generation paths instead of replacing this file.
    pub fn managed_key_path(&self, provider_id: &str) -> PathBuf {
        let digest = Sha256::digest(provider_id.as_bytes());
        self.data_dir
            .join(MANAGED_KEY_DIR)
            .join(format!("{digest:x}.key"))
    }

    /// A fresh immutable key generation, staged before publishing its catalog.
    pub fn new_managed_key_path(&self, provider_id: &str) -> PathBuf {
        let digest = Sha256::digest(provider_id.as_bytes());
        self.data_dir
            .join(MANAGED_KEY_DIR)
            .join(format!("{digest:x}.{}.key", Uuid::new_v4()))
    }

    /// Accepts the legacy fixed path and this provider's generated paths only.
    pub fn owns_managed_key(&self, provider_id: &str, path: &Path) -> bool {
        if path == self.managed_key_path(provider_id) {
            return true;
        }
        if path.parent() != Some(self.data_dir.join(MANAGED_KEY_DIR).as_path()) {
            return false;
        }
        let digest = Sha256::digest(provider_id.as_bytes());
        let prefix = format!("{digest:x}.");
        path.file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.strip_prefix(&prefix))
            .and_then(|name| name.strip_suffix(".key"))
            .is_some_and(|name| {
                Uuid::parse_str(name)
                    .is_ok_and(|id| id.get_version_num() == 4 && id.to_string() == name)
            })
    }

    /// Writes a new private generation without ever replacing a live key.
    pub fn write_managed_key(
        &self,
        provider_id: &str,
        target: &Path,
        key: &str,
    ) -> Result<(), SettingsError> {
        if key.is_empty()
            || key.len() > MAX_API_KEY_BYTES
            || !self.owns_managed_key(provider_id, target)
            || target == self.managed_key_path(provider_id)
        {
            return Err(SettingsError::new("invalid"));
        }
        ensure_private_dir(&self.data_dir)?;
        let directory = self.data_dir.join(MANAGED_KEY_DIR);
        ensure_private_dir(&directory)?;
        write_private(target, key.as_bytes())?;
        sync_dir(&directory)?;
        sync_dir(&self.data_dir)
    }

    /// True when this provider's managed key file exists and is a non-empty,
    /// regular, private (0600, single-link) readable file. Used to decide
    /// whether a live managed reference remains authoritative across a stale
    /// catalog save; external paths are never inspected by the authority
    /// guard.
    pub fn managed_key_is_secure(&self, provider_id: &str, path: &Path) -> bool {
        if !self.owns_managed_key(provider_id, path) {
            return false;
        }
        let metadata = match fs::symlink_metadata(path) {
            Ok(metadata) => metadata,
            Err(_) => return false,
        };
        if !metadata.is_file() || metadata.file_type().is_symlink() || metadata.len() == 0 {
            return false;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if metadata.nlink() != 1 || metadata.mode() & 0o077 != 0 {
                return false;
            }
        }
        File::open(path).is_ok()
    }

    fn unreferenced_managed_keys(
        &self,
        referenced: &BTreeSet<PathBuf>,
    ) -> Result<Vec<PathBuf>, SettingsError> {
        let directory = self.data_dir.join(MANAGED_KEY_DIR);
        match fs::symlink_metadata(&directory) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(_) => return Err(SettingsError::new("unreadable")),
            Ok(_) => ensure_private_dir(&directory)?,
        }
        let mut paths = Vec::new();
        for entry in fs::read_dir(&directory).map_err(|_| SettingsError::new("unreadable"))? {
            let entry = entry.map_err(|_| SettingsError::new("unreadable"))?;
            let path = entry.path();
            if !referenced.contains(&path)
                && entry.file_name().to_str().is_some_and(is_managed_key_name)
            {
                paths.push(path);
            }
        }
        Ok(paths)
    }

    /// Read-only warning state also survives Core restart; retry happens on an
    /// explicit save/reset, never as a side effect of reading settings.
    pub fn managed_key_cleanup_pending(&self, referenced: &BTreeSet<PathBuf>) -> bool {
        self.unreferenced_managed_keys(referenced)
            .map_or(true, |paths| !paths.is_empty())
    }

    /// Called only after catalog commit. Failed physical deletion leaves an
    /// unreferenced key and is reported as a warning, not a failed catalog save.
    pub fn prune_unreferenced_managed_keys(
        &self,
        referenced: &BTreeSet<PathBuf>,
    ) -> Result<(), SettingsError> {
        let directory = self.data_dir.join(MANAGED_KEY_DIR);
        let paths = self.unreferenced_managed_keys(referenced)?;
        if paths.is_empty() {
            return Ok(());
        }
        for path in paths {
            match fs::remove_file(path) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => return Err(SettingsError::new("write_failed")),
            }
        }
        sync_dir(&directory)
    }

    /// Stable content-addressed revision used by settings CAS and the UI.
    ///
    /// An effective overlay reports the lowercase SHA-256 of its exact persisted
    /// bytes, so the value is identical after a restart and does not depend on
    /// any process-local state. With no effective overlay (missing or rejected;
    /// startup then uses the configured base catalog), the canonical base JSON is
    /// hashed and prefixed with `config:`. The prefix also guarantees that an
    /// overlay digest can never be confused with the configured baseline.
    pub fn revision(&self) -> Result<String, SettingsError> {
        match self.load() {
            // Startup also rejects a semantically invalid overlay and keeps the
            // configured catalog, so such a file is not an effective revision.
            Ok(Some(catalog)) if catalog.validate().is_ok() => {
                let bytes = fs::read(self.path()).map_err(|_| SettingsError::new("unreadable"))?;
                if bytes.len() > MAX_SETTINGS_BYTES {
                    return Err(SettingsError::new("oversized"));
                }
                Ok(format!("{:x}", Sha256::digest(&bytes)))
            }
            // A rejected (malformed, insecure, or semantically invalid) file is
            // reported by startup and is not the effective catalog, so its
            // revision is the configured baseline.
            Ok(Some(_)) | Ok(None) | Err(_) => self.config_revision(),
        }
    }

    /// Revision of the TOML-derived baseline, independent of the overlay.
    pub fn config_revision(&self) -> Result<String, SettingsError> {
        let bytes = serde_json::to_vec(&self.base).map_err(|_| SettingsError::new("invalid"))?;
        Ok(format!("config:{:x}", Sha256::digest(&bytes)))
    }

    /// Reads the overlay, downgrading valid legacy search Allow to Ask in memory.
    /// Other semantic invalidity is left for the caller to reject as before.
    ///
    /// `Ok(None)` means the file is absent and startup uses the base catalog.
    /// `Err` means the file exists but is not a private, bounded, strict JSON
    /// catalog; startup must fall back to the base catalog. The caller decides
    /// whether to log and whether to keep the rejected file.
    pub fn load(&self) -> Result<Option<ProviderCatalog>, SettingsError> {
        let path = self.path();
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err(SettingsError::new("unreadable")),
        };
        check_private_file(&path, &metadata)?;
        let length = usize::try_from(metadata.len()).unwrap_or(usize::MAX);
        if length > MAX_SETTINGS_BYTES {
            return Err(SettingsError::new("oversized"));
        }
        let bytes = fs::read(&path).map_err(|_| SettingsError::new("unreadable"))?;
        if bytes.len() > MAX_SETTINGS_BYTES {
            return Err(SettingsError::new("oversized"));
        }
        // Strict deserialization: unknown fields, duplicate keys and secret-like
        // additions are rejected instead of being carried into the runtime.
        let mut catalog: ProviderCatalog =
            serde_json::from_slice(&bytes).map_err(|_| SettingsError::new("invalid"))?;
        catalog.downgrade_loaded_legacy_search_allow();
        Ok(Some(catalog))
    }

    /// Validates, then atomically publishes the catalog as a private file.
    ///
    /// The previous file stays intact until the rename, so a crash or a failed
    /// write can never leave a truncated settings file behind.
    pub fn save(&self, catalog: &ProviderCatalog) -> Result<(), SettingsError> {
        self.save_revision(catalog).map(|_| ())
    }

    /// Save and return the exact revision of the published bytes, so the caller
    /// never has to re-read the file after a successful rename.
    pub fn save_revision(&self, catalog: &ProviderCatalog) -> Result<String, SettingsError> {
        catalog
            .validate()
            .map_err(|_| SettingsError::new("invalid"))?;
        let bytes = persisted_value(catalog)
            .and_then(|value| serde_json::to_vec_pretty(&value))
            .map_err(|_| SettingsError::new("invalid"))?;
        if bytes.len() > MAX_SETTINGS_BYTES {
            return Err(SettingsError::new("oversized"));
        }
        ensure_private_dir(&self.data_dir)?;
        let target = self.path();
        let temporary = self
            .data_dir
            .join(format!("{TEMPORARY_PREFIX}{}", Uuid::new_v4()));
        let result = write_private(&temporary, &bytes)
            .and_then(|()| {
                fs::rename(&temporary, &target).map_err(|_| SettingsError::new("write_failed"))
            })
            .and_then(|()| {
                sync_dir(&self.data_dir).map_err(|_| SettingsError::new("durability_unknown"))
            });
        if result.is_err() {
            let _ = fs::remove_file(&temporary);
        }
        result.map(|()| format!("{:x}", Sha256::digest(&bytes)))
    }

    /// Removes the overlay, restoring the base catalog. Idempotent: a missing
    /// file already means "use the configured catalog".
    pub fn reset(&self) -> Result<(), SettingsError> {
        match fs::remove_file(self.path()) {
            Ok(()) => {
                sync_dir(&self.data_dir).map_err(|_| SettingsError::new("durability_unknown"))
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(_) => Err(SettingsError::new("write_failed")),
        }
    }
}

fn is_managed_key_name(name: &str) -> bool {
    let uuid_name = |name: &str| {
        Uuid::parse_str(name).is_ok_and(|id| id.get_version_num() == 4 && id.to_string() == name)
    };
    if let Some(name) = name.strip_prefix(KEY_TEMPORARY_PREFIX) {
        return uuid_name(name);
    }
    let Some(stem) = name.strip_suffix(".key") else {
        return false;
    };
    let (hash, generation) = stem
        .split_once('.')
        .map_or((stem, None), |(hash, id)| (hash, Some(id)));
    hash.len() == 64
        && hash
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        && generation.is_none_or(uuid_name)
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
        // Explicit mode even if a future umask or platform option could differ.
        file.set_permissions(fs::Permissions::from_mode(0o600))
            .map_err(|_| SettingsError::new("write_failed"))?;
    }
    file.write_all(bytes)
        .map_err(|_| SettingsError::new("write_failed"))?;
    file.sync_all()
        .map_err(|_| SettingsError::new("write_failed"))?;
    Ok(())
}

fn check_private_file(path: &Path, metadata: &fs::Metadata) -> Result<(), SettingsError> {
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
    let _ = path;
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
#[path = "../tests/unit/providers/settings.rs"]
mod tests;
