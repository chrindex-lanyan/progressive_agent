#![forbid(unsafe_code)]
//! Workspace location model and backend abstraction.
//!
//! Phase 1 establishes the `WorkspaceLocation`, `WorkspaceBackend`,
//! `LocalBackend`, and `BackendResolver` seam without introducing remote
//! workspace product capabilities. Local workspaces wrap `ToolHost` with zero
//! regression while remote locations fail closed until the workspace plugin
//! phases land.

use std::{
    fmt,
    path::{Component, Path, PathBuf},
    sync::{
        Arc, RwLock,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

mod remote_tools;

pub use remote_tools::RemoteToolPlan;
#[cfg(all(test, unix))]
pub(crate) use remote_tools::tests::mock_remote_backend;

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use futures_util::future::BoxFuture;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use pa_plugin_protocol::workspace::{
    BrowserBridge, FsInstructionsParams, FsInstructionsResult, FsListResult, FsMkdirResult,
    FsReadEncoding, FsReadParams, FsReadResult, FsWriteResult, HandshakeResult,
    METHOD_FS_INSTRUCTIONS, METHOD_FS_LIST, METHOD_FS_MKDIR, METHOD_FS_READ, METHOD_FS_WRITE,
    METHOD_GIT_DIFF, METHOD_GIT_REVIEW, METHOD_GIT_STATUS, METHOD_GIT_WRITE, METHOD_SHELL_CLOSE,
    METHOD_SHELL_INPUT, METHOD_SHELL_OPEN, METHOD_SHELL_OUTPUT, METHOD_SHELL_RESIZE,
    METHOD_SSH_BROWSER_BRIDGE, METHOD_SSH_CLOSE, METHOD_SSH_OPEN, METHOD_SSH_STATUS,
    RemoteWorkspaceState, SshAuthRef, SshOpenParams, SshOpenResult, SshTarget,
    WorkspaceCallEnvelope,
};

use crate::{
    images::{ImageSource, MAX_IMAGE_BYTES},
    plugin_registry::classify_media_by_extension,
    plugin_supervisor::PluginSupervisor,
    tools::{ToolError, ToolHost, ToolSettings},
    wire::RpcError,
};

const REMOTE_FS_RPC_TIMEOUT: Duration = Duration::from_secs(30);
const REMOTE_SSH_OPEN_TIMEOUT: Duration = Duration::from_secs(20);
const REMOTE_STATUS_PROBE_TIMEOUT: Duration = Duration::from_millis(500);
const REMOTE_STATUS_PROBE_INTERVAL: Duration = Duration::from_secs(2);
pub(crate) const MAX_REMOTE_EDIT_BYTES: u64 =
    pa_plugin_protocol::workspace::MAX_EDIT_FILE_BYTES as u64;
const REMOTE_IMAGE_CHUNK_BYTES: usize = 384 * 1024;

/// Live connection state of a workspace backend exposed to the workbench UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoteConnectionState {
    Connecting,
    Connected,
    Disconnected,
}

impl RemoteConnectionState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Connecting => "connecting",
            Self::Connected => "connected",
            Self::Disconnected => "disconnected",
        }
    }
}

fn normalize_remote_root_key(root: &str) -> &str {
    let trimmed = root.trim_end_matches('/');
    if trimmed.is_empty() { "/" } else { trimmed }
}

pub(crate) fn remote_recovery_hint(code: &str) -> Option<&'static str> {
    match code {
        "remote_connecting" => {
            Some("SSH is connecting. Wait for the workspace to be ready before retrying.")
        }
        "remote_helper_missing" | "remote_helper_version_mismatch" => Some(
            "Ask the user to install or update pa-helper from the workspace list, then reconnect. Do not retry until it is ready.",
        ),
        "remote_disconnected" | "remote_session_not_open" | "browser_ssh_disconnected" => Some(
            "Ask the user to reconnect SSH from the workspace list before retrying. Check whether previously started services are still running.",
        ),
        _ => None,
    }
}

fn is_remote_disconnect_error(err: &RpcError) -> bool {
    if err.code != crate::wire::NOT_READY {
        return false;
    }
    let Some(data) = err.data.as_ref() else {
        return false;
    };
    if data.get("state").and_then(Value::as_str) == Some("disconnected") {
        return true;
    }
    matches!(
        data.get("code").and_then(Value::as_str),
        Some(
            "remote_disconnected"
                | "remote_session_not_open"
                | "remote_effect_unknown"
                | "plugin_not_running"
                | "plugin_disconnected"
        )
    )
}

const MAX_PATH_BYTES: usize = 4096;
const MAX_CONNECTION_ID_BYTES: usize = 128;

/// Resolves ephemeral SSH password or key passphrase from the Core/Host
/// environment so sandboxed workspace plugins (whose child env is scrubbed to
/// `env_allowlist`) still authenticate with `PasswordEnv` and
/// `KeyFile.passphrase_env`.
pub fn resolve_ssh_auth_secret(target: &SshTarget) -> Option<String> {
    match &target.auth {
        SshAuthRef::PasswordEnv { env } => std::env::var(env).ok(),
        SshAuthRef::KeyFile {
            passphrase_env: Some(env),
            ..
        } => std::env::var(env).ok(),
        SshAuthRef::KeyFile {
            passphrase_env: None,
            ..
        } => None,
    }
}

/// Location descriptor for a workspace.
///
/// The public wire contract (`workspace.get`, `workbench.list`, `context_info`)
/// uses [`Self::wire_location`] (`"local"` or `"remote"`), while backend
/// resolution routes by [`Self::backend_kind`] (`"local"` or `"ssh"`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum WorkspaceLocation {
    Local {
        root: PathBuf,
    },
    Ssh {
        connection_id: String,
        remote_root: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkspaceLocationError {
    EmptyLocalRoot,
    RelativeLocalRoot,
    ParentTraversal,
    InvalidControlCharacter,
    PathTooLong,
    InvalidConnectionId,
    RelativeRemoteRoot,
}

impl WorkspaceLocationError {
    pub fn code(self) -> &'static str {
        match self {
            Self::EmptyLocalRoot => "empty_local_root",
            Self::RelativeLocalRoot => "relative_local_root",
            Self::ParentTraversal => "parent_traversal",
            Self::InvalidControlCharacter => "invalid_control_character",
            Self::PathTooLong => "path_too_long",
            Self::InvalidConnectionId => "invalid_connection_id",
            Self::RelativeRemoteRoot => "relative_remote_root",
        }
    }
}

impl fmt::Display for WorkspaceLocationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.code())
    }
}

impl std::error::Error for WorkspaceLocationError {}

impl WorkspaceLocation {
    pub const LOCAL_WIRE: &'static str = "local";
    pub const REMOTE_WIRE: &'static str = "remote";

    pub fn local(root: impl Into<PathBuf>) -> Self {
        Self::Local { root: root.into() }
    }

    pub fn ssh(
        connection_id: impl Into<String>,
        remote_root: impl Into<String>,
    ) -> Result<Self, WorkspaceLocationError> {
        let location = Self::Ssh {
            connection_id: connection_id.into(),
            remote_root: remote_root.into(),
        };
        location.validate()?;
        Ok(location)
    }

    pub fn validate(&self) -> Result<(), WorkspaceLocationError> {
        match self {
            Self::Local { root } => validate_local_root(root),
            Self::Ssh {
                connection_id,
                remote_root,
            } => {
                validate_connection_id(connection_id)?;
                validate_remote_root(remote_root)
            }
        }
    }

    /// Coarse location value exposed on Core/WebUI wire payloads.
    pub fn wire_location(&self) -> &'static str {
        match self {
            Self::Local { .. } => Self::LOCAL_WIRE,
            Self::Ssh { .. } => Self::REMOTE_WIRE,
        }
    }

    /// Backend identifier used by [`BackendResolver`].
    pub fn backend_kind(&self) -> &'static str {
        match self {
            Self::Local { .. } => "local",
            Self::Ssh { .. } => "ssh",
        }
    }

    pub fn is_local(&self) -> bool {
        matches!(self, Self::Local { .. })
    }

    pub fn is_remote(&self) -> bool {
        !self.is_local()
    }

    pub fn local_root(&self) -> Option<&Path> {
        match self {
            Self::Local { root } => Some(root.as_path()),
            Self::Ssh { .. } => None,
        }
    }

    pub fn display_path(&self) -> String {
        match self {
            Self::Local { root } => root.to_string_lossy().into_owned(),
            Self::Ssh { remote_root, .. } => remote_root.clone(),
        }
    }

    pub fn display_name(&self) -> &str {
        match self {
            Self::Local { root } => root
                .file_name()
                .and_then(|s| s.to_str())
                .or_else(|| root.to_str().filter(|s| !s.is_empty()))
                .unwrap_or("/"),
            Self::Ssh { remote_root, .. } => remote_root
                .trim_end_matches('/')
                .rsplit('/')
                .next()
                .filter(|seg| !seg.is_empty())
                .unwrap_or("/"),
        }
    }
}

fn validate_local_root(root: &Path) -> Result<(), WorkspaceLocationError> {
    if root.as_os_str().is_empty() {
        return Err(WorkspaceLocationError::EmptyLocalRoot);
    }
    if root.as_os_str().len() > MAX_PATH_BYTES {
        return Err(WorkspaceLocationError::PathTooLong);
    }
    if !root.is_absolute() {
        return Err(WorkspaceLocationError::RelativeLocalRoot);
    }
    if root
        .to_str()
        .is_some_and(|text| text.chars().any(char::is_control))
    {
        return Err(WorkspaceLocationError::InvalidControlCharacter);
    }
    if root
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        return Err(WorkspaceLocationError::ParentTraversal);
    }
    Ok(())
}

fn validate_connection_id(id: &str) -> Result<(), WorkspaceLocationError> {
    if id.is_empty() || id.len() > MAX_CONNECTION_ID_BYTES {
        return Err(WorkspaceLocationError::InvalidConnectionId);
    }
    if id
        .chars()
        .any(|ch| ch.is_control() || ch.is_whitespace() || ch == '/' || ch == '\\')
    {
        return Err(WorkspaceLocationError::InvalidConnectionId);
    }
    Ok(())
}

fn validate_remote_root(path: &str) -> Result<(), WorkspaceLocationError> {
    if !path.starts_with('/') {
        return Err(WorkspaceLocationError::RelativeRemoteRoot);
    }
    if path.len() > MAX_PATH_BYTES {
        return Err(WorkspaceLocationError::PathTooLong);
    }
    if path.chars().any(char::is_control) {
        return Err(WorkspaceLocationError::InvalidControlCharacter);
    }
    if path.split('/').any(|seg| seg == "..") {
        return Err(WorkspaceLocationError::ParentTraversal);
    }
    Ok(())
}

/// Capabilities supported by a resolved [`WorkspaceBackend`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceCapabilities {
    pub fs: bool,
    pub search: bool,
    pub exec: bool,
    pub job: bool,
    pub sandbox: bool,
    pub shell: bool,
}

impl WorkspaceCapabilities {
    pub fn local(os_sandbox_available: bool) -> Self {
        Self {
            fs: true,
            search: true,
            exec: true,
            job: true,
            sandbox: os_sandbox_available,
            shell: cfg!(any(unix, windows)),
        }
    }

    pub fn from_handshake(handshake: &HandshakeResult) -> Self {
        Self {
            fs: handshake.has_capability("fs"),
            search: handshake.has_capability("search"),
            exec: handshake.has_capability("exec"),
            job: handshake.has_capability("job"),
            sandbox: handshake.has_capability("sandbox"),
            shell: handshake.has_capability("shell"),
        }
    }
}

/// Operator-side workspace file operations exposed over Core RPC.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkspaceFileOp {
    List,
    Read,
    GitStatus,
    GitDiff,
    GitReview,
    GitWrite,
    Write,
    Mkdir,
    OpenExternal,
    InspectDocument,
}

