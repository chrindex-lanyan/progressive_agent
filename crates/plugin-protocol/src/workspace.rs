#![forbid(unsafe_code)]
//! Workspace backend plugin and remote helper protocol types.
//!
//! Shared between Core (`progressive_agent`), `kind = "workspace"` plugins
//! (`plugins/ssh` -> `pa-workspace-ssh`), and the remote static helper binary
//! (`crates/pa-remote-helper` -> `pa-helper`) so handshake envelopes, state
//! machines, and capability checks cannot drift.

use std::{collections::BTreeMap, fmt};

use serde::{Deserialize, Serialize};

use crate::ProtocolVersion;

mod output;
pub use output::BoundedOutput;
mod suggestions;
pub use suggestions::{SUGGESTION_SCAN_LIMIT, similar_file_names};

pub const WORKSPACE_PROTOCOL_MAJOR: u16 = 1;
pub const WORKSPACE_PROTOCOL_MINOR: u16 = 0;

pub const HELPER_PROTOCOL_MAJOR: u16 = 1;
pub const HELPER_PROTOCOL_MINOR: u16 = 7;

pub const MAX_PROC_BATCH: usize = 16;
pub const DEFAULT_JOB_TIMEOUT_MS: u64 = 30_000;
pub const MAX_JOB_TIMEOUT_MS: u64 = 1_800_000;

pub const VALID_WORKSPACE_CAPABILITIES: &[&str] =
    &["fs", "search", "exec", "job", "sandbox", "shell"];

pub const SUPPORTED_REMOTE_ARCHS: &[&str] = &["x86_64", "aarch64"];

pub const METHOD_HANDSHAKE: &str = "workspace.handshake";
pub const METHOD_CAPABILITIES: &str = "workspace.capabilities";

pub const METHOD_SSH_PROBE: &str = "ssh.probe";
pub const METHOD_SSH_BROWSE: &str = "ssh.browse";
pub const METHOD_SSH_INSTALL_HELPER: &str = "ssh.install_helper";
pub const METHOD_SSH_OPEN: &str = "ssh.open";
pub const METHOD_SSH_CLOSE: &str = "ssh.close";
pub const METHOD_SSH_STATUS: &str = "ssh.status";
pub const METHOD_SSH_BROWSER_BRIDGE: &str = "ssh.browser_bridge";

/// Private Chromium routing snapshot. Only the host supplies these values.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrowserProxy {
    pub server: String,
    pub bypass: String,
    #[serde(default)]
    pub unsupported_schemes: Vec<String>,
}

/// Private handoff between the SSH and browser daemons, never a tool argument
/// or a public RPC result. Each stream starts with the ticket, IP family and
/// big-endian port. A zero reply means the SSH channel is open.
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrowserBridge {
    pub port: u16,
    pub ticket: uuid::Uuid,
}

/// A nonzero status byte ends the handshake without forwarding any HTTP
/// data. Older listeners close the stream instead of returning a reason.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum BrowserBridgeFailure {
    Denied = 1,
    Unreachable = 2,
    Disconnected = 3,
    Unavailable = 4,
}

impl BrowserBridgeFailure {
    pub fn from_status(status: u8) -> Self {
        match status {
            1 => Self::Denied,
            2 => Self::Unreachable,
            3 => Self::Disconnected,
            _ => Self::Unavailable,
        }
    }

    pub fn code(self) -> &'static str {
        match self {
            Self::Denied => "browser_forward_denied",
            Self::Unreachable => "browser_remote_unreachable",
            Self::Disconnected => "browser_ssh_disconnected",
            Self::Unavailable => "browser_forward_unavailable",
        }
    }
}

pub const HELPER_METHOD_HANDSHAKE: &str = "helper.handshake";
pub const HELPER_METHOD_PING: &str = "helper.ping";

pub const METHOD_FS_LIST: &str = "fs.list";
pub const METHOD_FS_STAT: &str = "fs.stat";
pub const METHOD_FS_READ: &str = "fs.read";
pub const METHOD_FS_READ_TEXT: &str = "fs.read_text";
pub const METHOD_FS_INSTRUCTIONS: &str = "fs.instructions";
pub const METHOD_FS_WRITE: &str = "fs.write";
pub const METHOD_FS_MKDIR: &str = "fs.mkdir";
pub const METHOD_FS_REMOVE: &str = "fs.remove";
pub const METHOD_FS_RENAME: &str = "fs.rename";
pub const METHOD_FS_GLOB: &str = "fs.glob";
pub const METHOD_FS_SEARCH: &str = "fs.search";

pub const METHOD_GIT_STATUS: &str = "git.status";
pub const METHOD_GIT_DIFF: &str = "git.diff";
pub const METHOD_GIT_QUERY_DIFF: &str = "git.query_diff";
pub const METHOD_GIT_REVIEW: &str = "git.review";
pub const METHOD_GIT_WRITE: &str = "git.write";

