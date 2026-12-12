//! Provider credential resolution: an environment reference first, then a
//! private key file.
//!
//! Only references live in the catalog. A secret value is read here immediately
//! before a client is built; it is never part of a catalog, cache key, error,
//! log line or persisted settings record. A file credential additionally
//! exposes a cheap identity fingerprint (modification time and length) so a
//! rewritten file rebuilds the cached client on the next resolve while an
//! unchanged file is not reread.

use std::fmt;
use std::fs::{File, Metadata, OpenOptions};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use crate::wire::{NOT_READY, RpcError};

/// A key file is a single small token. Larger files are rejected instead of
/// being loaded; the catalog path bound is separate and checked there.
const MAX_KEY_FILE_BYTES: u64 = 8192;

/// File identity: nanosecond modification time plus length. The content itself
/// never participates in a cache key or in a diagnostic.
#[derive(Clone, Copy)]
pub(crate) struct FileIdentity {
    modified_ns: u128,
    len: u64,
}

impl fmt::Debug for FileIdentity {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("FileIdentity { .. }")
    }
}

impl PartialEq for FileIdentity {
    fn eq(&self, other: &Self) -> bool {
        self.modified_ns == other.modified_ns && self.len == other.len
    }
}

impl Eq for FileIdentity {}

impl PartialOrd for FileIdentity {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for FileIdentity {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        (self.modified_ns, self.len).cmp(&(other.modified_ns, other.len))
    }
}

/// Credential identity participating in the client cache key.
#[derive(Clone)]
pub(crate) enum CredentialFingerprint {
    /// An environment reference. The secret value is deliberately not part of
    /// the identity: a live client keeps the credential it was built with, as
    /// before, while a file reference has its own observable identity.
    Environment,
    /// A file reference with its current identity.
    File(FileIdentity),
}

impl fmt::Debug for CredentialFingerprint {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Environment => formatter.write_str("CredentialFingerprint::Environment"),
            Self::File(_) => formatter.write_str("CredentialFingerprint::File { .. }"),
        }
    }
}

impl PartialEq for CredentialFingerprint {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Environment, Self::Environment) => true,
            (Self::File(left), Self::File(right)) => left == right,
            _ => false,
        }
    }
}

impl Eq for CredentialFingerprint {}

impl PartialOrd for CredentialFingerprint {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for CredentialFingerprint {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        match (self, other) {
            (Self::Environment, Self::Environment) => std::cmp::Ordering::Equal,
            (Self::Environment, Self::File(_)) => std::cmp::Ordering::Less,
            (Self::File(_), Self::Environment) => std::cmp::Ordering::Greater,
            (Self::File(left), Self::File(right)) => left.cmp(right),
        }
    }
}

/// One selected credential source after precedence has been applied. Inspection
/// performs metadata checks only; the secret is materialized on a cache miss.
pub(crate) enum CredentialSource {
    Environment {
        value: String,
    },
    File {
        path: PathBuf,
        identity: FileIdentity,
    },
}

impl fmt::Debug for CredentialSource {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Environment { .. } => formatter.write_str("CredentialSource::Environment { .. }"),
            Self::File { .. } => formatter.write_str("CredentialSource::File { .. }"),
        }
    }
}

impl CredentialSource {
    /// Applies precedence: a configured environment reference wins only when it
    /// currently resolves to a non-blank value; otherwise the configured key
    /// file is inspected.
    pub(crate) fn select(
        api_key_env: &str,
        api_key_file: &str,
        lookup: &(dyn Fn(&str) -> Option<String> + Send + Sync),
    ) -> Result<Self, RpcError> {
        if !api_key_env.is_empty()
            && let Some(value) = lookup(api_key_env)
            && !value.trim().is_empty()
        {
            return Ok(Self::Environment { value });
        }
        if !api_key_file.is_empty() {
            let path = PathBuf::from(api_key_file);
            let identity = inspect(&path)?;
            return Ok(Self::File { path, identity });
        }
        Err(unavailable())
    }

    pub(crate) fn fingerprint(&self) -> CredentialFingerprint {
        match self {
            Self::Environment { .. } => CredentialFingerprint::Environment,
            Self::File { identity, .. } => CredentialFingerprint::File(*identity),
        }
    }

    /// Reads the selected secret. Called only after a cache miss and never from
    /// a validation or description path.
    pub(crate) fn materialize(self) -> Result<Credential, RpcError> {
        match self {
            Self::Environment { value } => Ok(Credential {
                value,
                fingerprint: CredentialFingerprint::Environment,
            }),
            Self::File { path, .. } => read(&path),
        }
    }
}

pub(crate) struct Credential {
    /// Never rendered: no Debug/Display and never serialized.
    pub(crate) value: String,
    pub(crate) fingerprint: CredentialFingerprint,
}

fn unavailable() -> RpcError {
    // Static and intentionally identical for every credential failure: a path,
    // size, permission or encoding detail must never reach an RPC or log.
    RpcError::new(NOT_READY, "provider credential unavailable")
}

fn open_key_file(path: &Path) -> Result<(File, Metadata), RpcError> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // Check the opened inode without following symlinks or blocking on a FIFO.
        options.custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK);
    }
    let file = options.open(path).map_err(|_| unavailable())?;
    let metadata = file.metadata().map_err(|_| unavailable())?;
    if !metadata.is_file() || metadata.file_type().is_symlink() {
        return Err(unavailable());
    }
    if !(1..=MAX_KEY_FILE_BYTES).contains(&metadata.len()) {
        return Err(unavailable());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // Exactly 0600: any group/other access is wider and refused. A
        // hard-linked key is also rejected so its permissions cannot be
        // changed through another directory entry.
        if metadata.mode() & 0o777 != 0o600 || metadata.nlink() != 1 {
            return Err(unavailable());
        }
    }
    Ok((file, metadata))
}

/// Metadata-only availability check shared by the settings projection. The
/// secret file is opened but never read; all size, type, link and permission
/// rules stay identical to materialize.
pub(crate) fn key_file_is_usable(path: &Path) -> bool {
    open_key_file(path).is_ok()
}

fn identity(metadata: &Metadata) -> FileIdentity {
    let modified_ns = metadata
        .modified()
        .ok()
        .and_then(|modified| modified.duration_since(UNIX_EPOCH).ok())
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0);
    FileIdentity {
        modified_ns,
        len: metadata.len(),
    }
}

fn inspect(path: &Path) -> Result<FileIdentity, RpcError> {
    let (_file, metadata) = open_key_file(path)?;
    Ok(identity(&metadata))
}

fn read(path: &Path) -> Result<Credential, RpcError> {
    let (file, metadata) = open_key_file(path)?;
    let fingerprint = CredentialFingerprint::File(identity(&metadata));
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    file.take(MAX_KEY_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| unavailable())?;
    if bytes.len() as u64 > MAX_KEY_FILE_BYTES {
        return Err(unavailable());
    }
    let text = String::from_utf8(bytes).map_err(|_| unavailable())?;
    let value = text.trim();
    // A bearer token never contains whitespace; internal whitespace is refused
    // here so every unusable key file produces the same NOT_READY instead of a
    // later client-construction configuration error.
    if value.is_empty()
        || value.chars().any(char::is_control)
        || value.chars().any(char::is_whitespace)
    {
        return Err(unavailable());
    }
    Ok(Credential {
        value: value.to_owned(),
        fingerprint,
    })
}

#[cfg(test)]
#[path = "../../tests/unit/providers/credentials.rs"]
mod tests;