impl WorkspaceFileOp {
    pub fn from_rpc_method(method: &str) -> Option<Self> {
        match method {
            "workspace.files.list" => Some(Self::List),
            "workspace.files.read" => Some(Self::Read),
            "workspace.git.status" => Some(Self::GitStatus),
            "workspace.git.diff" => Some(Self::GitDiff),
            "workspace.git.review" => Some(Self::GitReview),
            "workspace.git.write" => Some(Self::GitWrite),
            "workspace.files.write" => Some(Self::Write),
            "workspace.files.mkdir" => Some(Self::Mkdir),
            "workspace.files.open_external" => Some(Self::OpenExternal),
            "workspace.files.inspect_document" => Some(Self::InspectDocument),
            _ => None,
        }
    }

    /// Opening a file in a native application can execute handlers (macros/scripts),
    /// so it takes the same workspace-write lease as an actual file mutation.
    pub fn requires_write_lease(self) -> bool {
        matches!(
            self,
            Self::Write | Self::Mkdir | Self::OpenExternal | Self::GitWrite
        )
    }
}

fn git_read_only() -> RpcError {
    RpcError::new(crate::wire::NOT_READY, "Git requires a writable workspace")
        .with_data(json!({"code": "git_read_only"}))
}

/// Operator-side lightweight emergency terminal operations exposed over Core RPC
/// (ADR-094 #5: account-level boundary, explicit confirmation, no auto-reconnect).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkspaceTerminalOp {
    Open,
    Input,
    Output,
    Resize,
    Close,
}

impl WorkspaceTerminalOp {
    pub fn from_rpc_method(method: &str) -> Option<Self> {
        match method {
            "workspace.terminal.open" => Some(Self::Open),
            "workspace.terminal.input" => Some(Self::Input),
            "workspace.terminal.output" => Some(Self::Output),
            "workspace.terminal.resize" => Some(Self::Resize),
            "workspace.terminal.close" => Some(Self::Close),
            _ => None,
        }
    }

    pub fn requires_write_lease(self) -> bool {
        matches!(self, Self::Open | Self::Input | Self::Resize)
    }

    pub fn plugin_method(self) -> &'static str {
        match self {
            Self::Open => METHOD_SHELL_OPEN,
            Self::Input => METHOD_SHELL_INPUT,
            Self::Output => METHOD_SHELL_OUTPUT,
            Self::Resize => METHOD_SHELL_RESIZE,
            Self::Close => METHOD_SHELL_CLOSE,
        }
    }
}

/// Execution backend boundary for a workspace.
///
/// Local workspaces implement this via [`LocalBackend`] wrapping `ToolHost`;
/// remote workspace plugins will supply their own implementation in later phases.
pub trait WorkspaceBackend: Send + Sync {
    fn location(&self) -> &WorkspaceLocation;
    fn browser_bridge(&self) -> BoxFuture<'_, Result<BrowserBridge, RpcError>> {
        Box::pin(async {
            Err(RpcError::new(
                crate::wire::NOT_READY,
                "browser_forward_unavailable",
            ))
        })
    }
    fn capabilities(&self) -> WorkspaceCapabilities;
    fn connection_state(&self) -> &'static str {
        "connected"
    }
    /// Wait only for an open already in progress. Never start a connection or
    /// delay a request to an offline workspace.
    fn pending_open(&self) -> Option<BoxFuture<'_, ()>> {
        None
    }
    /// Only remote roots require an RPC. Local instructions are read by the host.
    fn remote_instructions(
        &self,
        _dirs: Vec<String>,
    ) -> BoxFuture<'_, Result<FsInstructionsResult, RpcError>> {
        Box::pin(async { Err(RpcError::new(crate::wire::NOT_READY, "no remote workspace")) })
    }
    fn remote_diagnostic(&self) -> Option<(RemoteWorkspaceState, Option<String>)> {
        None
    }
    fn remote_unavailability(&self) -> Option<&'static str> {
        if self.location().is_local() {
            return None;
        }
        match self.connection_state() {
            "connecting" => Some("remote_connecting"),
            "disconnected" => Some(match self.remote_diagnostic().map(|(state, _)| state) {
                Some(RemoteWorkspaceState::HelperMissing) => "remote_helper_missing",
                Some(RemoteWorkspaceState::HelperVersionMismatch) => {
                    "remote_helper_version_mismatch"
                }
                _ => "remote_disconnected",
            }),
            _ => None,
        }
    }
    fn refresh_connection_state<'a>(
        &'a self,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = &'static str> + Send + 'a>> {
        Box::pin(async move { self.connection_state() })
    }
    fn context_info(&self) -> Value;
    fn definitions(&self) -> Vec<Value>;
    /// The environment and the offered tools describe the same workspace state.
    fn prompt_parts(&self) -> (Value, Vec<Value>) {
        (self.context_info(), self.definitions())
    }
    fn executor_info(&self) -> Vec<Value>;
    fn read_image_source(&self, source: &ImageSource) -> Result<Vec<u8>, ToolError>;
    fn workspace_file_op(
        &self,
        op: WorkspaceFileOp,
        writable: bool,
        params: Value,
    ) -> Result<Value, RpcError>;

    fn workspace_terminal_op(
        &self,
        _op: WorkspaceTerminalOp,
        _params: Value,
    ) -> Result<Value, RpcError> {
        Err(RpcError::new(
            crate::wire::NOT_READY,
            "workspace terminal is unavailable on this backend",
        )
        .with_data(json!({ "code": "terminal_unavailable" })))
    }

    /// Prepares a remote model tool call (`system.time`, `file.*`, `command.execute`,
    /// `job.start`, `job.read`). Local workspaces prepare these through `ToolHost`.
    fn prepare_remote_tool<'a>(
        &'a self,
        _call_id: uuid::Uuid,
        _name: &'a str,
        _arguments: Value,
        _mode: crate::permission::PermissionMode,
        _cancel: Option<&'a tokio_util::sync::CancellationToken>,
    ) -> BoxFuture<'a, Result<RemoteToolPlan, ToolError>> {
        Box::pin(async { Err(ToolError::new("remote_workspace_not_ready", false)) })
    }

    /// Executes a prepared remote model tool plan asynchronously through the plugin.
    fn execute_remote_tool<'a>(
        &'a self,
        _plan: RemoteToolPlan,
        _cancel: tokio_util::sync::CancellationToken,
        _start: crate::tools::StartFn,
        _not_after: std::time::Instant,
    ) -> Option<
        std::pin::Pin<Box<dyn std::future::Future<Output = crate::tools::ToolOutcome> + Send + 'a>>,
    > {
        None
    }

    /// Runs one already admitted job to its terminal receipt. The helper ID
    /// stays private to this operation; Core owns the session job identity.
    fn execute_remote_job<'a>(
        &'a self,
        _plan: RemoteToolPlan,
        _cancel: tokio_util::sync::CancellationToken,
        _output: crate::tools::OutputFn,
    ) -> Option<BoxFuture<'a, crate::tools::ToolOutcome>> {
        None
    }

    /// Queries SSH session status held by this worker's independent workspace plugin.
    fn workspace_ssh_status(&self, _params: Value) -> Result<Option<Value>, RpcError> {
        Ok(None)
    }

    /// Closes matching SSH session(s) held by this worker's independent workspace plugin.
    fn workspace_ssh_close(&self, _params: Value) -> Result<Option<Value>, RpcError> {
        Ok(None)
    }

    /// Re-opens this worker's SSH helper session (for example after `install_helper`)
    /// and refreshes advertised capabilities in place if the target matches.
    fn workspace_ssh_reconnect(
        &self,
        _connection_id: &str,
        _remote_root: &str,
        _trust_host_key_sha256: Option<String>,
        _helper_binary_path: Option<String>,
    ) -> Result<Value, RpcError> {
        Ok(json!({ "reconnected": false }))
    }

    /// Explicit opt-in bridge for local-only subsystems (local `ToolHost`
    /// command execution, host credential protection, local `AGENTS.md`/skills).
    fn local_tool_host(&self) -> Option<&Arc<ToolHost>> {
        None
    }

    /// Best-effort backend teardown on Core shutdown (e.g. closing local PTYs).
    fn shutdown(&self) {}
}

/// Local workspace backend backed directly by `ToolHost`.
pub struct LocalBackend {
    location: WorkspaceLocation,
    tools: Arc<ToolHost>,
    terminal: crate::local_terminal::LocalTerminalManager,
}

impl LocalBackend {
    pub fn new(tools: Arc<ToolHost>) -> Self {
        let location = tools.location();
        Self {
            location,
            tools,
            terminal: crate::local_terminal::LocalTerminalManager::default(),
        }
    }

    pub fn open(workspace: &Path, settings: ToolSettings) -> Result<Self, ToolError> {
        let host = ToolHost::new(workspace, settings)?;
        Ok(Self::new(Arc::new(host)))
    }

    pub fn tool_host(&self) -> &Arc<ToolHost> {
        &self.tools
    }
}

impl WorkspaceBackend for LocalBackend {
    fn location(&self) -> &WorkspaceLocation {
        &self.location
    }

    fn capabilities(&self) -> WorkspaceCapabilities {
        WorkspaceCapabilities::local(self.tools.local_os_sandbox_available())
    }

    fn connection_state(&self) -> &'static str {
        if self.tools.workspace_root().is_dir() {
            "connected"
        } else {
            "disconnected"
        }
    }

    fn context_info(&self) -> Value {
        self.tools.context_info()
    }

    fn definitions(&self) -> Vec<Value> {
        self.tools.definitions()
    }

    fn executor_info(&self) -> Vec<Value> {
        self.tools.executor_info()
    }

    fn read_image_source(&self, source: &ImageSource) -> Result<Vec<u8>, ToolError> {
        self.tools.read_image_source(source)
    }

    fn workspace_file_op(
        &self,
        op: WorkspaceFileOp,
        writable: bool,
        params: Value,
    ) -> Result<Value, RpcError> {
        #[cfg(not(any(all(target_os = "linux", not(target_env = "uclibc")), windows)))]
        {
            let _ = (op, writable, params);
            return Err(RpcError::new(
                crate::wire::NOT_READY,
                "workspace files are unavailable on this platform",
            ));
        }
        #[cfg(any(all(target_os = "linux", not(target_env = "uclibc")), windows))]
        {
            let root = self.tools.workspace_root();
            let checker = self.tools.snapshot_protected_paths();
            let check = |p: &Path| match &checker {
                Ok(f) => Ok(f(p)),
                Err(e) => Err(e.code.to_owned()),
            };
            match op {
                WorkspaceFileOp::List => crate::workspace_files::list(root, params, check),
                WorkspaceFileOp::GitStatus => {
                    crate::workspace_files::git_status(root, writable, params, check)
                }
                WorkspaceFileOp::GitWrite if !writable => Err(git_read_only()),
                WorkspaceFileOp::GitWrite => crate::workspace_files::git_write(root, params, check),
                WorkspaceFileOp::GitDiff => crate::workspace_files::git_diff(root, params, check),
                WorkspaceFileOp::GitReview => {
                    crate::workspace_files::git_review(root, params, check)
                }
                WorkspaceFileOp::Read => {
                    crate::workspace_files::read(root, writable, params, check)
                }
                WorkspaceFileOp::OpenExternal => {
                    crate::workspace_files::open_external(root, params, check)
                }
                WorkspaceFileOp::Mkdir => crate::workspace_files::mkdir(root, params, check),
                WorkspaceFileOp::Write => crate::workspace_files::write(root, params, check),
                WorkspaceFileOp::InspectDocument => {
                    crate::workspace_files::inspect_document(root, params, check)
                }
            }
        }
    }

    fn workspace_terminal_op(
        &self,
        op: WorkspaceTerminalOp,
        params: Value,
    ) -> Result<Value, RpcError> {
        self.terminal
            .dispatch(self.tools.workspace_root(), op, params)
    }

    fn local_tool_host(&self) -> Option<&Arc<ToolHost>> {
        Some(&self.tools)
    }

    fn shutdown(&self) {
        self.terminal.shutdown();
    }
}

