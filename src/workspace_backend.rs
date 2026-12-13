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
    sync::Arc,
};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use pa_plugin_protocol::workspace::HandshakeResult;

use crate::{
    images::ImageSource,
    plugin_supervisor::PluginSupervisor,
    tools::{ToolError, ToolHost, ToolSettings},
    wire::RpcError,
};

const MAX_PATH_BYTES: usize = 4096;
const MAX_CONNECTION_ID_BYTES: usize = 128;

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
            Self::Local { root } => root.file_name().and_then(|s| s.to_str()).unwrap_or("/"),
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
            shell: false,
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
    Write,
    Mkdir,
    OpenExternal,
}

impl WorkspaceFileOp {
    pub fn from_rpc_method(method: &str) -> Option<Self> {
        match method {
            "workspace.files.list" => Some(Self::List),
            "workspace.files.read" => Some(Self::Read),
            "workspace.files.write" => Some(Self::Write),
            "workspace.files.mkdir" => Some(Self::Mkdir),
            "workspace.files.open_external" => Some(Self::OpenExternal),
            _ => None,
        }
    }

    /// Opening a file in a native application can execute handlers (macros/scripts),
    /// so it takes the same workspace-write lease as an actual file mutation.
    pub fn requires_write_lease(self) -> bool {
        matches!(self, Self::Write | Self::Mkdir | Self::OpenExternal)
    }
}

/// Execution backend boundary for a workspace.
///
/// Local workspaces implement this via [`LocalBackend`] wrapping `ToolHost`;
/// remote workspace plugins will supply their own implementation in later phases.
pub trait WorkspaceBackend: Send + Sync {
    fn location(&self) -> &WorkspaceLocation;
    fn capabilities(&self) -> WorkspaceCapabilities;
    fn context_info(&self) -> Value;
    fn definitions(&self) -> Vec<Value>;
    fn executor_info(&self) -> Vec<Value>;
    fn read_image_source(&self, source: &ImageSource) -> Result<Vec<u8>, ToolError>;
    fn workspace_file_op(
        &self,
        op: WorkspaceFileOp,
        writable: bool,
        params: Value,
    ) -> Result<Value, RpcError>;

    /// Explicit opt-in bridge for local-only subsystems (local `ToolHost`
    /// command execution, host credential protection, local `AGENTS.md`/skills).
    fn local_tool_host(&self) -> Option<&Arc<ToolHost>> {
        None
    }
}

/// Local workspace backend backed directly by `ToolHost`.
pub struct LocalBackend {
    location: WorkspaceLocation,
    tools: Arc<ToolHost>,
}

impl LocalBackend {
    pub fn new(tools: Arc<ToolHost>) -> Self {
        let location = tools.location();
        Self { location, tools }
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
        #[cfg(not(all(target_os = "linux", not(target_env = "uclibc"))))]
        {
            let _ = (op, writable, params);
            return Err(RpcError::new(
                crate::wire::NOT_READY,
                "workspace files are unavailable on this platform",
            ));
        }
        #[cfg(all(target_os = "linux", not(target_env = "uclibc")))]
        {
            let root = self.tools.workspace_root();
            let checker = self.tools.snapshot_protected_paths();
            let check = |p: &Path| match &checker {
                Ok(f) => Ok(f(p)),
                Err(e) => Err(e.code.to_owned()),
            };
            match op {
                WorkspaceFileOp::List => crate::workspace_files::list(root, params, check),
                WorkspaceFileOp::Read => {
                    crate::workspace_files::read(root, writable, params, check)
                }
                WorkspaceFileOp::OpenExternal => {
                    crate::workspace_files::open_external(root, params, check)
                }
                WorkspaceFileOp::Mkdir => crate::workspace_files::mkdir(root, params, check),
                WorkspaceFileOp::Write => crate::workspace_files::write(root, params, check),
            }
        }
    }

    fn local_tool_host(&self) -> Option<&Arc<ToolHost>> {
        Some(&self.tools)
    }
}