/// The workspace root comes only from the authenticated workspace binding.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GitStatusParams {}

pub fn git_error(reason: &'static str) -> crate::RpcError {
    let code = match reason {
        "git_invalid_group"
        | "git_group_required"
        | "invalid_range"
        | "git_invalid_path"
        | "git_invalid_revision"
        | "git_invalid_message" => -32602,
        "git_file_too_large" => crate::RESPONSE_TOO_LARGE,
        _ => crate::NOT_READY,
    };
    crate::RpcError::new(code, reason).with_data(serde_json::json!({"code": reason}))
}

pub const METHOD_PROC_PREPARE: &str = "proc.prepare";
pub const METHOD_PROC_EXEC: &str = "proc.exec";
pub const METHOD_PROC_CANCEL: &str = "proc.cancel";
pub const METHOD_JOB_START: &str = "job.start";
pub const METHOD_JOB_READ: &str = "job.read";
pub const METHOD_JOB_CANCEL: &str = "job.cancel";

pub const METHOD_SHELL_OPEN: &str = "shell.open";
pub const METHOD_SHELL_INPUT: &str = "shell.input";
pub const METHOD_SHELL_OUTPUT: &str = "shell.output";
pub const METHOD_SHELL_RESIZE: &str = "shell.resize";
pub const METHOD_SHELL_CLOSE: &str = "shell.close";

pub const ACCOUNT_SHELL_BOUNDARY: &str = "account_shell";
pub const ACCOUNT_SHELL_WARNING: &str = "账号权限边界，不是工作区沙箱";

pub const fn protocol_version() -> ProtocolVersion {
    ProtocolVersion {
        major: WORKSPACE_PROTOCOL_MAJOR,
        minor: WORKSPACE_PROTOCOL_MINOR,
    }
}

pub const fn helper_protocol_version() -> ProtocolVersion {
    ProtocolVersion {
        major: HELPER_PROTOCOL_MAJOR,
        minor: HELPER_PROTOCOL_MINOR,
    }
}

pub fn is_valid_capability(cap: &str) -> bool {
    VALID_WORKSPACE_CAPABILITIES.contains(&cap)
}

pub fn normalize_linux_arch(raw: &str) -> Option<&'static str> {
    match raw.trim() {
        "x86_64" | "amd64" => Some("x86_64"),
        "aarch64" | "arm64" => Some("aarch64"),
        _ => None,
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct HandshakeParams {
    pub protocol: ProtocolVersion,
    pub core_version: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct HandshakeResult {
    pub protocol: ProtocolVersion,
    pub backend_id: String,
    pub plugin_version: String,
    pub capabilities: Vec<String>,
}

impl HandshakeResult {
    pub fn is_protocol_compatible(&self) -> bool {
        self.protocol.major == WORKSPACE_PROTOCOL_MAJOR
    }

    pub fn validate(&self, expected_backend_id: &str) -> Result<(), &'static str> {
        if !self.is_protocol_compatible() {
            return Err("unsupported_workspace_protocol");
        }
        if self.backend_id != expected_backend_id {
            return Err("workspace_backend_id_mismatch");
        }
        let version = self.plugin_version.trim();
        if version.is_empty() || version.len() > 64 || version.chars().any(char::is_control) {
            return Err("invalid_plugin_version");
        }
        if self.capabilities.is_empty()
            || !self
                .capabilities
                .iter()
                .all(|cap| is_valid_capability(cap.as_str()))
        {
            return Err("invalid_workspace_capability");
        }
        Ok(())
    }

    pub fn has_capability(&self, name: &str) -> bool {
        self.capabilities.iter().any(|cap| cap == name)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct CapabilitiesResult {
    pub backend_id: String,
    pub capabilities: Vec<String>,
    pub ready: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// Remote workspace connection and helper lifecycle states (Section 5.3 + TOFU).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RemoteWorkspaceState {
    Unconfigured,
    Connecting,
    HostKeyUntrusted,
    HostKeyMismatch,
    AuthFailed,
    UnsupportedTarget,
    HelperInstalling,
    HelperMissing,
    HelperVersionMismatch,
    Ready,
    Disconnected,
    Unavailable,
}

impl RemoteWorkspaceState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Unconfigured => "unconfigured",
            Self::Connecting => "connecting",
            Self::HostKeyUntrusted => "host_key_untrusted",
            Self::HostKeyMismatch => "host_key_mismatch",
            Self::AuthFailed => "auth_failed",
            Self::UnsupportedTarget => "unsupported_target",
            Self::HelperInstalling => "helper_installing",
            Self::HelperMissing => "helper_missing",
            Self::HelperVersionMismatch => "helper_version_mismatch",
            Self::Ready => "ready",
            Self::Disconnected => "disconnected",
            Self::Unavailable => "unavailable",
        }
    }
}