/// Remote workspace backend routed to an enabled `kind = "workspace"` plugin.
///
/// Operator file operations (`workspace.files.*`), remote image reads, and
/// helper-backed workspace RPCs route through [`PluginSupervisor::call_daemon_rpc`]
/// using [`WorkspaceCallEnvelope`].
pub struct PluginWorkspaceBackend {
    location: WorkspaceLocation,
    plugin_id: String,
    job_default_timeout_ms: u64,
    job_max_output_bytes: usize,
    handshake: RwLock<HandshakeResult>,
    connection_state: RwLock<RemoteConnectionState>,
    remote_diagnostic: RwLock<Option<(RemoteWorkspaceState, Option<String>)>>,
    connection_epoch: AtomicU64,
    ssh_open_lock: Arc<tokio::sync::Mutex<()>>,
    last_status_probe: std::sync::Mutex<Option<std::time::Instant>>,
    ssh_target: Option<SshTarget>,
    supervisor: Arc<PluginSupervisor>,
    runtime_handle: Option<tokio::runtime::Handle>,
}

impl PluginWorkspaceBackend {
    pub fn new(
        location: WorkspaceLocation,
        plugin_id: String,
        handshake: HandshakeResult,
        supervisor: Arc<PluginSupervisor>,
        settings: &ToolSettings,
    ) -> Self {
        let initial_state = if handshake.has_capability("fs") {
            RemoteConnectionState::Connected
        } else {
            RemoteConnectionState::Disconnected
        };
        Self {
            location,
            plugin_id,
            job_default_timeout_ms: settings.timeout_ms,
            job_max_output_bytes: settings.max_output_bytes,
            handshake: RwLock::new(handshake),
            connection_state: RwLock::new(initial_state),
            remote_diagnostic: RwLock::new(None),
            connection_epoch: AtomicU64::new(1),
            ssh_open_lock: Arc::new(tokio::sync::Mutex::new(())),
            last_status_probe: std::sync::Mutex::new(None),
            ssh_target: None,
            supervisor,
            runtime_handle: tokio::runtime::Handle::try_current().ok(),
        }
    }

    pub fn with_ssh_target(mut self, target: SshTarget) -> Self {
        self.ssh_target = Some(target);
        self
    }

    pub fn with_connection_state(self, state: RemoteConnectionState) -> Self {
        self.set_connection_state(state);
        self
    }

    pub fn current_connection_state(&self) -> RemoteConnectionState {
        *self
            .connection_state
            .read()
            .unwrap_or_else(|e| e.into_inner())
    }

    pub fn set_connection_state(&self, state: RemoteConnectionState) -> u64 {
        let mut guard = self
            .connection_state
            .write()
            .unwrap_or_else(|e| e.into_inner());
        *guard = state;
        self.connection_epoch
            .fetch_add(1, Ordering::AcqRel)
            .wrapping_add(1)
    }

    fn set_remote_diagnostic(&self, diag: Option<(RemoteWorkspaceState, Option<String>)>) {
        *self
            .remote_diagnostic
            .write()
            .unwrap_or_else(|e| e.into_inner()) = diag;
    }

    pub fn apply_ssh_open_outcome(&self, capabilities: Option<Vec<String>>) {
        match capabilities {
            Some(caps) => {
                self.handshake
                    .write()
                    .unwrap_or_else(|e| e.into_inner())
                    .capabilities = caps;
                self.set_remote_diagnostic(None);
                self.set_connection_state(RemoteConnectionState::Connected);
            }
            None => {
                self.handshake
                    .write()
                    .unwrap_or_else(|e| e.into_inner())
                    .capabilities
                    .clear();
                self.set_connection_state(RemoteConnectionState::Disconnected);
            }
        }
    }

    fn disconnect_if_epoch_matches(&self, expected_epoch: u64, reason: &str) -> bool {
        let mut guard = self
            .connection_state
            .write()
            .unwrap_or_else(|e| e.into_inner());
        if self.connection_epoch.load(Ordering::Acquire) != expected_epoch
            || *guard != RemoteConnectionState::Connected
        {
            return false;
        }
        self.handshake
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .capabilities
            .clear();
        *guard = RemoteConnectionState::Disconnected;
        log::warn!("SSH workspace disconnected during {reason}");
        self.connection_epoch.fetch_add(1, Ordering::AcqRel);
        true
    }

    /// Initiates a non-blocking background `ssh.open` for this worker so
    /// unreachable remote hosts never stall worker readiness or the UI.
    pub fn spawn_background_ssh_open(
        self: &Arc<Self>,
        trust_host_key_sha256: Option<String>,
        helper_binary_path: Option<String>,
    ) {
        let Some(target) = self.ssh_target.clone() else {
            return;
        };
        // Publish Connecting only after taking the same lock as reconnect.
        // A first turn can start before the spawned task is polled.
        let Ok(guard) = Arc::clone(&self.ssh_open_lock).try_lock_owned() else {
            return;
        };
        self.set_connection_state(RemoteConnectionState::Connecting);
        let backend = Arc::clone(self);
        tokio::spawn(async move {
            let _guard = guard;
            let open_params = json!(SshOpenParams {
                auth_secret: resolve_ssh_auth_secret(&target),
                target: target.clone(),
                trust_host_key_sha256,
                helper_binary_path,
            });
            match backend
                .supervisor
                .call_daemon_rpc(
                    &backend.plugin_id,
                    METHOD_SSH_OPEN,
                    open_params,
                    REMOTE_SSH_OPEN_TIMEOUT,
                )
                .await
            {
                Ok(raw) => match serde_json::from_value::<SshOpenResult>(raw) {
                    Ok(opened) if opened.state == RemoteWorkspaceState::Ready => {
                        if !opened.bwrap_available {
                            log::warn!(
                                "ssh workspace {} ready with degraded sandbox: {}",
                                target.connection_id,
                                opened
                                    .detail
                                    .as_deref()
                                    .unwrap_or("remote bwrap unavailable")
                            );
                        }
                        backend.apply_ssh_open_outcome(Some(opened.capabilities));
                    }
                    Ok(opened) => {
                        log::warn!(
                            "ssh workspace {} opened without ready pa-helper ({:?}); tools will fail closed",
                            target.connection_id,
                            opened.state
                        );
                        backend.set_remote_diagnostic(Some((opened.state, opened.detail)));
                        backend.apply_ssh_open_outcome(None);
                    }
                    Err(err) => {
                        log::warn!(
                            "malformed ssh.open reply: {err}; degrading workspace capabilities"
                        );
                        backend.set_remote_diagnostic(None);
                        backend.apply_ssh_open_outcome(None);
                    }
                },
                Err(err) => {
                    // ADR-094 #2: workspace and sessions still open when helper is absent/unreachable,
                    // while all remote tools fail closed with explicit unavailable errors.
                    log::warn!(
                        "ssh.open failed for {} ({}): {}; workspace opened with unavailable tools",
                        target.connection_id,
                        target.remote_root,
                        err.message
                    );
                    backend.set_remote_diagnostic(None);
                    backend.apply_ssh_open_outcome(None);
                }
            }
        });
    }

    pub fn plugin_id(&self) -> &str {
        &self.plugin_id
    }