/// Remote workspace backend routed to an enabled `kind = "workspace"` plugin.
///
/// Phase 2 wires plugin discovery, handshake verification, capability projection,
/// and failure isolation; concrete remote file/command RPC operations arrive in
/// Phases 4 and 5, so mutation/read calls fail closed here.
pub struct PluginWorkspaceBackend {
    location: WorkspaceLocation,
    plugin_id: String,
    handshake: HandshakeResult,
    supervisor: Arc<PluginSupervisor>,
}

impl PluginWorkspaceBackend {
    pub fn new(
        location: WorkspaceLocation,
        plugin_id: String,
        handshake: HandshakeResult,
        supervisor: Arc<PluginSupervisor>,
    ) -> Self {
        Self {
            location,
            plugin_id,
            handshake,
            supervisor,
        }
    }

    pub fn plugin_id(&self) -> &str {
        &self.plugin_id
    }

    pub fn handshake(&self) -> &HandshakeResult {
        &self.handshake
    }

    pub fn supervisor(&self) -> &Arc<PluginSupervisor> {
        &self.supervisor
    }
}

impl WorkspaceBackend for PluginWorkspaceBackend {
    fn location(&self) -> &WorkspaceLocation {
        &self.location
    }

    fn capabilities(&self) -> WorkspaceCapabilities {
        WorkspaceCapabilities::from_handshake(&self.handshake)
    }

    fn context_info(&self) -> Value {
        serde_json::json!({
            "workspace_root": self.location.display_path(),
            "display": self.location.display_path(),
            "location": self.location.wire_location(),
            "backend": self.handshake.backend_id,
            "plugin_id": self.plugin_id,
            "plugin_version": self.handshake.plugin_version,
            "protocol": format!("{}.{}", self.handshake.protocol.major, self.handshake.protocol.minor),
            "supported": false,
            "capabilities": self.handshake.capabilities,
        })
    }

    fn definitions(&self) -> Vec<Value> {
        Vec::new()
    }

    fn executor_info(&self) -> Vec<Value> {
        Vec::new()
    }

    fn read_image_source(&self, _source: &ImageSource) -> Result<Vec<u8>, ToolError> {
        Err(ToolError::new("remote_workspace_not_ready", false))
    }

    fn workspace_file_op(
        &self,
        _op: WorkspaceFileOp,
        _writable: bool,
        _params: Value,
    ) -> Result<Value, RpcError> {
        Err(RpcError::new(
            crate::wire::NOT_READY,
            "remote workspace file operations are not yet enabled",
        ))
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
                )))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn workspace_location_validates_local_and_ssh_variants() {
        let local = WorkspaceLocation::local("/home/user/project");
        assert!(local.validate().is_ok());
        assert_eq!(local.wire_location(), "local");
        assert_eq!(local.backend_kind(), "local");
        assert!(local.is_local());
        assert!(!local.is_remote());
        assert_eq!(local.local_root(), Some(Path::new("/home/user/project")));
        assert_eq!(local.display_name(), "project");
        assert_eq!(WorkspaceLocation::local("/").display_name(), "/");

        assert_eq!(
            WorkspaceLocation::local("").validate(),
            Err(WorkspaceLocationError::EmptyLocalRoot)
        );
        assert_eq!(
            WorkspaceLocation::local("relative/path").validate(),
            Err(WorkspaceLocationError::RelativeLocalRoot)
        );
        assert_eq!(
            WorkspaceLocation::local("/tmp/../etc").validate(),
            Err(WorkspaceLocationError::ParentTraversal)
        );
        assert_eq!(
            WorkspaceLocation::local("/tmp/bad\nname").validate(),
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
        assert!(WorkspaceFileOp::Write.requires_write_lease());
        assert!(WorkspaceFileOp::Mkdir.requires_write_lease());
        assert!(WorkspaceFileOp::OpenExternal.requires_write_lease());
        assert_eq!(WorkspaceFileOp::from_rpc_method("workspace.get"), None);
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

    #[cfg(all(target_os = "linux", not(target_env = "uclibc")))]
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
        assert!(!resolved.capabilities().shell);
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
    }
}