/// Credential reference for SSH authentication.
///
/// Never carries raw private key contents or plaintext passwords over RPC or in
/// persisted workspace metadata; values are read locally from the referenced
/// file or environment variable only when establishing a connection.
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum SshAuthRef {
    KeyFile {
        path: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        passphrase_env: Option<String>,
    },
    PasswordEnv {
        env: String,
    },
}

impl fmt::Debug for SshAuthRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::KeyFile {
                path,
                passphrase_env,
            } => f
                .debug_struct("KeyFile")
                .field("path", path)
                .field("has_passphrase_env", &passphrase_env.is_some())
                .finish(),
            Self::PasswordEnv { env } => f.debug_struct("PasswordEnv").field("env", env).finish(),
        }
    }
}

const fn default_ssh_port() -> u16 {
    22
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SshTarget {
    pub connection_id: String,
    pub host: String,
    #[serde(default = "default_ssh_port")]
    pub port: u16,
    pub username: String,
    pub remote_root: String,
    pub auth: SshAuthRef,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
}

impl SshTarget {
    pub fn validate(&self) -> Result<(), &'static str> {
        let valid_token = |s: &str, max: usize| -> bool {
            !s.is_empty()
                && s.len() <= max
                && !s.chars().any(|c| c.is_control() || c.is_whitespace())
        };
        if !valid_token(&self.connection_id, 128)
            || self.connection_id.contains('/')
            || self.connection_id.contains('\\')
        {
            return Err("invalid_connection_id");
        }
        if !valid_token(&self.host, 255) {
            return Err("invalid_ssh_host");
        }
        if self.port == 0 {
            return Err("invalid_ssh_port");
        }
        if !valid_token(&self.username, 128) {
            return Err("invalid_ssh_username");
        }
        if !self.remote_root.starts_with('/')
            || self.remote_root.len() > 4096
            || self.remote_root.chars().any(char::is_control)
            || self.remote_root.split('/').any(|seg| seg == "..")
        {
            return Err("invalid_remote_root");
        }
        match &self.auth {
            SshAuthRef::KeyFile {
                path,
                passphrase_env,
            } => {
                if path.is_empty() || path.len() > 4096 || path.chars().any(char::is_control) {
                    return Err("invalid_key_path");
                }
                if let Some(env_name) = passphrase_env
                    && !valid_env_name(env_name)
                {
                    return Err("invalid_env_name");
                }
            }
            SshAuthRef::PasswordEnv { env } => {
                if !valid_env_name(env) {
                    return Err("invalid_env_name");
                }
            }
        }
        Ok(())
    }

    pub fn host_key_id(&self) -> String {
        format!("{}:{}", self.host.to_ascii_lowercase(), self.port)
    }
}