    pub fn handshake_snapshot(&self) -> HandshakeResult {
        self.handshake
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn remote_context(&self, hs: &HandshakeResult) -> Value {
        // Keep build metadata in the handshake. Only the workspace and its
        // protocol/capabilities affect the model's view of a remote session.
        serde_json::json!({
            "workspace_root": self.location.display_path(),
            "display": self.location.display_path(),
            "location": self.location.wire_location(),
            "backend": hs.backend_id,
            "plugin_id": self.plugin_id,
            "protocol": format!("{}.{}", hs.protocol.major, hs.protocol.minor),
            "supported": hs.has_capability("fs"),
            "capabilities": hs.capabilities,
        })
    }

    pub fn supervisor(&self) -> &Arc<PluginSupervisor> {
        &self.supervisor
    }

    fn remote_scope(&self) -> Result<(&str, &str), RpcError> {
        match &self.location {
            WorkspaceLocation::Ssh {
                connection_id,
                remote_root,
            } => Ok((connection_id.as_str(), remote_root.as_str())),
            WorkspaceLocation::Local { .. } => Err(RpcError::new(
                crate::wire::NOT_READY,
                "local location cannot invoke remote workspace plugin",
            )),
        }
    }

    /// Calls a session-bound method (`fs.*`, `git.*`, `proc.*`, `job.*`, `shell.*`) on the
    /// workspace plugin for this backend's `(connection_id, remote_root)`.
    pub async fn call_remote_method(
        &self,
        method: &str,
        params: Value,
        rpc_timeout: Duration,
    ) -> Result<Value, RpcError> {
        self.call_remote_method_inner(method, params, rpc_timeout, None)
            .await
    }

    async fn call_remote_method_inner(
        &self,
        method: &str,
        params: Value,
        rpc_timeout: Duration,
        cancel: Option<&tokio_util::sync::CancellationToken>,
    ) -> Result<Value, RpcError> {
        let (connection_id, remote_root) = self.remote_scope()?;
        let envelope = json!(WorkspaceCallEnvelope {
            connection_id: connection_id.to_string(),
            remote_root: remote_root.to_string(),
            params: if params.is_null() { json!({}) } else { params },
        });
        let epoch = self.connection_epoch.load(Ordering::Acquire);
        let result = self
            .supervisor
            .call_daemon_rpc_inner(&self.plugin_id, None, method, envelope, rpc_timeout, cancel)
            .await;
        if let Err(err) = &result
            && is_remote_disconnect_error(err)
        {
            self.disconnect_if_epoch_matches(epoch, method);
        }
        result
    }

    fn block_on_rpc<F, T>(&self, fut: F) -> Result<T, RpcError>
    where
        F: std::future::Future<Output = T>,
    {
        let handle = self
            .runtime_handle
            .clone()
            .or_else(|| tokio::runtime::Handle::try_current().ok())
            .ok_or_else(|| {
                RpcError::new(
                    crate::wire::NOT_READY,
                    "no async runtime available for remote workspace call",
                )
            })?;
        if tokio::runtime::Handle::try_current()
            .is_ok_and(|cur| cur.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread)
        {
            Ok(tokio::task::block_in_place(|| handle.block_on(fut)))
        } else {
            Ok(handle.block_on(fut))
        }
    }

    fn ensure_remote_ready(&self) -> Result<(), RpcError> {
        if let Some(code) = self.remote_unavailability() {
            return Err(
                RpcError::new(crate::wire::NOT_READY, code).with_data(json!({ "code": code }))
            );
        }
        Ok(())
    }

    pub async fn workspace_file_op_async(
        &self,
        op: WorkspaceFileOp,
        workspace_writable: bool,
        params: Value,
    ) -> Result<Value, RpcError> {
        self.ensure_remote_ready()?;
        if !self.handshake_snapshot().has_capability("fs") {
            return Err(RpcError::new(
                crate::wire::NOT_READY,
                "remote workspace plugin does not advertise 'fs' capability",
            ));
        }
        match op {
            WorkspaceFileOp::GitWrite if !workspace_writable => Err(git_read_only()),
            WorkspaceFileOp::GitStatus
            | WorkspaceFileOp::GitDiff
            | WorkspaceFileOp::GitReview
            | WorkspaceFileOp::GitWrite => {
                // Git operations are optional on older helpers. Do not make their
                // absence a handshake failure or fall back to the local host.
                let method = if op == WorkspaceFileOp::GitStatus {
                    METHOD_GIT_STATUS
                } else if op == WorkspaceFileOp::GitReview {
                    METHOD_GIT_REVIEW
                } else if op == WorkspaceFileOp::GitWrite {
                    METHOD_GIT_WRITE
                } else {
                    METHOD_GIT_DIFF
                };
                match self
                    .call_remote_method(method, params, REMOTE_FS_RPC_TIMEOUT)
                    .await
                {
                    Err(err) if err.code == -32601 => Err(RpcError::new(
                        crate::wire::NOT_READY,
                        "remote Git operations require an updated SSH plugin and helper",
                    )
                    .with_data(json!({"code": "remote_git_unsupported"}))),
                    Ok(mut status) if op == WorkspaceFileOp::GitStatus && !workspace_writable => {
                        if let Some(map) = status.as_object_mut() {
                            map.remove("index_token");
                        }
                        Ok(status)
                    }
                    result => result,
                }
            }
            WorkspaceFileOp::OpenExternal => Err(RpcError::new(
                crate::wire::NOT_READY,
                "opening files in a local desktop application is unavailable for remote workspaces",
            )
            .with_data(json!({ "code": "remote_open_external_unsupported" }))),
            WorkspaceFileOp::InspectDocument => {
                use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
                const MAX_REMOTE_OFFICE_CHUNKS: usize = 64;
                const REMOTE_OFFICE_INSPECT_DEADLINE: Duration = Duration::from_secs(25);
                let req: crate::workspace_files::InspectDocumentParams =
                    serde_json::from_value(if params.is_null() { json!({}) } else { params })
                        .map_err(|_| {
                            RpcError::invalid_params(
                                "invalid workspace.files.inspect_document parameters",
                            )
                        })?;
                let trimmed_path = req.path.trim();
                let media = classify_media_by_extension(trimmed_path);
                if !crate::office_inspect::is_supported_extension(media.extension) {
                    return Err(
                        RpcError::invalid_params("unsupported Office document format")
                            .with_data(json!({ "code": "unsupported_document_format" })),
                    );
                }
                let deadline = std::time::Instant::now() + REMOTE_OFFICE_INSPECT_DEADLINE;
                let mut offset = 0u64;
                let mut bytes = Vec::new();
                let mut resolved_path;
                let mut chunks = 0usize;
                loop {
                    chunks += 1;
                    if chunks > MAX_REMOTE_OFFICE_CHUNKS {
                        return Err(RpcError::new(
                            crate::wire::NOT_READY,
                            "document chunk count exceeded preview limit",
                        )
                        .with_data(json!({ "code": "document_limit_exceeded" })));
                    }
                    let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                    if remaining.is_zero() {
                        return Err(RpcError::new(
                            crate::wire::NOT_READY,
                            "timed out reading remote document for preview",
                        )
                        .with_data(json!({ "code": "timeout" })));
                    }
                    let raw = self
                        .call_remote_method(
                            METHOD_FS_READ,
                            json!(FsReadParams {
                                path: req.path.clone(),
                                offset,
                                max_bytes: Some(384 * 1024),
                                encoding: FsReadEncoding::Base64,
                                omit_sha256: true,
                            }),
                            remaining.min(REMOTE_FS_RPC_TIMEOUT),
                        )
                        .await?;
                    let parsed: FsReadResult = serde_json::from_value(raw).map_err(|_| {
                        RpcError::new(crate::wire::NOT_READY, "malformed remote fs.read response")
                    })?;
                    resolved_path = parsed.path;
                    if parsed.bytes > crate::office_inspect::MAX_OFFICE_INSPECT_BYTES as u64 {
                        return Err(RpcError::new(
                            crate::wire::NOT_READY,
                            "document exceeds 16 MiB preview limit",
                        )
                        .with_data(json!({ "code": "document_too_large" })));
                    }
                    let Some(chunk_b64) = parsed.content.as_deref() else {
                        break;
                    };
                    let decoded = BASE64.decode(chunk_b64).map_err(|_| {
                        RpcError::new(
                            crate::wire::NOT_READY,
                            "invalid base64 chunk from remote fs.read",
                        )
                    })?;
                    if decoded.is_empty() {
                        break;
                    }
                    if bytes.len().saturating_add(decoded.len())
                        > crate::office_inspect::MAX_OFFICE_INSPECT_BYTES
                    {
                        return Err(RpcError::new(
                            crate::wire::NOT_READY,
                            "document exceeds 16 MiB preview limit",
                        )
                        .with_data(json!({ "code": "document_too_large" })));
                    }
                    bytes.extend_from_slice(&decoded);
                    if !parsed.has_more || parsed.next_offset <= offset {
                        break;
                    }
                    offset = parsed.next_offset;
                }
                let resolved_media = classify_media_by_extension(&resolved_path);
                let ext = if crate::office_inspect::is_supported_extension(resolved_media.extension)
                {
                    resolved_media.extension
                } else {
                    return Err(
                        RpcError::invalid_params("unsupported Office document format")
                            .with_data(json!({ "code": "unsupported_document_format" })),
                    );
                };
                let inspected =
                    crate::office_inspect::inspect_document(ext, &bytes, req.sheet.as_deref())
                        .map_err(|err| {
                            RpcError::new(crate::wire::NOT_READY, err.message)
                                .with_data(json!({ "code": err.code }))
                        })?;
                Ok(json!({
                    "path": resolved_path,
                    "bytes": bytes.len(),
                    "sha256": crate::workspace_files::document_sha256(&bytes),
                    "document": inspected,
                }))
            }
            WorkspaceFileOp::List => {
                let raw = self
                    .call_remote_method(METHOD_FS_LIST, params, REMOTE_FS_RPC_TIMEOUT)
                    .await?;
                let parsed: FsListResult = serde_json::from_value(raw).map_err(|_| {
                    RpcError::new(crate::wire::NOT_READY, "malformed remote fs.list response")
                })?;
                let projected: Vec<Value> = parsed
                    .entries
                    .into_iter()
                    .map(|e| {
                        let is_dir = e.kind == "dir";
                        let media = if is_dir {
                            None
                        } else {
                            Some(classify_media_by_extension(&e.name))
                        };
                        json!({
                            "name": e.name,
                            "path": e.path,
                            "kind": e.kind,
                            "bytes": e.bytes,
                            "extension": media.map_or("", |m| m.extension),
                            "media_kind": media.map_or("directory", |m| m.kind),
                            "mime": media.map_or("", |m| m.mime),
                            "symlink": e.symlink,
                        })
                    })
                    .collect();
                Ok(json!({
                    "path": parsed.path,
                    "entries": projected,
                    "truncated": parsed.truncated,
                    "total_seen": parsed.total_seen,
                }))
            }
            WorkspaceFileOp::Read => {
                let mut req: FsReadParams =
                    serde_json::from_value(if params.is_null() { json!({}) } else { params })
                        .map_err(|_| {
                            RpcError::invalid_params("invalid workspace.files.read parameters")
                        })?;
                let pre_media = classify_media_by_extension(&req.path);
                let auto_omit_binary = req.encoding == FsReadEncoding::Auto
                    && ((pre_media.kind == "image" && pre_media.extension != "svg")
                        || pre_media.kind == "document");
                if auto_omit_binary {
                    req.offset = 0;
                    req.max_bytes = Some(1);
                }
                let raw = self
                    .call_remote_method(METHOD_FS_READ, json!(req), REMOTE_FS_RPC_TIMEOUT)
                    .await?;
                let parsed: FsReadResult = serde_json::from_value(raw).map_err(|_| {
                    RpcError::new(crate::wire::NOT_READY, "malformed remote fs.read response")
                })?;
                let media = classify_media_by_extension(&parsed.path);
                let media_json = json!({
                    "extension": media.extension,
                    "kind": media.kind,
                    "mime": media.mime,
                    "display_aware": media.display_aware,
                });
                let is_svg = media.extension == "svg";
                let auto_omit_binary = req.encoding == FsReadEncoding::Auto
                    && ((media.kind == "image" && !is_svg) || media.kind == "document");
                if auto_omit_binary {
                    return Ok(json!({
                        "path": parsed.path,
                        "bytes": parsed.bytes,
                        "offset": 0,
                        "chunk_bytes": 0,
                        "next_offset": 0,
                        "has_more": parsed.bytes > 0,
                        "sha256": parsed.sha256,
                        "encoding": "omitted",
                        "content": Value::Null,
                        "binary": true,
                        "truncated": false,
                        "writable": false,
                        "media": media_json,
                    }));
                }
                let writable = workspace_writable
                    && !req.omit_sha256
                    && !parsed.binary
                    && !parsed.symlink
                    && !parsed.in_git
                    && !parsed.truncated
                    && parsed.bytes <= MAX_REMOTE_EDIT_BYTES;
                Ok(json!({
                    "path": parsed.path,
                    "bytes": parsed.bytes,
                    "offset": parsed.offset,
                    "chunk_bytes": parsed.chunk_bytes,
                    "next_offset": parsed.next_offset,
                    "has_more": parsed.has_more,
                    "sha256": parsed.sha256,
                    "encoding": parsed.encoding,
                    "content": parsed.content,
                    "binary": parsed.binary,
                    "truncated": parsed.truncated,
                    "writable": writable,
                    "media": media_json,
                }))
            }
            WorkspaceFileOp::Write => {
                let raw = self
                    .call_remote_method(METHOD_FS_WRITE, params, REMOTE_FS_RPC_TIMEOUT)
                    .await?;
                let parsed: FsWriteResult = serde_json::from_value(raw).map_err(|_| {
                    RpcError::new(crate::wire::NOT_READY, "malformed remote fs.write response")
                })?;
                Ok(json!({
                    "path": parsed.path,
                    "bytes": parsed.bytes,
                    "sha256": parsed.sha256,
                    "created": parsed.created,
                    "effect": parsed.effect,
                }))
            }
            WorkspaceFileOp::Mkdir => {
                let raw = self
                    .call_remote_method(METHOD_FS_MKDIR, params, REMOTE_FS_RPC_TIMEOUT)
                    .await?;
                let parsed: FsMkdirResult = serde_json::from_value(raw).map_err(|_| {
                    RpcError::new(crate::wire::NOT_READY, "malformed remote fs.mkdir response")
                })?;
                Ok(json!({
                    "path": parsed.path,
                    "created": parsed.created,
                    "effect": parsed.effect,
                }))
            }
        }
    }

    pub async fn read_image_source_async(
        &self,
        source: &ImageSource,
    ) -> Result<Vec<u8>, ToolError> {
        if !self.handshake_snapshot().has_capability("fs") {
            return Err(ToolError::new("remote_workspace_not_ready", false));
        }
        let mut out = Vec::new();
        let mut offset = 0u64;
        loop {
            let params = json!(FsReadParams {
                path: source.path.clone(),
                offset,
                max_bytes: Some(REMOTE_IMAGE_CHUNK_BYTES),
                encoding: FsReadEncoding::Base64,
                omit_sha256: true,
            });
            let raw = self
                .call_remote_method(METHOD_FS_READ, params, REMOTE_FS_RPC_TIMEOUT)
                .await
                .map_err(|err| map_remote_image_error(&err))?;
            let parsed: FsReadResult = serde_json::from_value(raw)
                .map_err(|_| ToolError::new("filesystem_error", false))?;
            if parsed.bytes > MAX_IMAGE_BYTES as u64 {
                return Err(ToolError::new("image_too_large", false));
            }
            let encoded = parsed
                .content
                .as_deref()
                .ok_or_else(|| ToolError::new("filesystem_error", false))?;
            let chunk = BASE64
                .decode(encoded.as_bytes())
                .map_err(|_| ToolError::new("filesystem_error", false))?;
            if out.len().saturating_add(chunk.len()) > MAX_IMAGE_BYTES {
                return Err(ToolError::new("image_too_large", false));
            }
            out.extend_from_slice(&chunk);
            if !parsed.has_more || chunk.is_empty() || parsed.next_offset <= offset {
                break;
            }
            offset = parsed.next_offset;
        }
        Ok(out)
    }
}

fn map_remote_image_error(err: &RpcError) -> ToolError {
    if let Some(code) = err
        .data
        .as_ref()
        .and_then(|d| d.get("code"))
        .and_then(Value::as_str)
    {
        match code {
            "outside_workspace" | "invalid_workspace_path" => {
                return ToolError::new("outside_workspace", false);
            }
            "not_found" => return ToolError::new("not_found", false),
            _ => {}
        }
    }
    if err.code == crate::wire::NOT_FOUND {
        return ToolError::new("not_found", false);
    }
    ToolError::new("filesystem_error", false)
}

impl WorkspaceBackend for PluginWorkspaceBackend {
    fn browser_bridge(&self) -> BoxFuture<'_, Result<BrowserBridge, RpcError>> {
        Box::pin(async move {
            let route = self
                .call_remote_method(METHOD_SSH_BROWSER_BRIDGE, json!({}), Duration::from_secs(5))
                .await?;
            serde_json::from_value(route)
                .map_err(|_| RpcError::new(crate::wire::NOT_READY, "browser_forward_unavailable"))
        })
    }

    fn location(&self) -> &WorkspaceLocation {
        &self.location
    }

    fn capabilities(&self) -> WorkspaceCapabilities {
        let hs = self.handshake_snapshot();
        WorkspaceCapabilities::from_handshake(&hs)
    }

    fn connection_state(&self) -> &'static str {
        self.current_connection_state().as_str()
    }

    fn remote_instructions(
        &self,
        scope_dirs: Vec<String>,
    ) -> BoxFuture<'_, Result<FsInstructionsResult, RpcError>> {
        Box::pin(async move {
            self.ensure_remote_ready()?;
            let result = self
                .call_remote_method(
                    METHOD_FS_INSTRUCTIONS,
                    json!(FsInstructionsParams { scope_dirs }),
                    REMOTE_FS_RPC_TIMEOUT,
                )
                .await?;
            serde_json::from_value(result).map_err(|_| {
                RpcError::new(
                    crate::wire::NOT_READY,
                    "invalid remote project instructions",
                )
            })
        })
    }

    fn pending_open(&self) -> Option<BoxFuture<'_, ()>> {
        if self.current_connection_state() != RemoteConnectionState::Connecting {
            return None;
        }
        Some(Box::pin(async { drop(self.ssh_open_lock.lock().await) }))
    }

    fn remote_diagnostic(&self) -> Option<(RemoteWorkspaceState, Option<String>)> {
        if self.current_connection_state() == RemoteConnectionState::Connected {
            return None;
        }
        self.remote_diagnostic
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn refresh_connection_state<'a>(
        &'a self,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = &'static str> + Send + 'a>> {
        Box::pin(async move {
            let state = self.current_connection_state();
            if state != RemoteConnectionState::Connected {
                return state.as_str();
            }
            let Ok((my_conn, my_root)) = self.remote_scope() else {
                return state.as_str();
            };
            {
                let mut last = self
                    .last_status_probe
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                let now = std::time::Instant::now();
                if last.is_some_and(|prev| now.duration_since(prev) < REMOTE_STATUS_PROBE_INTERVAL)
                {
                    return state.as_str();
                }
                *last = Some(now);
            }
            let expected_root = normalize_remote_root_key(my_root);
            let epoch = self.connection_epoch.load(Ordering::Acquire);
            match self
                .supervisor
                .call_daemon_rpc(
                    &self.plugin_id,
                    METHOD_SSH_STATUS,
                    json!({ "connection_id": my_conn }),
                    REMOTE_STATUS_PROBE_TIMEOUT,
                )
                .await
            {
                Ok(val) => {
                    let active =
                        val.get("sessions")
                            .and_then(Value::as_array)
                            .is_some_and(|sessions| {
                                sessions.iter().any(|s| {
                                    s.get("connection_id").and_then(Value::as_str) == Some(my_conn)
                                        && s.get("remote_root").and_then(Value::as_str).is_some_and(
                                            |r| normalize_remote_root_key(r) == expected_root,
                                        )
                                })
                            });
                    if !active {
                        self.disconnect_if_epoch_matches(
                            epoch,
                            "ssh.status (helper missing from session list)",
                        );
                    }
                    self.current_connection_state().as_str()
                }
                Err(err) if is_remote_disconnect_error(&err) => {
                    self.disconnect_if_epoch_matches(epoch, "ssh.status (transport disconnected)");
                    self.current_connection_state().as_str()
                }
                Err(_) => self.current_connection_state().as_str(),
            }
        })
    }

    fn context_info(&self) -> Value {
        self.remote_context(&self.handshake_snapshot())
    }

    fn prompt_parts(&self) -> (Value, Vec<Value>) {
        let hs = self.handshake_snapshot();
        (
            self.remote_context(&hs),
            remote_tools::remote_tool_definitions(&hs, self.job_default_timeout_ms),
        )
    }

    fn definitions(&self) -> Vec<Value> {
        let hs = self.handshake_snapshot();
        remote_tools::remote_tool_definitions(&hs, self.job_default_timeout_ms)
    }

    fn executor_info(&self) -> Vec<Value> {
        Vec::new()
    }

    fn read_image_source(&self, source: &ImageSource) -> Result<Vec<u8>, ToolError> {
        self.block_on_rpc(self.read_image_source_async(source))
            .unwrap_or_else(|_| Err(ToolError::new("remote_workspace_not_ready", false)))
    }

    fn workspace_file_op(
        &self,
        op: WorkspaceFileOp,
        writable: bool,
        params: Value,
    ) -> Result<Value, RpcError> {
        self.block_on_rpc(self.workspace_file_op_async(op, writable, params))?
    }

    fn workspace_terminal_op(
        &self,
        op: WorkspaceTerminalOp,
        params: Value,
    ) -> Result<Value, RpcError> {
        self.ensure_remote_ready()?;
        if !self.handshake_snapshot().has_capability("shell") {
            return Err(RpcError::new(
                crate::wire::NOT_READY,
                "remote workspace plugin does not advertise 'shell' capability",
            )
            .with_data(json!({ "code": "terminal_unavailable" })));
        }
        self.block_on_rpc(self.call_remote_method(
            op.plugin_method(),
            params,
            REMOTE_FS_RPC_TIMEOUT,
        ))?
    }

    fn workspace_ssh_status(&self, params: Value) -> Result<Option<Value>, RpcError> {
        let val = self.block_on_rpc(self.supervisor.call_daemon_rpc(
            &self.plugin_id,
            METHOD_SSH_STATUS,
            params,
            Duration::from_secs(15),
        ))??;
        Ok(Some(val))
    }

    fn workspace_ssh_close(&self, params: Value) -> Result<Option<Value>, RpcError> {
        if let Ok((my_conn, my_root)) = self.remote_scope()
            && let Some(cid) = params.get("connection_id").and_then(Value::as_str)
        {
            if cid != my_conn {
                return Ok(Some(json!({ "closed": 0 })));
            }
            if let Some(root) = params.get("remote_root").and_then(Value::as_str)
                && normalize_remote_root_key(root) != normalize_remote_root_key(my_root)
            {
                return Ok(Some(json!({ "closed": 0 })));
            }
        }
        let val = self.block_on_rpc(async {
            let _guard = self.ssh_open_lock.lock().await;
            let val = self
                .supervisor
                .call_daemon_rpc(
                    &self.plugin_id,
                    METHOD_SSH_CLOSE,
                    params,
                    Duration::from_secs(15),
                )
                .await?;
            if val
                .get("closed")
                .and_then(Value::as_u64)
                .is_some_and(|n| n > 0)
            {
                self.set_remote_diagnostic(None);
                self.apply_ssh_open_outcome(None);
                log::info!("SSH workspace closed by explicit request");
            }
            Ok::<Value, RpcError>(val)
        })??;
        Ok(Some(val))
    }

    fn workspace_ssh_reconnect(
        &self,
        connection_id: &str,
        remote_root: &str,
        trust_host_key_sha256: Option<String>,
        helper_binary_path: Option<String>,
    ) -> Result<Value, RpcError> {
        let Ok((my_conn, my_root)) = self.remote_scope() else {
            return Ok(json!({ "reconnected": false }));
        };
        if my_conn != connection_id
            || (!remote_root.is_empty()
                && normalize_remote_root_key(my_root) != normalize_remote_root_key(remote_root))
        {
            return Ok(json!({ "reconnected": false }));
        }
        let Some(target) = self.ssh_target.clone() else {
            return Ok(json!({ "reconnected": false }));
        };
        let auth_secret = resolve_ssh_auth_secret(&target);
        let open_params = json!(SshOpenParams {
            target,
            trust_host_key_sha256,
            helper_binary_path,
            auth_secret,
        });
        self.block_on_rpc(async {
            let _guard = self.ssh_open_lock.lock().await;
            self.set_connection_state(RemoteConnectionState::Connecting);
            let raw = match self
                .supervisor
                .call_daemon_rpc(
                    &self.plugin_id,
                    METHOD_SSH_OPEN,
                    open_params,
                    REMOTE_SSH_OPEN_TIMEOUT,
                )
                .await
            {
                Ok(raw) => raw,
                Err(err) => {
                    self.set_remote_diagnostic(None);
                    self.apply_ssh_open_outcome(None);
                    return Err(err);
                }
            };
            let opened: SshOpenResult = match serde_json::from_value(raw) {
                Ok(opened) => opened,
                Err(_) => {
                    self.set_remote_diagnostic(None);
                    self.apply_ssh_open_outcome(None);
                    return Err(RpcError::new(
                        crate::wire::NOT_READY,
                        "malformed ssh.open reconnect reply",
                    ));
                }
            };
            if opened.state == RemoteWorkspaceState::Ready {
                self.apply_ssh_open_outcome(Some(opened.capabilities));
                let mut reply = json!({ "reconnected": true, "state": opened.state });
                if let Some(detail) = opened.detail {
                    reply["detail"] = json!(detail);
                }
                Ok(reply)
            } else {
                self.set_remote_diagnostic(Some((opened.state, opened.detail.clone())));
                self.apply_ssh_open_outcome(None);
                let mut reply = json!({
                    "reconnected": false,
                    "state": opened.state,
                });
                if let Some(detail) = opened.detail {
                    reply["detail"] = json!(detail);
                }
                if let Some(host_key) = opened.host_key {
                    reply["host_key"] = json!(host_key);
                }
                Ok(reply)
            }
        })?
    }

    fn prepare_remote_tool<'a>(
        &'a self,
        call_id: uuid::Uuid,
        name: &'a str,
        arguments: Value,
        mode: crate::permission::PermissionMode,
        cancel: Option<&'a tokio_util::sync::CancellationToken>,
    ) -> BoxFuture<'a, Result<RemoteToolPlan, ToolError>> {
        Box::pin(async move {
            let hs = self.handshake_snapshot();
            let mut plan = remote_tools::prepare_remote_tool(
                &hs,
                &self.location,
                call_id,
                name,
                arguments,
                mode,
                self.job_default_timeout_ms,
            )
            .map_err(|error| {
                // A disconnected helper clears its capabilities. Preserve actual
                // capability errors and tools that need no helper (e.g. system time).
                if matches!(
                    error.code,
                    "remote_helper_unavailable" | "remote_exec_unavailable"
                ) && let Some(code) = self.remote_unavailability()
                {
                    return ToolError::new(code, false);
                }
                error
            })?;
            plan.prepare_mounts(self, cancel).await?;
            Ok(plan)
        })
    }

    fn execute_remote_tool<'a>(
        &'a self,
        plan: RemoteToolPlan,
        cancel: tokio_util::sync::CancellationToken,
        start: crate::tools::StartFn,
        not_after: std::time::Instant,
    ) -> Option<
        std::pin::Pin<Box<dyn std::future::Future<Output = crate::tools::ToolOutcome> + Send + 'a>>,
    > {
        Some(Box::pin(remote_tools::execute_remote_tool(
            self, plan, cancel, start, not_after,
        )))
    }

    fn execute_remote_job<'a>(
        &'a self,
        plan: RemoteToolPlan,
        cancel: tokio_util::sync::CancellationToken,
        output: crate::tools::OutputFn,
    ) -> Option<BoxFuture<'a, crate::tools::ToolOutcome>> {
        Some(Box::pin(remote_tools::execute_remote_job(
            self, plan, cancel, output,
        )))
    }
}