fn valid_env_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    (1..=128).contains(&bytes.len())
        && (bytes[0].is_ascii_alphabetic() || bytes[0] == b'_')
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || *b == b'_')
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct HostKeyInfo {
    pub host_id: String,
    pub algorithm: String,
    pub sha256_fingerprint: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_fingerprint: Option<String>,
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SshProbeParams {
    pub target: SshTarget,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trust_host_key_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub helper_binary_path: Option<String>,
    /// Ephemeral secret resolved in Core/Host for PasswordEnv or KeyFile.passphrase_env.
    /// Never persisted and redacted in Debug output.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_secret: Option<String>,
}

impl std::fmt::Debug for SshProbeParams {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SshProbeParams")
            .field("target", &self.target)
            .field("trust_host_key_sha256", &self.trust_host_key_sha256)
            .field("helper_binary_path", &self.helper_binary_path)
            .field(
                "auth_secret",
                &self.auth_secret.as_ref().map(|_| "<redacted>"),
            )
            .finish()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SshProbeResult {
    pub state: RemoteWorkspaceState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub os: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub canonical_root: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_home: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_helper_version: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub installed_helper_versions: Vec<String>,
    #[serde(default)]
    pub install_confirmation_required: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_key: Option<HostKeyInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SshBrowseParams {
    pub target: SshTarget,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub directory: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trust_host_key_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_secret: Option<String>,
}

impl std::fmt::Debug for SshBrowseParams {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SshBrowseParams")
            .field("target", &self.target)
            .field("directory", &self.directory)
            .field("trust_host_key_sha256", &self.trust_host_key_sha256)
            .field(
                "auth_secret",
                &self.auth_secret.as_ref().map(|_| "<redacted>"),
            )
            .finish()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SshBrowseEntry {
    pub name: String,
    pub path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SshBrowseResult {
    pub current: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub home: Option<String>,
    #[serde(default)]
    pub directories: Vec<SshBrowseEntry>,
    #[serde(default)]
    pub truncated: bool,
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SshInstallHelperParams {
    pub target: SshTarget,
    pub confirm_install: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trust_host_key_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub helper_binary_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_secret: Option<String>,
}

impl std::fmt::Debug for SshInstallHelperParams {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SshInstallHelperParams")
            .field("target", &self.target)
            .field("confirm_install", &self.confirm_install)
            .field("trust_host_key_sha256", &self.trust_host_key_sha256)
            .field("helper_binary_path", &self.helper_binary_path)
            .field(
                "auth_secret",
                &self.auth_secret.as_ref().map(|_| "<redacted>"),
            )
            .finish()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SshInstallHelperResult {
    pub state: RemoteWorkspaceState,
    pub helper_version: String,
    pub arch: String,
    pub remote_path: String,
    pub sha256: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub preserved_previous_versions: Vec<String>,
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SshOpenParams {
    pub target: SshTarget,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trust_host_key_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub helper_binary_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_secret: Option<String>,
}

impl std::fmt::Debug for SshOpenParams {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SshOpenParams")
            .field("target", &self.target)
            .field("trust_host_key_sha256", &self.trust_host_key_sha256)
            .field("helper_binary_path", &self.helper_binary_path)
            .field(
                "auth_secret",
                &self.auth_secret.as_ref().map(|_| "<redacted>"),
            )
            .finish()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SshOpenResult {
    pub state: RemoteWorkspaceState,
    pub connection_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub canonical_root: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub helper_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub os: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arch: Option<String>,
    #[serde(default)]
    pub bwrap_available: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub capabilities: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_key: Option<HostKeyInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SshCloseParams {
    pub connection_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_root: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SshCloseResult {
    pub closed: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SshStatusParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connection_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ActiveRemoteSession {
    pub connection_id: String,
    pub remote_root: String,
    pub canonical_root: String,
    pub state: RemoteWorkspaceState,
    pub helper_version: String,
    pub os: String,
    pub arch: String,
    pub bwrap_available: bool,
    pub capabilities: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SshStatusResult {
    pub sessions: Vec<ActiveRemoteSession>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct HelperHandshakeParams {
    pub protocol: ProtocolVersion,
    pub expected_version: String,
    pub workspace_root: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct HelperHandshakeResult {
    pub protocol: ProtocolVersion,
    pub helper_version: String,
    pub os: String,
    pub arch: String,
    pub canonical_root: String,
    pub bwrap_available: bool,
    pub capabilities: Vec<String>,
}

impl HelperHandshakeResult {
    pub fn validate(&self, expected_version: &str) -> Result<(), &'static str> {
        if self.protocol.major != HELPER_PROTOCOL_MAJOR {
            return Err("unsupported_helper_protocol");
        }
        // Same-version development helpers must also support the current wire format.
        if self.helper_version != expected_version || self.protocol.minor < HELPER_PROTOCOL_MINOR {
            return Err("helper_version_mismatch");
        }
        if self.os != "linux" || normalize_linux_arch(&self.arch).is_none() {
            return Err("unsupported_target");
        }
        if !self.canonical_root.starts_with('/') {
            return Err("invalid_remote_root");
        }
        if self.capabilities.is_empty()
            || !self
                .capabilities
                .iter()
                .all(|cap| is_valid_capability(cap.as_str()))
        {
            return Err("invalid_helper_capability");
        }
        // ADR-094 hard gate: without bwrap, exec/job/sandbox must never be advertised.
        if !self.bwrap_available
            && self
                .capabilities
                .iter()
                .any(|c| matches!(c.as_str(), "exec" | "job" | "sandbox"))
        {
            return Err("bwrap_hard_gate_violated");
        }
        Ok(())
    }
}

/// Side-effect classification for remote workspace RPC results and transport errors.
///
/// Mutating calls interrupted by disconnect, helper crash, or timeout MUST report
/// `Unknown` and MUST NEVER be auto-replayed.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RemoteEffect {
    None,
    Applied,
    Unknown,
}

impl RemoteEffect {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Applied => "applied",
            Self::Unknown => "unknown",
        }
    }
}

/// Workspace-scoped routing envelope sent from Core to a `kind = "workspace"` plugin
/// for session-bound helper RPCs (`fs.*`, `proc.*`, `job.*`, `shell.*`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceCallEnvelope<T> {
    pub connection_id: String,
    pub remote_root: String,
    pub params: T,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct FsListParams {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub offset: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct FsEntry {
    pub name: String,
    pub path: String,
    pub kind: String,
    pub bytes: u64,
    pub symlink: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct FsListResult {
    pub path: String,
    pub entries: Vec<FsEntry>,
    pub offset: usize,
    pub next_offset: usize,
    pub truncated: bool,
    pub total_seen: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct FsStatParams {
    pub path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct FsStatResult {
    pub path: String,
    pub exists: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(default)]
    pub bytes: u64,
    #[serde(default)]
    pub symlink: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mtime_unix_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
}

pub const MAX_TEXT_FILE_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_TEXT_SLICE_BYTES: usize = 128 * 1024;
pub const MAX_EDIT_FILE_BYTES: usize = 512 * 1024;

/// Load the workspace AGENTS.md chain in one request. User rules stay on the host.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FsInstructionsParams {
    pub scope_dirs: Vec<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FsInstructionsResult {
    /// Resolved workspace directories used to build the instruction snapshot.
    pub scope_dirs: Vec<String>,
    /// Workspace-relative paths and UTF-8 text, ordered from root to leaf.
    pub files: Vec<(String, String)>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FsTextParams {
    pub path: String,
    pub selection: FsTextSelection,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum FsTextSelection {
    Metadata,
    Bytes { offset: usize, limit: usize },
    Lines { start: usize, end: usize },
    Edit,
}

/// A line request can select more than one page. Only local file tools retain
/// the whole selection as an artifact. SSH sends the visible prefix alone.
pub struct TextLinePage<'a> {
    pub lines: usize,
    pub offset: usize,
    pub selected: &'a str,
    pub visible: &'a str,
    /// Last complete line. With no complete lines, this is `start - 1`.
    pub end_line: usize,
}

/// Keep complete lines together unless even the first one exceeds the budget.
pub fn text_line_page(
    text: &str,
    start: usize,
    end: usize,
    limit: usize,
) -> Option<TextLinePage<'_>> {
    if start == 0 || end < start {
        return None;
    }
    let mut lines = 0;
    let mut offset = 0;
    let mut selected_len = 0;
    let mut visible_len = 0;
    let mut end_line = start - 1;
    for line in text.split_inclusive('\n') {
        lines += 1;
        if lines < start {
            offset += line.len();
        } else if lines <= end {
            selected_len += line.len();
            if selected_len <= limit {
                visible_len = selected_len;
                end_line = lines;
            }
        }
    }
    if start > lines && !(lines == 0 && start == 1) {
        return None;
    }
    let selected = &text[offset..offset + selected_len];
    if visible_len == 0 {
        visible_len = selected.floor_char_boundary(limit);
    }
    Some(TextLinePage {
        lines,
        offset,
        selected,
        visible: &selected[..visible_len],
        end_line,
    })
}

/// The digest and the selected bytes always describe the same buffer.
/// Line numbers are 1-based inclusive, byte offsets are half-open.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FsTextResult {
    pub bytes: usize,
    pub lines: usize,
    pub sha256: String,
    pub slice: FsTextSlice,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum FsTextSlice {
    Metadata,
    Bytes {
        offset: usize,
        /// Exclusive byte end of the selection, rounded to a UTF-8 boundary.
        end: usize,
        next_offset: usize,
        truncated: bool,
        content: String,
    },
    Lines {
        start_line: usize,
        end_line: usize,
        /// Exclusive byte end of the requested lines, even on a partial page.
        end: usize,
        truncated: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        next_offset: Option<usize>,
        content: String,
    },
    // Base64 keeps even a 512 KiB file of control characters within a 1 MiB frame.
    Edit {
        base64: String,
    },
}

#[derive(Debug, Default, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum FsReadEncoding {
    #[default]
    Auto,
    Utf8,
    Base64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct FsReadParams {
    pub path: String,
    #[serde(default)]
    pub offset: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_bytes: Option<usize>,
    #[serde(default)]
    pub encoding: FsReadEncoding,
    /// Read-only consumers can avoid hashing the entire file for each chunk.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub omit_sha256: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct FsReadResult {
    pub path: String,
    pub bytes: u64,
    pub offset: u64,
    pub chunk_bytes: usize,
    pub next_offset: u64,
    pub has_more: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    pub encoding: String,
    #[serde(default)]
    pub content: Option<String>,
    pub binary: bool,
    pub truncated: bool,
    #[serde(default)]
    pub symlink: bool,
    #[serde(default)]
    pub in_git: bool,
}

#[derive(Debug, Default, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum FsWriteEncoding {
    #[default]
    Utf8,
    Base64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct FsWriteParams {
    pub path: String,
    pub content: String,
    #[serde(default)]
    pub encoding: FsWriteEncoding,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_sha256: Option<String>,
    #[serde(default)]
    pub create: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct FsWriteResult {
    pub path: String,
    pub bytes: u64,
    pub sha256: String,
    pub created: bool,
    pub effect: RemoteEffect,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct FsMkdirParams {
    pub path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct FsMkdirResult {
    pub path: String,
    pub created: bool,
    pub effect: RemoteEffect,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct FsRemoveParams {
    pub path: String,
    #[serde(default)]
    pub recursive: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct FsRemoveResult {
    pub path: String,
    pub removed: bool,
    pub effect: RemoteEffect,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct FsRenameParams {
    pub from: String,
    pub to: String,
    #[serde(default)]
    pub overwrite: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct FsRenameResult {
    pub from: String,
    pub to: String,
    pub effect: RemoteEffect,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum FsGlobKind {
    File,
    Directory,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct FsGlobPage {
    pub kind: FsGlobKind,
    pub offset: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct FsGlobParams {
    pub pattern: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page: Option<FsGlobPage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,
    #[serde(default)]
    pub include_hidden: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct FsGlobEntry {
    pub path: String,
    pub kind: String,
    pub bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct FsGlobResult {
    pub path: String,
    pub pattern: String,
    pub matches: Vec<FsGlobEntry>,
    pub truncated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub has_more: Option<bool>,
}

// The local backends and helper apply these limits before paginating.
pub const MAX_GLOB_MATCHES: usize = 10_000;
pub const MAX_SEARCH_MATCHES: usize = 10_000;
pub const MAX_SEARCH_FILES: usize = 2_000;
pub const MAX_SEARCH_BYTES: usize = 64 * 1024 * 1024;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum FsSearchOutput {
    Matches,
    Files,
    Count,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct FsSearchPage {
    pub output: FsSearchOutput,
    pub offset: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct FsSearchParams {
    pub query: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default)]
    pub regex: bool,
    #[serde(default)]
    pub case_sensitive: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub glob: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exclude_globs: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_lines: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,
    /// Omitted by v1.0 callers, who expect a bounded prefix of matching lines.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page: Option<FsSearchPage>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct FsSearchMatch {
    pub path: String,
    pub line: u64,
    pub column: u64,
    pub text: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub context_before: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub context_after: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct FsSearchFile {
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub count: Option<usize>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct FsSearchPageResult {
    pub has_more: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<FsSearchFile>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_matches: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct FsSearchResult {
    pub path: String,
    pub query: String,
    pub engine: String,
    pub matches: Vec<FsSearchMatch>,
    pub truncated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page: Option<FsSearchPageResult>,
}

/// Inspect the complete batch before Core displays any approval. No scripts run.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ProcPrepareParams {
    pub cwds: Vec<String>,
    pub read_only: bool,
    pub allow_network: bool,
    /// Explicit request for a one-time host command. Ordinary mounts stay sandboxed.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub host_once: bool,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ProcScope {
    ReadOnlyView,
    Workspace,
    WorkingDirectory,
    NestedGit,
    ProjectFiles,
    ProjectFilesAndGit,
    HostOnce,
}

/// Device/inode pairs bind the inspected root and working directory. The helper
/// verifies both again before launch. These fields are never model arguments.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ProcMount {
    pub scope: ProcScope,
    pub root: [u64; 2],
    pub cwd: [u64; 2],
    /// Effective account for a one-time host launch. Included in Core's approval digest.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_uid: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ProcExecParams {
    /// Core-owned session or member identity, never a path on the SSH host.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scratch_id: Option<uuid::Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mount: Option<ProcMount>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exec_id: Option<String>,
    pub program: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_bytes: Option<usize>,
    #[serde(default)]
    pub read_only: bool,
    #[serde(default)]
    pub allow_network: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ProcExecResult {
    pub exec_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signal: Option<i32>,
    pub timed_out: bool,
    pub cancelled: bool,
    pub stdout: String,
    pub stderr: String,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
    pub duration_ms: u64,
    pub sandbox: String,
    pub effect: RemoteEffect,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ProcCancelParams {
    pub exec_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ProcCancelResult {
    pub exec_id: String,
    pub cancelled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct JobStartParams {
    /// Shares the issuing session's scratch directory with foreground commands.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scratch_id: Option<uuid::Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mount: Option<ProcMount>,
    pub program: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Execution budget in the helper, independent of the start RPC and read waits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    #[serde(default)]
    pub read_only: bool,
    #[serde(default)]
    pub allow_network: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct JobStartResult {
    pub job_id: String,
    pub state: String,
    pub sandbox: String,
    pub effect: RemoteEffect,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct JobReadParams {
    pub job_id: String,
    #[serde(default)]
    pub offset: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_bytes: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct JobReadResult {
    pub job_id: String,
    pub state: String,
    /// A job that exceeded its execution budget reports failed with reason timeout.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signal: Option<i32>,
    pub offset: u64,
    pub next_offset: u64,
    pub lossy: bool,
    pub output: String,
    pub has_more: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct JobCancelParams {
    pub job_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct JobCancelResult {
    pub job_id: String,
    pub cancelled: bool,
    pub state: String,
}

const fn default_shell_cols() -> u16 {
    80
}

const fn default_shell_rows() -> u16 {
    24
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ShellOpenParams {
    #[serde(default = "default_shell_cols")]
    pub cols: u16,
    #[serde(default = "default_shell_rows")]
    pub rows: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// Must be explicitly `true` to acknowledge account-level shell permissions
    /// (ADR-094 #5: account permission boundary, not a workspace sandbox).
    #[serde(default)]
    pub confirm_account_shell: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ShellOpenResult {
    pub shell_id: String,
    pub cols: u16,
    pub rows: u16,
    pub boundary: String,
    pub warning: String,
    pub effect: RemoteEffect,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ShellInputParams {
    pub shell_id: String,
    pub data: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ShellInputResult {
    pub shell_id: String,
    pub bytes_written: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ShellOutputParams {
    pub shell_id: String,
    #[serde(default)]
    pub offset: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_bytes: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ShellOutputResult {
    pub shell_id: String,
    pub offset: u64,
    pub next_offset: u64,
    pub lossy: bool,
    pub output: String,
    pub has_more: bool,
    pub closed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signal: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ShellResizeParams {
    pub shell_id: String,
    pub cols: u16,
    pub rows: u16,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ShellResizeResult {
    pub shell_id: String,
    pub cols: u16,
    pub rows: u16,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ShellCloseParams {
    pub shell_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ShellCloseResult {
    pub shell_id: String,
    pub closed: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_pages_stop_at_whole_lines_or_a_utf8_boundary() {
        let text = "ab\r\nxx界\n末";
        let first = text_line_page(text, 1, 3, 6).unwrap();
        assert_eq!(first.visible, "ab\r\n");
        assert_eq!(first.selected, text);
        assert_eq!(first.end_line, 1);
        let long = text_line_page(text, 2, 2, 4).unwrap();
        assert_eq!(long.visible, "xx");
        assert_eq!(long.selected, "xx界\n");
        assert_eq!(&text[long.offset + long.visible.len()..], "界\n末");
        assert_eq!(long.end_line, 1);
        assert_eq!(long.lines, 3);
        assert_eq!(text_line_page(text, 3, 5, 3).unwrap().end_line, 3);
        assert!(text_line_page(text, 4, 5, 3).is_none());
        assert_eq!(text_line_page("", 1, 1, 3).unwrap().end_line, 0);
    }

    #[test]
    fn handshake_validation_checks_protocol_backend_and_capabilities() {
        let valid = HandshakeResult {
            protocol: protocol_version(),
            backend_id: "ssh".into(),
            plugin_version: "0.1.0".into(),
            capabilities: vec!["fs".into(), "exec".into(), "sandbox".into()],
        };
        assert!(valid.validate("ssh").is_ok());
        assert!(valid.has_capability("fs"));
        assert!(!valid.has_capability("shell"));

        let mut bad_major = valid.clone();
        bad_major.protocol.major = WORKSPACE_PROTOCOL_MAJOR + 1;
        assert_eq!(
            bad_major.validate("ssh"),
            Err("unsupported_workspace_protocol")
        );

        assert_eq!(
            valid.validate("other"),
            Err("workspace_backend_id_mismatch")
        );

        let mut bad_cap = valid.clone();
        bad_cap.capabilities.push("bogus".into());
        assert_eq!(bad_cap.validate("ssh"), Err("invalid_workspace_capability"));

        let mut empty_caps = valid.clone();
        empty_caps.capabilities.clear();
        assert_eq!(
            empty_caps.validate("ssh"),
            Err("invalid_workspace_capability")
        );
    }

    #[test]
    fn handshake_types_reject_unknown_fields() {
        let raw = r#"{"protocol":{"major":1,"minor":0},"core_version":"0.1.0","extra":1}"#;
        assert!(serde_json::from_str::<HandshakeParams>(raw).is_err());

        let raw_cap =
            r#"{"backend_id":"ssh","capabilities":["fs"],"ready":false,"unknown_field":true}"#;
        assert!(serde_json::from_str::<CapabilitiesResult>(raw_cap).is_err());
    }

    #[test]
    fn helper_handshake_enforces_version_target_and_bwrap_hard_gate() {
        let ok_bwrap = HelperHandshakeResult {
            protocol: helper_protocol_version(),
            helper_version: "0.1.0".into(),
            os: "linux".into(),
            arch: "x86_64".into(),
            canonical_root: "/srv/app".into(),
            bwrap_available: true,
            capabilities: vec![
                "fs".into(),
                "search".into(),
                "exec".into(),
                "job".into(),
                "sandbox".into(),
            ],
        };
        assert!(ok_bwrap.validate("0.1.0").is_ok());
        assert_eq!(ok_bwrap.validate("0.2.0"), Err("helper_version_mismatch"));
        let mut old_helper = ok_bwrap.clone();
        for minor in 0..HELPER_PROTOCOL_MINOR {
            old_helper.protocol.minor = minor;
            assert_eq!(old_helper.validate("0.1.0"), Err("helper_version_mismatch"));
        }
        old_helper.protocol.minor = HELPER_PROTOCOL_MINOR + 1;
        assert!(old_helper.validate("0.1.0").is_ok());

        let ok_no_bwrap = HelperHandshakeResult {
            bwrap_available: false,
            capabilities: vec!["fs".into(), "search".into()],
            ..ok_bwrap.clone()
        };
        assert!(ok_no_bwrap.validate("0.1.0").is_ok());

        let illegal_exec_no_bwrap = HelperHandshakeResult {
            bwrap_available: false,
            capabilities: vec!["fs".into(), "exec".into()],
            ..ok_bwrap
        };
        assert_eq!(
            illegal_exec_no_bwrap.validate("0.1.0"),
            Err("bwrap_hard_gate_violated")
        );
    }

    #[test]
    fn ssh_target_validation_rejects_traversal_and_invalid_env_names() {
        let target = SshTarget {
            connection_id: "dev-1".into(),
            host: "10.0.0.5".into(),
            port: 2222,
            username: "lanyan".into(),
            remote_root: "/srv/repo".into(),
            auth: SshAuthRef::PasswordEnv {
                env: "PA_TEST_SSH_PASS".into(),
            },
            timeout_ms: Some(10_000),
        };
        assert!(target.validate().is_ok());
        assert_eq!(target.host_key_id(), "10.0.0.5:2222");

        let mut bad_root = target.clone();
        bad_root.remote_root = "/srv/../etc".into();
        assert_eq!(bad_root.validate(), Err("invalid_remote_root"));

        let mut bad_env = target.clone();
        bad_env.auth = SshAuthRef::PasswordEnv {
            env: "BAD-ENV".into(),
        };
        assert_eq!(bad_env.validate(), Err("invalid_env_name"));
    }

    #[test]
    fn workspace_call_envelope_and_fs_types_roundtrip_and_deny_unknown() {
        let env = WorkspaceCallEnvelope {
            connection_id: "dev-1".into(),
            remote_root: "/srv/app".into(),
            params: FsWriteParams {
                path: "src/main.rs".into(),
                content: "fn main() {}\n".into(),
                encoding: FsWriteEncoding::Utf8,
                expected_sha256: None,
                create: true,
            },
        };
        let encoded = serde_json::to_string(&env).unwrap();
        let decoded: WorkspaceCallEnvelope<FsWriteParams> = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, env);
        assert_eq!(RemoteEffect::Unknown.as_str(), "unknown");

        let bad = r#"{"connection_id":"a","remote_root":"/x","params":{"path":"a"},"extra":1}"#;
        assert!(serde_json::from_str::<WorkspaceCallEnvelope<FsStatParams>>(bad).is_err());
    }

    #[test]
    fn proc_and_job_types_roundtrip_and_deny_unknown() {
        let p = ProcExecParams {
            scratch_id: Some(uuid::Uuid::from_u128(1)),
            mount: None,
            exec_id: Some("e1".into()),
            program: "/bin/sh".into(),
            args: vec!["-c".into(), "echo hi".into()],
            cwd: Some("src".into()),
            env: BTreeMap::from([("FOO".into(), "bar".into())]),
            timeout_ms: Some(5_000),
            max_output_bytes: Some(8192),
            read_only: true,
            allow_network: false,
        };
        let encoded = serde_json::to_string(&p).unwrap();
        let decoded: ProcExecParams = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, p);

        let bad = r#"{"job_id":"j1","extra":true}"#;
        assert!(serde_json::from_str::<JobCancelParams>(bad).is_err());
    }

    #[test]
    fn job_timeout_fields_are_optional_on_legacy_messages() {
        let mut start: JobStartParams = serde_json::from_str(r#"{"program":"sh"}"#).unwrap();
        assert!(start.timeout_ms.is_none());
        assert!(
            serde_json::to_value(&start)
                .unwrap()
                .get("timeout_ms")
                .is_none()
        );
        start.timeout_ms = Some(400);
        assert_eq!(serde_json::to_value(&start).unwrap()["timeout_ms"], 400);

        let mut read: JobReadResult = serde_json::from_str(
            r#"{"job_id":"j","state":"running","offset":0,"next_offset":0,"lossy":false,"output":"","has_more":false}"#,
        )
        .unwrap();
        assert!(read.reason.is_none());
        assert!(serde_json::to_value(&read).unwrap().get("reason").is_none());
        read.state = "failed".into();
        read.reason = Some("timeout".into());
        let wire = serde_json::to_value(&read).unwrap();
        assert_eq!(wire["reason"], "timeout");
        assert_eq!(serde_json::from_value::<JobReadResult>(wire).unwrap(), read);
    }

    #[test]
    fn shell_types_roundtrip_and_require_known_fields() {
        let open = ShellOpenParams {
            cols: 120,
            rows: 40,
            cwd: Some("src".into()),
            confirm_account_shell: true,
        };
        let encoded = serde_json::to_string(&open).unwrap();
        assert_eq!(
            serde_json::from_str::<ShellOpenParams>(&encoded).unwrap(),
            open
        );
        let bad = r#"{"shell_id":"s1","extra":1}"#;
        assert!(serde_json::from_str::<ShellCloseParams>(bad).is_err());
    }
}