#[derive(Debug)]
pub enum BackendResolveError {
    InvalidLocation(WorkspaceLocationError),
    UnsupportedBackend {
        backend: &'static str,
    },
    PluginUnavailable {
        backend: &'static str,
        detail: String,
    },
    LocalInit(ToolError),
}

impl BackendResolveError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::InvalidLocation(err) => err.code(),
            Self::UnsupportedBackend { .. } => "unsupported_workspace_backend",
            Self::PluginUnavailable { .. } => "workspace_plugin_unavailable",
            Self::LocalInit(err) => err.code,
        }
    }
}

impl fmt::Display for BackendResolveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidLocation(err) => write!(f, "invalid workspace location: {err}"),
            Self::UnsupportedBackend { backend } => {
                write!(f, "workspace backend '{backend}' is not supported")
            }
            Self::PluginUnavailable { backend, detail } => {
                write!(
                    f,
                    "workspace plugin for '{backend}' is unavailable: {detail}"
                )
            }
            Self::LocalInit(err) => write!(f, "local workspace initialization failed: {err}"),
        }
    }
}

impl std::error::Error for BackendResolveError {}

impl From<WorkspaceLocationError> for BackendResolveError {
    fn from(value: WorkspaceLocationError) -> Self {
        Self::InvalidLocation(value)
    }
}

impl From<ToolError> for BackendResolveError {
    fn from(value: ToolError) -> Self {
        Self::LocalInit(value)
    }
}

/// Resolves a [`WorkspaceLocation`] into its concrete [`WorkspaceBackend`].
pub struct BackendResolver;

impl BackendResolver {
    pub fn open(
        location: &WorkspaceLocation,
        settings: ToolSettings,
    ) -> Result<Arc<dyn WorkspaceBackend>, BackendResolveError> {
        location.validate()?;
        match location {
            WorkspaceLocation::Local { root } => Ok(Arc::new(LocalBackend::open(root, settings)?)),
            WorkspaceLocation::Ssh { .. } => Err(BackendResolveError::UnsupportedBackend {
                backend: location.backend_kind(),
            }),
        }
    }

    pub fn from_local_host(
        location: &WorkspaceLocation,
        tools: Arc<ToolHost>,
    ) -> Result<Arc<dyn WorkspaceBackend>, BackendResolveError> {
        location.validate()?;
        match location {
            WorkspaceLocation::Local { .. } => Ok(Arc::new(LocalBackend::new(tools))),
            WorkspaceLocation::Ssh { .. } => Err(BackendResolveError::UnsupportedBackend {
                backend: location.backend_kind(),
            }),
        }
    }

    /// Resolves `location` using `LocalBackend` for local workspaces (never touching
    /// `PluginSupervisor`) and an active handshaken `kind = "workspace"` plugin for
    /// remote locations.
    pub async fn resolve_with_plugins(
        location: &WorkspaceLocation,
        settings: ToolSettings,
        supervisor: &Arc<PluginSupervisor>,
    ) -> Result<Arc<dyn WorkspaceBackend>, BackendResolveError> {
        location.validate()?;
        match location {
            WorkspaceLocation::Local { root } => Ok(Arc::new(LocalBackend::open(root, settings)?)),
            WorkspaceLocation::Ssh { .. } => {
                let backend = location.backend_kind();
                let (plugin_id, handshake) = supervisor
                    .ensure_workspace_backend(backend)
                    .await
                    .map_err(|err| BackendResolveError::PluginUnavailable {
                        backend,
                        detail: err.message,
                    })?;
                Ok(Arc::new(PluginWorkspaceBackend::new(
                    location.clone(),
                    plugin_id,
                    handshake,
                    Arc::clone(supervisor),
                    &settings,
                )))
            }
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn workspace_location_validates_local_and_ssh_variants() {
        #[cfg(windows)]
        let (local_path, root_path, traversal_path, bad_ctrl_path) = (
            r"C:\home\user\project",
            r"C:\",
            r"C:\tmp\..\etc",
            "C:\\tmp\\bad\nname",
        );
        #[cfg(not(windows))]
        let (local_path, root_path, traversal_path, bad_ctrl_path) =
            ("/home/user/project", "/", "/tmp/../etc", "/tmp/bad\nname");
        let local = WorkspaceLocation::local(local_path);
        assert!(local.validate().is_ok());
        assert_eq!(local.wire_location(), "local");
        assert_eq!(local.backend_kind(), "local");
        assert!(local.is_local());
        assert!(!local.is_remote());
        assert_eq!(local.local_root(), Some(Path::new(local_path)));
        assert_eq!(local.display_name(), "project");
        assert_eq!(
            WorkspaceLocation::local(root_path).display_name(),
            root_path
        );

        assert_eq!(
            WorkspaceLocation::local("").validate(),
            Err(WorkspaceLocationError::EmptyLocalRoot)
        );
        assert_eq!(
            WorkspaceLocation::local("relative/path").validate(),
            Err(WorkspaceLocationError::RelativeLocalRoot)
        );
        assert_eq!(
            WorkspaceLocation::local(traversal_path).validate(),
            Err(WorkspaceLocationError::ParentTraversal)
        );
        assert_eq!(
            WorkspaceLocation::local(bad_ctrl_path).validate(),
            Err(WorkspaceLocationError::InvalidControlCharacter)
        );

        let ssh = WorkspaceLocation::ssh("dev-box", "/srv/app/").unwrap();
        assert_eq!(ssh.wire_location(), "remote");
        assert_eq!(ssh.backend_kind(), "ssh");
        assert!(ssh.is_remote());
        assert_eq!(ssh.local_root(), None);
        assert_eq!(ssh.display_path(), "/srv/app/");
        assert_eq!(ssh.display_name(), "app");
        assert_eq!(
            WorkspaceLocation::ssh("dev-box", "/")
                .unwrap()
                .display_name(),
            "/"
        );

        assert_eq!(
            WorkspaceLocation::ssh("", "/srv/app"),
            Err(WorkspaceLocationError::InvalidConnectionId)
        );
        assert_eq!(
            WorkspaceLocation::ssh("bad id", "/srv/app"),
            Err(WorkspaceLocationError::InvalidConnectionId)
        );
        assert_eq!(
            WorkspaceLocation::ssh("bad/id", "/srv/app"),
            Err(WorkspaceLocationError::InvalidConnectionId)
        );
        assert_eq!(
            WorkspaceLocation::ssh("dev-box", "relative/dir"),
            Err(WorkspaceLocationError::RelativeRemoteRoot)
        );
        assert_eq!(
            WorkspaceLocation::ssh("dev-box", "/srv/../etc"),
            Err(WorkspaceLocationError::ParentTraversal)
        );
        assert_eq!(
            WorkspaceLocation::ssh("dev-box", "/srv/\0app"),
            Err(WorkspaceLocationError::InvalidControlCharacter)
        );
    }

    #[test]
    fn workspace_location_serde_roundtrip_and_rejects_unknown_fields() {
        let local = WorkspaceLocation::local("/tmp/ws");
        let encoded = serde_json::to_string(&local).unwrap();
        assert_eq!(
            serde_json::from_str::<WorkspaceLocation>(&encoded).unwrap(),
            local
        );

        let ssh = WorkspaceLocation::ssh("prod-1", "/opt/repo").unwrap();
        let encoded = serde_json::to_string(&ssh).unwrap();
        assert_eq!(
            serde_json::from_str::<WorkspaceLocation>(&encoded).unwrap(),
            ssh
        );

        let extra = r#"{"kind":"ssh","connection_id":"a","remote_root":"/x","extra":1}"#;
        assert!(serde_json::from_str::<WorkspaceLocation>(extra).is_err());
    }

    #[test]
    fn workspace_file_op_mapping_and_lease_classification() {
        assert_eq!(
            WorkspaceFileOp::from_rpc_method("workspace.files.list"),
            Some(WorkspaceFileOp::List)
        );
        assert!(!WorkspaceFileOp::List.requires_write_lease());
        assert!(!WorkspaceFileOp::Read.requires_write_lease());
        assert!(!WorkspaceFileOp::GitStatus.requires_write_lease());
        assert!(!WorkspaceFileOp::GitDiff.requires_write_lease());
        assert!(!WorkspaceFileOp::GitReview.requires_write_lease());
        assert!(WorkspaceFileOp::GitWrite.requires_write_lease());
        assert!(WorkspaceFileOp::Write.requires_write_lease());
        assert!(WorkspaceFileOp::Mkdir.requires_write_lease());
        assert!(WorkspaceFileOp::OpenExternal.requires_write_lease());
        assert_eq!(WorkspaceFileOp::from_rpc_method("workspace.get"), None);
    }

    #[cfg(any(all(target_os = "linux", not(target_env = "uclibc")), windows))]
    #[test]
    fn git_operations_respect_live_protection_and_workspace_write_access() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path();
        let init = std::process::Command::new("git")
            .current_dir(workspace)
            .args(["init", "-q"])
            .output();
        if init
            .as_ref()
            .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
        {
            return;
        }
        assert!(init.unwrap().status.success());
        let secret = workspace.join("secret.txt");
        std::fs::write(&secret, "top-secret").unwrap();
        std::fs::write(workspace.join("visible.txt"), "hello\n").unwrap();
        let mut host = ToolHost::new(workspace, ToolSettings::default()).unwrap();
        host.protect(&secret).unwrap();
        let backend =
            BackendResolver::from_local_host(&WorkspaceLocation::local(workspace), Arc::new(host))
                .unwrap();
        let status = backend
            .workspace_file_op(WorkspaceFileOp::GitStatus, false, json!({}))
            .unwrap();
        let files = status["files"].as_array().unwrap();
        assert!(files.iter().any(|file| file["path"] == "visible.txt"));
        assert!(!files.iter().any(|file| file["path"] == "secret.txt"));
        assert!(status.get("index_token").is_none());
        let diff = |path: &str| {
            backend.workspace_file_op(
                WorkspaceFileOp::GitDiff,
                false,
                json!({"path":path,"group":"untracked"}),
            )
        };
        assert_eq!(
            diff("secret.txt").unwrap_err().data.unwrap()["code"],
            "harness_path_protected"
        );
        assert!(
            diff("visible.txt").unwrap()["patch"]
                .as_str()
                .unwrap()
                .contains("+hello")
        );
        assert!(!workspace.join(".git/index").exists());
        let writable_status = || {
            backend
                .workspace_file_op(WorkspaceFileOp::GitStatus, true, json!({}))
                .unwrap()
        };
        let token = writable_status()["index_token"].clone();
        assert!(token.is_string());
        let stage = |path: &str, writable| {
            backend.workspace_file_op(
                WorkspaceFileOp::GitWrite,
                writable,
                json!({"action":"stage","path":path,"index_token":token}),
            )
        };
        assert_eq!(
            stage("visible.txt", false).unwrap_err().data.unwrap()["code"],
            "git_read_only"
        );
        assert_eq!(
            stage("secret.txt", true).unwrap_err().data.unwrap()["code"],
            "git_invalid_path"
        );
        assert!(!workspace.join(".git/index").exists());
        stage("visible.txt", true).unwrap();
        for args in [
            &["add", "visible.txt", "secret.txt"][..],
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "-c",
                "commit.gpgSign=false",
                "commit",
                "-qm",
                "fixture",
            ],
        ] {
            assert!(
                std::process::Command::new("git")
                    .current_dir(workspace)
                    .args(args)
                    .status()
                    .unwrap()
                    .success()
            );
        }
        let review = |params| backend.workspace_file_op(WorkspaceFileOp::GitReview, false, params);
        let denied = review(json!({"action":"history","path":"secret.txt"})).unwrap_err();
        assert_eq!(denied.data.unwrap()["code"], "harness_path_protected");
        let history = review(json!({"action":"history"})).unwrap();
        let target = json!({"commit":history["commits"][0]["id"]});
        let changes = review(json!({"action":"changes","target":target})).unwrap();
        assert_eq!(changes["files"].as_array().unwrap().len(), 1);
        assert_eq!(changes["files"][0]["path"], "visible.txt");
        let denied = review(json!({"action":"changes","target":target,
            "file":{"path":"secret.txt","range":changes["range"]}}))
        .unwrap_err();
        assert_eq!(denied.data.unwrap()["code"], "harness_path_protected");
        // The old name is protected, even though it no longer exists on disk.
        let rename = |from: &str, to: &str| {
            assert!(
                std::process::Command::new("git")
                    .current_dir(workspace)
                    .args(["mv", from, to])
                    .status()
                    .unwrap()
                    .success()
            );
        };
        rename("secret.txt", "renamed.txt");
        let denied = backend
            .workspace_file_op(
                WorkspaceFileOp::GitDiff,
                false,
                json!({"path":"renamed.txt","group":"staged"}),
            )
            .unwrap_err();
        assert_eq!(denied.data.unwrap()["code"], "git_invalid_path");
        rename("renamed.txt", "secret.txt");
        std::fs::write(&secret, "changed").unwrap();
        assert!(
            std::process::Command::new("git")
                .current_dir(workspace)
                .args(["add", "secret.txt"])
                .status()
                .unwrap()
                .success()
        );
        assert!(writable_status().get("index_token").is_none());
        let token = pa_plugin_protocol::git_read::status(workspace)
            .unwrap()
            .index_token
            .unwrap();
        let err = backend
            .workspace_file_op(
                WorkspaceFileOp::GitWrite,
                true,
                json!({"action":"commit","message":"hidden","index_token":token}),
            )
            .unwrap_err();
        assert_eq!(err.data.unwrap()["code"], "git_invalid_path");
    }

    #[test]
    fn resolver_fails_closed_for_ssh_in_phase_1() {
        let ssh = WorkspaceLocation::ssh("dev-box", "/srv/repo").unwrap();
        let err = match BackendResolver::open(&ssh, ToolSettings::default()) {
            Ok(_) => panic!("ssh backend must fail closed in phase 1"),
            Err(err) => err,
        };
        assert_eq!(err.code(), "unsupported_workspace_backend");
        assert!(matches!(
            err,
            BackendResolveError::UnsupportedBackend { backend: "ssh" }
        ));
    }

    #[cfg(any(all(target_os = "linux", not(target_env = "uclibc")), windows))]
    #[test]
    fn local_backend_resolves_and_enforces_workspace_file_ops_and_protection() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path().join("ws");
        std::fs::create_dir(&workspace).unwrap();
        let secret = workspace.join("secret.txt");
        std::fs::write(&secret, "top-secret").unwrap();

        let location = WorkspaceLocation::local(&workspace);
        let resolved = BackendResolver::open(&location, ToolSettings::default()).unwrap();
        assert!(resolved.location().is_local());
        assert_eq!(resolved.location().wire_location(), "local");
        assert_eq!(resolved.context_info()["location"], "local");
        assert!(resolved.capabilities().fs);
        assert!(resolved.capabilities().exec);
        assert!(resolved.capabilities().shell);
        assert!(!resolved.definitions().is_empty());
        assert!(resolved.local_tool_host().is_some());

        // Exercise operator file ops through the WorkspaceBackend trait.
        let mut host = ToolHost::new(&workspace, ToolSettings::default()).unwrap();
        host.protect(&secret).unwrap();
        let backend = BackendResolver::from_local_host(&location, Arc::new(host)).unwrap();

        backend
            .workspace_file_op(WorkspaceFileOp::Mkdir, true, json!({"path": "sub"}))
            .unwrap();
        backend
            .workspace_file_op(
                WorkspaceFileOp::Write,
                true,
                json!({"path": "sub/hello.txt", "content": "hi", "create": true}),
            )
            .unwrap();
        let read = backend
            .workspace_file_op(
                WorkspaceFileOp::Read,
                true,
                json!({"path": "sub/hello.txt"}),
            )
            .unwrap();
        assert_eq!(read["content"], "hi");

        let listed = backend
            .workspace_file_op(WorkspaceFileOp::List, true, json!({}))
            .unwrap();
        let names: Vec<&str> = listed["entries"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|e| e["name"].as_str())
            .collect();
        assert!(names.contains(&"sub"));
        assert!(!names.contains(&"secret.txt"));

        // Protected file must fail closed on read.
        assert!(
            backend
                .workspace_file_op(WorkspaceFileOp::Read, true, json!({"path": "secret.txt"}))
                .is_err()
        );
        // Local workspaces expose an interactive PTY terminal (open/resize/close).
        let opened = backend
            .workspace_terminal_op(WorkspaceTerminalOp::Open, json!({"cols": 80, "rows": 24}))
            .unwrap();
        let shell_id = opened["shell_id"].as_str().unwrap().to_owned();
        let resized = backend
            .workspace_terminal_op(
                WorkspaceTerminalOp::Resize,
                json!({"shell_id": shell_id, "cols": 96, "rows": 30}),
            )
            .unwrap();
        assert_eq!(resized["cols"], 96);
        let closed = backend
            .workspace_terminal_op(WorkspaceTerminalOp::Close, json!({"shell_id": shell_id}))
            .unwrap();
        assert_eq!(closed["closed"], true);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn plugin_workspace_backend_routes_file_ops_and_rejects_open_external() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().unwrap();
        let data_dir = temp.path().join("data");
        let plugins_dir = temp.path().join("plugins");
        let ssh_dir = plugins_dir.join("ssh");
        std::fs::create_dir_all(&ssh_dir).unwrap();

        // Minimal mock workspace plugin speaking workspace.handshake + fs.* over stdio.
        let script = ssh_dir.join("mock-ssh.py");
        std::fs::write(
            &script,
            r#"#!/usr/bin/env python3
import base64, hashlib, json, sys

for raw in sys.stdin:
    line = raw.strip()
    if not line:
        continue
    msg = json.loads(line)
    if msg.get("type") == "plugin.bootstrap":
        print(json.dumps({"type": "plugin.ready", "id": "ssh", "protocol": {"major": 1, "minor": 0}}), flush=True)
        continue
    rid = msg["id"]
    m = msg["method"]
    p = msg.get("params", {})
    if m == "workspace.handshake":
        res = {"protocol": {"major": 1, "minor": 0}, "backend_id": "ssh", "plugin_version": "0.1.0", "capabilities": ["fs", "search"]}
    elif m == "git.status":
        assert p["connection_id"] == "dev-box" and p["remote_root"] == "/srv/app"
        res = {"branch": "remote-branch", "files": [], "truncated": False, "index_token": "remote"}
    elif m == "git.diff" and p["params"].get("path") == "main.rs":
        assert p["params"]["group"] == "unstaged"
        res = {**p["params"], "binary": False, "patch": "+remote", "truncated": False}
    elif m == "fs.list":
        res = {
            "path": "",
            "entries": [{"name": "main.rs", "path": "main.rs", "kind": "file", "bytes": 12, "symlink": False}],
            "offset": 0, "next_offset": 1, "truncated": False, "total_seen": 1,
        }
    elif m == "fs.read":
        inner = p["params"]
        if inner.get("encoding") == "base64":
            data = b"\x89PNG\r\n\x1a\n1234"
            res = {
                "path": inner["path"], "bytes": len(data), "offset": 0, "chunk_bytes": len(data),
                "next_offset": len(data), "has_more": False, "sha256": hashlib.sha256(data).hexdigest(),
                "encoding": "base64", "content": base64.b64encode(data).decode(), "binary": True,
                "truncated": False, "symlink": False, "in_git": False,
            }
        else:
            txt = "fn main() {}\n"
            res = {
                "path": inner["path"], "bytes": len(txt), "offset": 0, "chunk_bytes": len(txt),
                "next_offset": len(txt), "has_more": False, "sha256": hashlib.sha256(txt.encode()).hexdigest(),
                "encoding": "utf8", "content": txt, "binary": False,
                "truncated": False, "symlink": False, "in_git": False,
            }
    elif m == "fs.write":
        inner = p["params"]
        raw_b = inner["content"].encode()
        res = {"path": inner["path"], "bytes": len(raw_b), "sha256": hashlib.sha256(raw_b).hexdigest(), "created": inner.get("create", False), "effect": "applied"}
    elif m == "fs.mkdir":
        inner = p["params"]
        res = {"path": inner["path"], "created": True, "effect": "applied"}
    else:
        print(json.dumps({"jsonrpc": "2.0", "id": rid, "error": {"code": -32601, "message": "not found"}}), flush=True)
        continue
    print(json.dumps({"jsonrpc": "2.0", "id": rid, "result": res}), flush=True)
"#,
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(
            ssh_dir.join("plugin.json"),
            json!({
                "id": "ssh",
                "name": "ssh",
                "title": "Mock SSH",
                "version": "0.1.0",
                "kind": "workspace",
                "lifecycle": "daemon",
                "autostart": false,
                "restart_policy": "never",
                "description": "mock ssh workspace backend",
                "platform": ["linux"],
                "command": "mock-ssh.py",
                "args": [],
                "env_allowlist": ["PATH"],
                "capabilities": ["workspace.handshake", "fs.list", "fs.read", "fs.write", "fs.mkdir"],
                "provides": {
                    "display_aware": false,
                    "media_types": [],
                    "tools": [],
                    "providers": [],
                    "workspace": {
                        "id": "ssh",
                        "protocol_version": 1,
                        "capabilities": ["fs", "search"]
                    }
                }
            })
            .to_string(),
        )
        .unwrap();

        let registry = Arc::new(crate::plugin_registry::PluginRegistry::new(data_dir));
        let warnings = registry.ensure_preset_plugins(Some(&plugins_dir));
        assert!(
            warnings.is_empty(),
            "unexpected preset warnings: {warnings:?}"
        );
        let supervisor = PluginSupervisor::new(registry);

        let loc = WorkspaceLocation::ssh("dev-box", "/srv/app").unwrap();
        let backend =
            BackendResolver::resolve_with_plugins(&loc, ToolSettings::default(), &supervisor)
                .await
                .unwrap();
        assert_eq!(backend.context_info()["supported"], true);

        // Execute through spawn_blocking exactly like Core RPC and runtime image submission.
        let git = Arc::clone(&backend);
        tokio::task::spawn_blocking(move || {
            let status = git
                .workspace_file_op(WorkspaceFileOp::GitStatus, false, json!({}))
                .unwrap();
            assert_eq!(status["branch"], "remote-branch");
            assert!(status.get("index_token").is_none());
            let writable = git
                .workspace_file_op(WorkspaceFileOp::GitStatus, true, json!({}))
                .unwrap();
            assert_eq!(writable["index_token"], "remote");
            let err = git
                .workspace_file_op(
                    WorkspaceFileOp::GitWrite,
                    true,
                    json!({"action":"stage","path":"main.rs","index_token":"remote"}),
                )
                .unwrap_err();
            assert_eq!(err.data.unwrap()["code"], "remote_git_unsupported");
            assert_eq!(
                git.workspace_file_op(WorkspaceFileOp::GitWrite, false, json!({}))
                    .unwrap_err()
                    .data
                    .unwrap()["code"],
                "git_read_only"
            );
            let diff = |path: &str| {
                git.workspace_file_op(
                    WorkspaceFileOp::GitDiff,
                    false,
                    json!({"path":path,"group":"unstaged"}),
                )
            };
            assert_eq!(diff("main.rs").unwrap()["patch"], "+remote");
            // Older helpers return method not found. File RPCs must remain available.
            assert_eq!(
                diff("legacy.rs").unwrap_err().data.unwrap()["code"],
                "remote_git_unsupported"
            );
        })
        .await
        .unwrap();
        let b1 = Arc::clone(&backend);
        let listed = tokio::task::spawn_blocking(move || {
            b1.workspace_file_op(WorkspaceFileOp::List, true, json!({}))
        })
        .await
        .unwrap()
        .unwrap();
        assert_eq!(listed["entries"][0]["name"], "main.rs");
        assert_eq!(listed["entries"][0]["extension"], "code");
        assert_eq!(listed["entries"][0]["media_kind"], "text");

        let b2 = Arc::clone(&backend);
        let read = tokio::task::spawn_blocking(move || {
            b2.workspace_file_op(WorkspaceFileOp::Read, true, json!({"path": "main.rs"}))
        })
        .await
        .unwrap()
        .unwrap();
        assert_eq!(read["content"], "fn main() {}\n");
        assert_eq!(read["writable"], true);

        let b3 = Arc::clone(&backend);
        let open_ext_err = tokio::task::spawn_blocking(move || {
            b3.workspace_file_op(
                WorkspaceFileOp::OpenExternal,
                true,
                json!({"path": "main.rs"}),
            )
        })
        .await
        .unwrap()
        .unwrap_err();
        assert_eq!(
            open_ext_err.data.unwrap()["code"],
            "remote_open_external_unsupported"
        );

        let b4 = Arc::clone(&backend);
        let img = tokio::task::spawn_blocking(move || {
            b4.read_image_source(&ImageSource {
                path: "logo.png".into(),
            })
        })
        .await
        .unwrap()
        .unwrap();
        assert_eq!(img, b"\x89PNG\r\n\x1a\n1234");

        let b5 = Arc::clone(&backend);
        let written = tokio::task::spawn_blocking(move || {
            b5.workspace_file_op(
                WorkspaceFileOp::Write,
                true,
                json!({"path": "new.txt", "content": "ok", "create": true}),
            )
        })
        .await
        .unwrap()
        .unwrap();
        assert_eq!(written["created"], true);
        assert_eq!(written["effect"], "applied");

        let b6 = Arc::clone(&backend);
        let mk = tokio::task::spawn_blocking(move || {
            b6.workspace_file_op(WorkspaceFileOp::Mkdir, true, json!({"path": "sub"}))
        })
        .await
        .unwrap()
        .unwrap();
        assert_eq!(mk["created"], true);

        supervisor.shutdown().await;
    }

    #[tokio::test]
    async fn phase7_zero_legacy_ssh_tools_and_preset_ssh_failure_isolation() {
        let temp = tempfile::tempdir().unwrap();
        let data_dir = temp.path().join("data");
        let plugins_dir = temp.path().join("plugins");
        let broken_ssh = plugins_dir.join("ssh");
        let local_ws = temp.path().join("local-ws");
        std::fs::create_dir_all(&broken_ssh).unwrap();
        std::fs::create_dir_all(&local_ws).unwrap();
        std::fs::write(local_ws.join("hello.txt"), "local-ok").unwrap();

        // Preset SSH plugin has a missing binary: seeding must stay non-fatal,
        // local workspaces must work unaffected, and SSH must fail closed.
        std::fs::write(
            broken_ssh.join("plugin.json"),
            json!({
                "id": "ssh",
                "name": "ssh",
                "title": "Broken SSH",
                "version": "0.1.0",
                "kind": "workspace",
                "lifecycle": "daemon",
                "autostart": false,
                "restart_policy": "never",
                "description": "broken preset",
                "platform": ["linux"],
                "command": "missing-pa-workspace-ssh",
                "args": [],
                "env_allowlist": ["PATH"],
                "capabilities": ["workspace.handshake"],
                "provides": {
                    "display_aware": false,
                    "media_types": [],
                    "tools": [],
                    "providers": [],
                    "workspace": {
                        "id": "ssh",
                        "protocol_version": 1,
                        "capabilities": ["fs"]
                    }
                }
            })
            .to_string(),
        )
        .unwrap();

        let registry = Arc::new(crate::plugin_registry::PluginRegistry::new(data_dir));
        let _ = registry.ensure_preset_plugins(Some(&plugins_dir));
        let supervisor = PluginSupervisor::new(registry);

        // Local workspace resolves with zero dependency on broken SSH plugin.
        let local_loc = WorkspaceLocation::local(&local_ws);
        let local_backend =
            BackendResolver::resolve_with_plugins(&local_loc, ToolSettings::default(), &supervisor)
                .await
                .unwrap();
        let read = local_backend
            .workspace_file_op(WorkspaceFileOp::Read, true, json!({"path": "hello.txt"}))
            .unwrap();
        assert_eq!(read["content"], "local-ok");

        // ADR-094 #2: zero legacy ssh_* or root_* model tools remain.
        for def in local_backend.definitions() {
            let name = def["name"].as_str().unwrap_or_default();
            assert!(
                !name.starts_with("ssh_") && !name.starts_with("root_"),
                "legacy tool must not exist: {name}"
            );
        }

        // Broken SSH plugin fails closed for SSH locations without affecting local.
        let ssh_loc = WorkspaceLocation::ssh("dev-box", "/srv/app").unwrap();
        let err = match BackendResolver::resolve_with_plugins(
            &ssh_loc,
            ToolSettings::default(),
            &supervisor,
        )
        .await
        {
            Ok(_) => panic!("broken ssh plugin must fail closed"),
            Err(err) => err,
        };
        assert_eq!(err.code(), "workspace_plugin_unavailable");

        supervisor.shutdown().await;
    }

    #[test]
    fn local_backend_connection_state_tracks_missing_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("project");
        std::fs::create_dir(&ws).unwrap();
        let backend = LocalBackend::open(&ws, ToolSettings::default()).unwrap();
        assert_eq!(backend.connection_state(), "connected");
        std::fs::remove_dir(&ws).unwrap();
        assert_eq!(backend.connection_state(), "disconnected");
    }

    #[test]
    fn remote_disconnect_error_classification_ignores_command_timeout() {
        let disconnected = RpcError::new(crate::wire::NOT_READY, "dropped")
            .with_data(json!({ "code": "remote_disconnected", "state": "disconnected" }));
        assert!(is_remote_disconnect_error(&disconnected));

        let plugin_down = RpcError::new(crate::wire::NOT_READY, "plugin exited")
            .with_data(json!({ "code": "plugin_disconnected" }));
        assert!(is_remote_disconnect_error(&plugin_down));

        let bare_not_ready = RpcError::new(crate::wire::NOT_READY, "unclassified timeout");
        assert!(!is_remote_disconnect_error(&bare_not_ready));

        let cmd_timeout = RpcError::new(crate::wire::NOT_READY, "command timed out")
            .with_data(json!({ "code": "timeout" }));
        assert!(!is_remote_disconnect_error(&cmd_timeout));

        let not_found = RpcError::new(crate::wire::NOT_FOUND, "missing file");
        assert!(!is_remote_disconnect_error(&not_found));
    }

    fn disconnected_backend(tmp: &tempfile::TempDir) -> PluginWorkspaceBackend {
        let registry = Arc::new(crate::plugin_registry::PluginRegistry::new(
            tmp.path().join("data"),
        ));
        PluginWorkspaceBackend::new(
            WorkspaceLocation::ssh("dev-box", "/srv/app").unwrap(),
            "ssh".into(),
            HandshakeResult {
                protocol: pa_plugin_protocol::workspace::protocol_version(),
                backend_id: "ssh".into(),
                plugin_version: "0.2.9".into(),
                capabilities: Vec::new(),
            },
            PluginSupervisor::new(registry),
            &ToolSettings::default(),
        )
    }

    #[tokio::test]
    async fn initial_open_is_pending_before_first_yield_and_failed_open_unblocks_chat() {
        let tmp = tempfile::tempdir().unwrap();
        let backend = Arc::new(disconnected_backend(&tmp).with_ssh_target(SshTarget {
            connection_id: "dev-box".into(),
            host: "example.invalid".into(),
            port: 22,
            username: "fixture".into(),
            remote_root: "/srv/app".into(),
            auth: SshAuthRef::KeyFile {
                path: "unused".into(),
                passphrase_env: None,
            },
            timeout_ms: None,
        }));
        assert!(backend.pending_open().is_none());
        // No SSH plugin is installed. The background open will fail locally.
        backend.spawn_background_ssh_open(None, None);
        let mut pending = backend.pending_open().unwrap();
        assert!(futures_util::poll!(&mut pending).is_pending());
        tokio::time::timeout(Duration::from_secs(2), pending)
            .await
            .unwrap();
        assert_eq!(backend.connection_state(), "disconnected");
        assert!(backend.pending_open().is_none());
        assert!(!backend.capabilities().fs);
    }

    pub(crate) fn pending_ssh_fixture(
        tmp: &tempfile::TempDir,
    ) -> (
        Arc<PluginWorkspaceBackend>,
        tokio::sync::OwnedMutexGuard<()>,
    ) {
        let backend = Arc::new(disconnected_backend(tmp));
        let guard = Arc::clone(&backend.ssh_open_lock).try_lock_owned().unwrap();
        backend.set_connection_state(RemoteConnectionState::Connecting);
        (backend, guard)
    }

    #[tokio::test]
    async fn remote_prefix_tracks_open_capabilities_but_not_plugin_build() {
        let tmp = tempfile::tempdir().unwrap();
        let (backend, guard) = pending_ssh_fixture(&tmp);
        let mut pending = backend.pending_open().unwrap();
        assert!(futures_util::poll!(&mut pending).is_pending());
        let offline = backend.context_info();
        backend.apply_ssh_open_outcome(Some(vec!["fs".into()]));
        drop(guard);
        pending.await;
        assert!(backend.pending_open().is_none());
        let online = backend.context_info();
        let tools = backend.definitions();
        assert_ne!(offline, online);
        assert!(tools.iter().any(|t| t["function"]["name"] == "file.read"));
        assert!(
            !tools
                .iter()
                .any(|t| t["function"]["name"] == "command.execute")
        );
        backend.handshake.write().unwrap().plugin_version = "0.3.0".into();
        assert_eq!(backend.handshake_snapshot().plugin_version, "0.3.0");
        assert_eq!(backend.context_info(), online);
        assert_eq!(backend.definitions(), tools);
    }

    #[tokio::test]
    async fn remote_diagnostic_tracks_mismatch_and_clears_on_ready() {
        let tmp = tempfile::tempdir().unwrap();
        let backend = disconnected_backend(&tmp);
        assert_eq!(backend.remote_diagnostic(), None);
        let prepare = |name| {
            backend.prepare_remote_tool(
                uuid::Uuid::new_v4(),
                name,
                json!({}),
                crate::permission::PermissionMode::WorkspaceWrite,
                None,
            )
        };
        assert_eq!(
            prepare("file.list").await.err().unwrap().code,
            "remote_disconnected"
        );
        assert!(prepare(crate::tools::SYSTEM_TIME_TOOL).await.is_ok());
        backend.set_connection_state(RemoteConnectionState::Connecting);
        assert_eq!(
            prepare("file.list").await.err().unwrap().code,
            "remote_connecting"
        );

        backend.set_remote_diagnostic(Some((
            RemoteWorkspaceState::HelperVersionMismatch,
            Some("installed pa-helper versions [\"0.2.6\"] do not match expected 0.2.9".into()),
        )));
        backend.apply_ssh_open_outcome(None);
        assert_eq!(backend.connection_state(), "disconnected");
        assert_eq!(
            prepare("file.list").await.err().unwrap().code,
            "remote_helper_version_mismatch"
        );
        assert_eq!(
            backend.remote_diagnostic(),
            Some((
                RemoteWorkspaceState::HelperVersionMismatch,
                Some("installed pa-helper versions [\"0.2.6\"] do not match expected 0.2.9".into()),
            ))
        );

        backend.apply_ssh_open_outcome(Some(vec!["fs".into()]));
        assert_eq!(backend.connection_state(), "connected");
        assert!(prepare("file.list").await.is_ok());
        assert_eq!(backend.remote_unavailability(), None);
        assert_eq!(backend.remote_diagnostic(), None);
    }
}
