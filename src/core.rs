//! Single core business dispatcher. No network listener or ingress authentication.
use crate::{
    clients::ClientRegistry,
    harness_settings::{
        EditableSettings, HarnessReadOnly, HarnessSettings, HarnessSettingsFile, HarnessSource,
        HarnessStartup, SETTINGS_FILE, SETTINGS_VERSION, overridden_sections, same_tools, schema,
    },
    image_uploads,
    provider_settings::{CatalogSource, ProviderSettings},
    providers::catalog::ProviderCatalog,
    providers::chat::{ChatClient, ProviderConfig},
    runtime::{ActiveRunRegistry, RuntimeService, RuntimeSettings, StopMode, TeamCoordinator},
    storage::{Storage, team_observation},
    tools::{ToolHost, ToolSettings},
    wire::{self, RpcError},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::{
    Arc, Mutex, OnceLock, Weak,
    atomic::{AtomicBool, Ordering},
};
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

pub struct Core {
    clients: Arc<Mutex<ClientRegistry>>,
    storage: Arc<Mutex<Storage>>,
    initialized: AtomicBool,
    stopping: Arc<AtomicBool>,
    events: broadcast::Sender<Value>,
    // Client-private events must never enter the session-wide fan-out channel.
    client_events: broadcast::Sender<wire::CoreEvent>,
    history_access: Arc<crate::history_access::HistoryAccess>,
    // Compatibility startup baselines for directly hosted ingress (not overlays).
    team_enabled_by_default: bool,
    blackboard_enabled_by_default: bool,
    team_runs: Arc<ActiveRunRegistry>,
    team_recovery_ok: AtomicBool,
    readiness_gate: Mutex<()>,
    completion_read_ready: AtomicBool,
    team_dispatch_ready: AtomicBool,
    team_coordinator: OnceLock<Arc<TeamCoordinator>>,
    process_epoch: String,
    runtime: OnceLock<Arc<RuntimeService>>,
    exports: OnceLock<Arc<crate::exports::ExportService>>,
    /// Durable harness overlay plus the exact ToolSettings used to build the
    /// live ToolHost. save/reset are serialized by §harness_write§.
    harness: OnceLock<HarnessState>,
    /// Startup-only ingress description for the read-only info RPC.
    ingress: OnceLock<IngressInfo>,
    /// Durable ingress overlay owner and startup source; never hot-applied.
    ingress_settings: OnceLock<IngressState>,
    /// Startup-effective single workspace plus its durable overlay owner.
    workspace: OnceLock<WorkspaceState>,
    /// Host-reported ingress lifecycle; metadata is never supplied by the WebUI.
    plugins: OnceLock<PluginStatusState>,
    /// Local manifest-driven plugin registry and per-plugin config owner.
    plugin_registry: OnceLock<Arc<crate::plugin_registry::PluginRegistry>>,
    /// Optional in-process multi-plugin supervisor for non-builtin plugins.
    plugin_supervisor: OnceLock<Arc<crate::plugin_supervisor::PluginSupervisor>>,
    mcp_manager: OnceLock<Arc<crate::mcp::McpManager>>,
    harness_write: tokio::sync::Mutex<()>,
}

struct MemberSuccessFinalization {
    output: String,
    finish_reason: String,
    usage: Option<Value>,
    progress: Option<crate::team::MemberRunProgress>,
}

struct MemberFailureFinalization {
    kind: String,
    code: String,
    http_status: Option<u16>,
    progress: Option<crate::team::MemberRunProgress>,
}

struct WorkspaceState {
    owner: crate::workspace_settings::WorkspaceSettings,
    current: String,
}

struct PluginStatusState {
    name: String,
    snapshot: Mutex<PluginSnapshot>,
}

#[derive(Clone)]
struct PluginSnapshot {
    instance: Option<Uuid>,
    ready: Option<wire::PluginReady>,
    state: &'static str,
    restart_attempt: u32,
    /// Why the current non-running state was entered. Explicit restart and
    /// unexpected exit must stay distinguishable for status consumers.
    restart_reason: Option<&'static str>,
}

impl Default for PluginSnapshot {
    fn default() -> Self {
        Self {
            instance: None,
            ready: None,
            state: "starting",
            restart_attempt: 0,
            restart_reason: None,
        }
    }
}

struct IngressState {
    owner: crate::ingress_settings::IngressSettings,
    source: crate::ingress_settings::IngressSource,
    warning: Option<String>,
}

/// Sanitized startup ingress description. Argument and environment **values**
/// are never retained: only counts and names can reach the read-only API.
#[derive(Clone)]
pub struct IngressInfo {
    pub name: String,
    pub command: Option<std::path::PathBuf>,
    pub args_count: usize,
    pub cwd: Option<std::path::PathBuf>,
    pub env_allowlist: Vec<String>,
}

impl IngressInfo {
    fn value(&self) -> Value {
        json!({
            "name": self.name,
            "command": self.command.as_ref().map(|path| path.to_string_lossy().into_owned()),
            "args_count": self.args_count,
            "cwd": self.cwd.as_ref().map(|path| path.to_string_lossy().into_owned()),
            "env_allowlist": self.env_allowlist,
            "restart_required": true,
            "source": "config",
        })
    }
}

struct HarnessMutable {
    revision: u64,
    source: HarnessSource,
    effective_tools: ToolSettings,
    warning: Option<String>,
}

struct HarnessState {
    owner: HarnessSettings,
    base: EditableSettings,
    live_tools: ToolSettings,
    read_only: HarnessReadOnly,
    mutable: std::sync::RwLock<HarnessMutable>,
}

impl HarnessState {
    fn effective_tools(&self) -> ToolSettings {
        self.mutable
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .effective_tools
            .clone()
    }
}

fn harness_storage_error() -> RpcError {
    RpcError::new(
        wire::STORAGE_ERROR,
        "harness settings could not be persisted",
    )
}

/// A document that validates field-by-field but serializes over the 1 MiB
/// envelope bound is a caller error, not a storage failure.
fn harness_write_error(error: crate::harness_settings::SettingsError) -> RpcError {
    if error.kind() == "oversized" {
        RpcError::invalid_params("harness settings document exceeds the supported size")
            .with_data(json!({"section": "settings", "code": "oversized"}))
    } else {
        harness_storage_error()
    }
}

fn check_harness_revision(current: u64, expected: Option<u64>) -> Result<(), RpcError> {
    if let Some(expected) = expected
        && expected != current
    {
        return Err(
            RpcError::new(wire::CONFLICT, "harness settings revision mismatch").with_data(json!({
                "code": "settings_revision_mismatch",
                "current_revision": current,
            })),
        );
    }
    Ok(())
}

/// Log-only section names. Values, paths and prompt text are never formatted.
fn changed_harness_sections(
    before_runtime: &RuntimeSettings,
    before_prompts: &crate::prompts::PromptSettings,
    before_tools: &ToolSettings,
    next: &EditableSettings,
) -> String {
    let mut changed = Vec::new();
    if serde_json::to_value(before_runtime).ok() != serde_json::to_value(&next.runtime).ok() {
        changed.push("runtime");
    }
    if serde_json::to_value(before_prompts).ok() != serde_json::to_value(&next.prompts).ok() {
        changed.push("prompts");
    }
    if !same_tools(before_tools, &next.tools) {
        changed.push("tools");
    }
    if changed.is_empty() {
        "none".to_owned()
    } else {
        changed.join(",")
    }
}

pub(crate) async fn persist_harness_save(
    owner: &HarnessSettings,
    current: u64,
    expected_revision: Option<u64>,
    before: &EditableSettings,
    mut settings: EditableSettings,
) -> Result<(u64, EditableSettings, String), RpcError> {
    // Accept the former workspace field from older clients, but it can
    // no longer alter session creation policy or live Harness state.
    settings.runtime.team_enabled_by_default = false;
    settings.runtime.blackboard_enabled_by_default = true;
    check_harness_revision(current, expected_revision)?;
    settings.validate_rpc()?;
    let next = current
        .checked_add(1)
        .ok_or_else(|| RpcError::invalid_params("settings revision is exhausted"))?;
    let file = HarnessSettingsFile {
        version: SETTINGS_VERSION,
        revision: next,
        runtime: settings.runtime.clone(),
        prompts: settings.prompts.clone(),
        tools: settings.tools.clone(),
    };
    let changed =
        changed_harness_sections(&before.runtime, &before.prompts, &before.tools, &settings);
    let owner = owner.clone();
    tokio::task::spawn_blocking(move || owner.save(&file))
        .await
        .map_err(|_| harness_storage_error())?
        .map_err(harness_write_error)?;
    Ok((next, settings, changed))
}

pub(crate) async fn persist_harness_reset(
    owner: &HarnessSettings,
    current: u64,
    expected_revision: Option<u64>,
    before: &EditableSettings,
    base: &EditableSettings,
) -> Result<String, RpcError> {
    check_harness_revision(current, expected_revision)?;
    let owner = owner.clone();
    tokio::task::spawn_blocking(move || owner.reset())
        .await
        .map_err(|_| harness_storage_error())?
        .map_err(|_| harness_storage_error())?;
    Ok(changed_harness_sections(
        &before.runtime,
        &before.prompts,
        &before.tools,
        base,
    ))
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn render_harness_view(
    base: &EditableSettings,
    live_tools: &ToolSettings,
    read_only: &HarnessReadOnly,
    revision: u64,
    source: HarnessSource,
    runtime: RuntimeSettings,
    prompts: crate::prompts::PromptSettings,
    effective_tools: &ToolSettings,
    warning: Option<&str>,
    saved: bool,
) -> Value {
    let restart = !same_tools(effective_tools, live_tools);
    let mut warnings = Vec::new();
    if let Some(warning) = warning {
        warnings.push(warning.to_owned());
    }
    if restart {
        warnings.push("tools_restart_pending".to_owned());
    }
    let current = EditableSettings {
        runtime,
        prompts,
        tools: effective_tools.clone(),
    };
    let overridden = overridden_sections(base, &current);
    let mut value = json!({
        "source": source.as_str(),
        "file": SETTINGS_FILE,
        "revision": revision,
        "version": SETTINGS_VERSION,
        "baseline": {
            "runtime": base.runtime,
            "prompts": base.prompts,
            "tools": base.tools,
        },
        "effective": {
            "runtime": current.runtime,
            "prompts": current.prompts,
            "tools": current.tools,
        },
        "overridden": overridden,
        "active": {"tools": live_tools},
        "editable": ["runtime", "prompts", "tools"],
        "apply": {"runtime": "next_step", "prompts": "next_step", "tools": "restart_required"},
        "semantics": {
            "save": "full_replace",
            "reset": "restore_startup_baseline",
            "prompts_null": "builtin_default",
        },
        "schema": schema(),
        "builtin_prompt": crate::prompts::DEFAULT_SYSTEM_PROMPT,
        "prompt_capabilities": [
            "system_context_v1",
            "tool_schemas",
            "current_visible_tools",
        ],
        "defaults": {
            "runtime": RuntimeSettings::default(),
            "prompts": crate::prompts::PromptSettings::default(),
            "tools": ToolSettings::default(),
        },
        "restart_required": if restart { json!(["tools"]) } else { json!([]) },
        "read_only": read_only.to_value(),
        "warnings": warnings,
    });
    if saved {
        value["saved"] = json!(true);
    }
    value
}

#[cfg(any(target_os = "linux", windows))]
pub(crate) fn parse_harness_save_args(
    params: Value,
) -> Result<(EditableSettings, Option<u64>), RpcError> {
    let args = harness_save_args(params)?;
    Ok((args.settings, args.expected_revision))
}

pub(crate) fn render_ingress_settings_view(
    owner: &crate::ingress_settings::IngressSettings,
    current_info: Option<&IngressInfo>,
    startup_source: crate::ingress_settings::IngressSource,
    startup_warning: Option<&str>,
) -> Result<Value, RpcError> {
    use crate::ingress_settings::{IngressRevision, IngressSource};

    let (effective, source, revision_token, mut warnings) = match owner.load() {
        Ok(Some(file)) => (
            file.ingress,
            IngressSource::Settings,
            Some(IngressRevision::Effective(file.revision)),
            Vec::new(),
        ),
        Ok(None) => (
            owner.base().clone(),
            IngressSource::Config,
            Some(IngressRevision::Effective(0)),
            Vec::new(),
        ),
        Err(error) => (
            owner.base().clone(),
            IngressSource::Config,
            error
                .rejected_revision()
                .map(|rejected| IngressRevision::Rejected { rejected }),
            vec![error.warning_code()],
        ),
    };
    // Preserve existing response fields for clients that don't read revision_token.
    let (revision, rejected_revision) = match revision_token {
        Some(IngressRevision::Effective(revision)) => (revision, None),
        Some(IngressRevision::Rejected { rejected }) => (0, Some(rejected.to_string())),
        None => (0, None),
    };
    if let Some(warning) = startup_warning
        && !warnings.iter().any(|existing| existing == warning)
    {
        warnings.push(warning.to_owned());
    }
    let mut current = current_info.map(IngressInfo::value).unwrap_or(Value::Null);
    if !current.is_null() {
        current["source"] = json!(startup_source.as_str());
    }
    Ok(json!({
        "effective": serde_json::to_value(&effective)
            .map_err(|_| internal())?,
        "source": source.as_str(),
        "revision": revision,
        "rejected_revision": rejected_revision,
        "revision_token": revision_token,
        "restart_required": true,
        "warnings": warnings,
        "current": current,
    }))
}

fn ingress_revision_conflict(current: crate::ingress_settings::IngressRevision) -> RpcError {
    RpcError::new(wire::CONFLICT, "ingress settings revision mismatch").with_data(json!({
        "code": "ingress_settings_revision_mismatch",
        "current_revision": current.number(),
        "current_revision_token": current,
    }))
}

pub(crate) fn map_ingress_save_error(error: crate::ingress_settings::SaveError) -> RpcError {
    match error {
        crate::ingress_settings::SaveError::Invalid(error) => {
            RpcError::invalid_params("ingress settings are invalid").with_data(json!({
                "section": "ingress",
                "field": error.field(),
                "code": error.code(),
            }))
        }
        crate::ingress_settings::SaveError::Conflict(current) => ingress_revision_conflict(current),
        crate::ingress_settings::SaveError::File(_) => RpcError::new(
            wire::STORAGE_ERROR,
            "ingress settings could not be persisted",
        ),
    }
}

pub(crate) fn map_ingress_reset_error(error: crate::ingress_settings::ResetError) -> RpcError {
    match error {
        crate::ingress_settings::ResetError::Conflict(current) => {
            ingress_revision_conflict(current)
        }
        crate::ingress_settings::ResetError::File(_) => {
            RpcError::new(wire::STORAGE_ERROR, "ingress settings could not be reset")
        }
    }
}
impl Core {
    pub fn new(storage: Storage, max_clients: usize) -> Arc<Self> {
        Self::new_with_session_defaults(storage, max_clients, false, true)
    }

    #[doc(hidden)]
    pub fn new_with_session_defaults(
        storage: Storage,
        max_clients: usize,
        team_enabled_by_default: bool,
        blackboard_enabled_by_default: bool,
    ) -> Arc<Self> {
        let (events, _) = broadcast::channel(128);
        let (client_events, _) = broadcast::channel(128);
        let history_access = Arc::new(crate::history_access::HistoryAccess::new(
            client_events.clone(),
        ));
        let team_runs = ActiveRunRegistry::new();
        team_runs.install_workspace(storage.workspace_gate());
        Arc::new(Self {
            clients: Arc::new(Mutex::new(ClientRegistry::new(max_clients))),
            storage: Arc::new(Mutex::new(storage)),
            initialized: AtomicBool::new(false),
            stopping: Arc::new(AtomicBool::new(false)),
            events,
            client_events,
            history_access,
            team_enabled_by_default,
            blackboard_enabled_by_default,
            team_runs,
            team_recovery_ok: AtomicBool::new(false),
            readiness_gate: Mutex::new(()),
            completion_read_ready: AtomicBool::new(false),
            team_dispatch_ready: AtomicBool::new(false),
            team_coordinator: OnceLock::new(),
            process_epoch: Uuid::new_v4().to_string(),
            runtime: OnceLock::new(),
            exports: OnceLock::new(),
            harness: OnceLock::new(),
            ingress: OnceLock::new(),
            ingress_settings: OnceLock::new(),
            workspace: OnceLock::new(),
            plugins: OnceLock::new(),
            plugin_registry: OnceLock::new(),
            plugin_supervisor: OnceLock::new(),
            mcp_manager: OnceLock::new(),
            harness_write: tokio::sync::Mutex::new(()),
        })
    }
    /// Installs the startup-only, sanitized ingress description. It carries no
    /// argument or environment values and is never hot-reloadable.
    pub fn configure_ingress(&self, info: IngressInfo) -> Result<(), RpcError> {
        self.ingress
            .set(info)
            .map_err(|_| RpcError::new(wire::CONFLICT, "ingress information is already configured"))
    }

    pub fn configure_plugin_status(&self, name: String) -> Result<(), RpcError> {
        self.plugins
            .set(PluginStatusState {
                name,
                snapshot: Mutex::new(PluginSnapshot::default()),
            })
            .map_err(|_| RpcError::new(wire::CONFLICT, "plugin status is already configured"))
    }

    pub fn configure_plugin_registry(
        &self,
        registry: Arc<crate::plugin_registry::PluginRegistry>,
    ) -> Result<(), RpcError> {
        self.plugin_registry
            .set(Arc::clone(&registry))
            .map_err(|_| RpcError::new(wire::CONFLICT, "plugin registry is already configured"))?;
        if let Some(runtime) = self.runtime.get() {
            runtime.configure_plugin_registry(registry);
        }
        Ok(())
    }

    pub fn configure_plugin_supervisor(
        &self,
        supervisor: Arc<crate::plugin_supervisor::PluginSupervisor>,
    ) -> Result<(), RpcError> {
        let _ = self.plugin_registry.set(Arc::clone(supervisor.registry()));
        if let Some(runtime) = self.runtime.get() {
            runtime.configure_plugin_supervisor(Arc::clone(&supervisor));
        }
        self.plugin_supervisor
            .set(supervisor)
            .map_err(|_| RpcError::new(wire::CONFLICT, "plugin supervisor is already configured"))
    }

    pub fn configure_mcp_manager(
        &self,
        manager: Arc<crate::mcp::McpManager>,
    ) -> Result<(), RpcError> {
        if let Some(runtime) = self.runtime.get() {
            runtime.configure_mcp_manager(Arc::clone(&manager));
        }
        self.mcp_manager
            .set(manager)
            .map_err(|_| RpcError::new(wire::CONFLICT, "mcp manager is already configured"))
    }

    pub(crate) async fn reload_mcp_settings_from_disk(
        &self,
        refresh_server_id: Option<&str>,
    ) -> Result<(), RpcError> {
        if let Some(manager) = self.mcp_manager.get() {
            manager.reload_from_disk(refresh_server_id).await?;
        }
        Ok(())
    }

    fn plugin_runtime_snapshot(&self) -> crate::plugin_registry::RuntimeSnapshot {
        let ingress = self.ingress.get();
        let (state, restart_attempt, restart_supported) = match self.plugins.get() {
            Some(status) => {
                let guard = status.snapshot.lock().unwrap_or_else(|e| e.into_inner());
                (Some(guard.state.to_string()), guard.restart_attempt, true)
            }
            None => (None, 0, false),
        };
        crate::plugin_registry::RuntimeSnapshot {
            ingress_name: ingress.map(|info| info.name.clone()),
            ingress_command: ingress
                .and_then(|info| info.command.as_ref())
                .map(|path| path.to_string_lossy().into_owned()),
            ingress_args_count: ingress.map_or(0, |info| info.args_count),
            ingress_cwd: ingress
                .and_then(|info| info.cwd.as_ref())
                .map(|path| path.to_string_lossy().into_owned()),
            ingress_env_allowlist: ingress
                .map(|info| info.env_allowlist.clone())
                .unwrap_or_default(),
            ingress_state: state,
            restart_attempt,
            restart_supported,
            bundled_dir: crate::plugin_registry::default_bundled_plugins_dir(),
            supervised: false,
            managed: std::collections::HashMap::new(),
        }
    }

    async fn dispatch_plugin_registry(
        &self,
        method: &'static str,
        params: Value,
    ) -> Result<Value, RpcError> {
        let snapshot = self.plugin_runtime_snapshot();
        let result = if let Some(supervisor) = self.plugin_supervisor.get() {
            supervisor.dispatch_rpc(method, params, snapshot).await?
        } else {
            let registry =
                self.plugin_registry.get().cloned().ok_or_else(|| {
                    RpcError::new(wire::NOT_READY, "plugin registry is unavailable")
                })?;
            tokio::task::spawn_blocking(move || registry.dispatch_rpc(method, params, &snapshot))
                .await
                .map_err(|_| RpcError::new(wire::STORAGE_ERROR, "plugin registry task failed"))??
        };
        if crate::plugin_registry::manifest_change(method).is_some()
            && let Some(runtime) = self.runtime.get()
        {
            runtime.refresh_provider_plugins();
        }
        Ok(result)
    }

    /// Called only after the owned Host validates a real plugin.ready handshake.
    pub fn plugin_running(&self, instance: Uuid, ready: &wire::PluginReady) {
        self.set_webui_port(crate::host::ingress_port(ready));
        let Some(status) = self.plugins.get() else {
            return;
        };
        let mut snapshot = status.snapshot.lock().unwrap_or_else(|e| e.into_inner());
        snapshot.instance = Some(instance);
        snapshot.ready = Some(ready.clone());
        snapshot.state = "running";
        snapshot.restart_attempt = 0;
        snapshot.restart_reason = None;
    }

    /// Unexpected exit: the supervisor may still recover within its budget.
    pub fn plugin_stopped(&self, instance: Uuid) {
        let Some(status) = self.plugins.get() else {
            return;
        };
        let mut snapshot = status.snapshot.lock().unwrap_or_else(|e| e.into_inner());
        if snapshot.instance == Some(instance) {
            snapshot.state = "stopped";
            snapshot.restart_attempt = 0;
            snapshot.restart_reason = Some("unexpected");
        }
    }

    /// Explicit restart: the old instance is being reclaimed because the
    /// validated plugin.restart RPC was accepted, never because it crashed.
    pub fn plugin_stopped_explicit(&self, instance: Uuid) {
        let Some(status) = self.plugins.get() else {
            return;
        };
        let mut snapshot = status.snapshot.lock().unwrap_or_else(|e| e.into_inner());
        if snapshot.instance == Some(instance) {
            snapshot.state = "restarting";
            snapshot.restart_attempt = 0;
            snapshot.restart_reason = Some("explicit");
        }
    }

    pub fn plugin_restarting(&self, attempt: u32) {
        let Some(status) = self.plugins.get() else {
            return;
        };
        let mut snapshot = status.snapshot.lock().unwrap_or_else(|e| e.into_inner());
        snapshot.state = "restarting";
        snapshot.restart_attempt = attempt;
        snapshot.restart_reason = Some("unexpected");
    }

    /// Restart budget exhausted: no process or ready handshake remains current.
    pub fn plugin_failed(&self, attempt: u32) {
        let Some(status) = self.plugins.get() else {
            return;
        };
        let mut snapshot = status.snapshot.lock().unwrap_or_else(|e| e.into_inner());
        snapshot.instance = None;
        snapshot.ready = None;
        snapshot.state = "failed";
        snapshot.restart_attempt = attempt;
        snapshot.restart_reason = Some("unexpected");
    }

    fn plugin_status(&self) -> Result<Value, RpcError> {
        let status = self
            .plugins
            .get()
            .ok_or_else(|| RpcError::new(wire::NOT_READY, "plugin status is unavailable"))?;
        let snapshot = status
            .snapshot
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let clients = self.clients.lock().map_err(|_| internal())?;
        let used = clients.len();
        let limit = clients.limit();
        let capacity = json!({"used":used,"limit":limit,"available":limit.saturating_sub(used)});
        let Some(ready) = snapshot.ready else {
            return Ok(json!({
                "plugins": [],
                "state": snapshot.state,
                "restart_attempt": snapshot.restart_attempt,
                "restart_reason": snapshot.restart_reason,
                "capacity": capacity,
                "read_only": true,
                "restart_supported": true,
            }));
        };
        let endpoint = if ready.endpoint.contains(['@', '?', '#'])
            || ready.endpoint.chars().any(char::is_control)
        {
            "<endpoint contains private or invalid components>".to_owned()
        } else {
            ready.endpoint
        };
        let authentication = if ready.authentication.is_empty()
            || ready.authentication.len() > 64
            || !ready
                .authentication
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
        {
            "<authentication label unavailable>".to_owned()
        } else {
            ready.authentication
        };
        Ok(json!({
            "plugins": [{
                "instance_id": snapshot.instance,
                "name": status.name,
                "type": ready.plugin_type,
                "endpoint": endpoint,
                "authentication": authentication,
                "state": snapshot.state,
                "restart_attempt": snapshot.restart_attempt,
                "restart_reason": snapshot.restart_reason,
                "capacity": capacity,
            }],
            "state": snapshot.state,
            "restart_attempt": snapshot.restart_attempt,
            "restart_reason": snapshot.restart_reason,
            "capacity": capacity,
            "read_only": true,
            "restart_supported": true,
        }))
    }

    fn install_jobs_into(&self, runtime: &Arc<RuntimeService>, tools: Arc<ToolHost>) {
        if runtime.jobs().is_some() {
            return;
        }
        let weak = Arc::downgrade(runtime);
        let failed: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            if let Some(runtime) = weak.upgrade() {
                runtime.storage_failed();
            }
        });
        let jobs =
            crate::jobs::JobService::new(self.storage.clone(), tools, self.events.clone(), failed);
        jobs.install_runtime(Arc::downgrade(runtime));
        runtime.install_jobs(jobs);
    }

    /// Wires the startup-effective workspace and durable overlay owner. Saving
    /// another path never changes this process; a restart is required.
    pub fn configure_workspace_settings(
        &self,
        owner: crate::workspace_settings::WorkspaceSettings,
        current: String,
    ) -> Result<(), RpcError> {
        self.workspace
            .set(WorkspaceState { owner, current })
            .map_err(|_| RpcError::new(wire::CONFLICT, "workspace settings are already configured"))
    }

    /// Wires the durable ingress overlay and the startup-effective info. A
    /// save/reset never changes this process; restart_required stays true.
    pub fn configure_ingress_settings(
        &self,
        owner: crate::ingress_settings::IngressSettings,
        info: IngressInfo,
        source: crate::ingress_settings::IngressSource,
        warning: Option<String>,
    ) -> Result<(), RpcError> {
        self.ingress.set(info).map_err(|_| {
            RpcError::new(wire::CONFLICT, "ingress information is already configured")
        })?;
        self.ingress_settings
            .set(IngressState {
                owner,
                source,
                warning,
            })
            .map_err(|_| RpcError::new(wire::CONFLICT, "ingress settings are already configured"))
    }

    pub async fn configure_runtime(
        &self,
        tools: Arc<ToolHost>,
        provider: Option<Arc<ChatClient>>,
        provider_config: Option<ProviderConfig>,
        settings: RuntimeSettings,
    ) -> Result<(), RpcError> {
        if self.initialized.load(Ordering::Acquire) || self.runtime.get().is_some() {
            return Err(RpcError::new(
                wire::CONFLICT,
                "runtime is already initialized",
            ));
        }
        settings.validate()?;
        let runtime = RuntimeService::new(
            self.storage.clone(),
            tools.clone(),
            provider,
            provider_config,
            settings,
            self.events.clone(),
        );
        self.install_jobs_into(&runtime, tools.clone());
        runtime.install_history_access(self.history_access.clone());
        runtime.install_team_member_runs(self.team_runs.clone());
        if let Some(registry) = self.plugin_registry.get() {
            runtime.configure_plugin_registry(Arc::clone(registry));
        }
        runtime.recover().await?;
        if let Some(sup) = self.plugin_supervisor.get() {
            runtime.configure_plugin_supervisor(Arc::clone(sup));
        }
        if let Some(mcp) = self.mcp_manager.get() {
            runtime.configure_mcp_manager(Arc::clone(mcp));
        }
        self.runtime
            .set(runtime)
            .map_err(|_| RpcError::new(wire::CONFLICT, "runtime is already configured"))?;
        Ok(())
    }
    pub async fn configure_catalog_runtime(
        &self,
        tools: Arc<ToolHost>,
        catalog: ProviderCatalog,
        prompts: crate::prompts::PromptSettings,
        settings: RuntimeSettings,
    ) -> Result<(), RpcError> {
        self.configure_catalog_runtime_with_provider_settings(
            tools,
            catalog,
            None,
            CatalogSource::Config,
            prompts,
            settings,
        )
        .await
    }

    /// Isolates in-process integration fixtures from the developer's HOME.
    /// Production startup never calls this hidden test hook.
    #[doc(hidden)]
    #[allow(dead_code)]
    pub fn disable_skill_user_dir_for_test(&self) {
        if let Some(runtime) = self.runtime.get() {
            runtime.disable_skill_user_dir_for_test();
        }
    }

    /// Startup form that also wires the durable provider settings overlay and
    /// the source of the initial catalog. Without an overlay, read-only
    /// `provider.settings.get` still describes the in-memory catalog while
    /// save/reset refuse with NOT_READY.
    #[allow(clippy::too_many_arguments)]
    pub async fn configure_catalog_runtime_with_provider_settings(
        &self,
        tools: Arc<ToolHost>,
        catalog: ProviderCatalog,
        provider_settings: Option<ProviderSettings>,
        source: CatalogSource,
        prompts: crate::prompts::PromptSettings,
        settings: RuntimeSettings,
    ) -> Result<(), RpcError> {
        self.configure_catalog_runtime_with_backend(
            tools,
            None,
            catalog,
            provider_settings,
            source,
            prompts,
            settings,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn configure_catalog_runtime_with_backend(
        &self,
        tools: Arc<ToolHost>,
        backend: Option<Arc<dyn crate::workspace_backend::WorkspaceBackend>>,
        catalog: ProviderCatalog,
        provider_settings: Option<ProviderSettings>,
        source: CatalogSource,
        prompts: crate::prompts::PromptSettings,
        settings: RuntimeSettings,
    ) -> Result<(), RpcError> {
        if self.initialized.load(Ordering::Acquire) || self.runtime.get().is_some() {
            return Err(RpcError::new(
                wire::CONFLICT,
                "runtime is already initialized",
            ));
        }
        settings.validate()?;
        prompts.validate()?;
        let registry = crate::providers::registry::ProviderRegistry::new(catalog)?;
        if let Some(mcp) = self.mcp_manager.get() {
            registry.bind_network(&mcp.network);
        }
        if let Some(owner) = &provider_settings {
            owner.check_workbench_credentials(registry.catalog())?;
        }
        let protection = tools.stage_catalog_credentials(registry.catalog())?;
        let registry = Arc::new(registry.with_credential_protection(protection.clone()));
        tools.publish_credential_protection(protection);
        let runtime = RuntimeService::new_with_provider_settings_and_backend(
            self.storage.clone(),
            tools.clone(),
            backend,
            registry,
            provider_settings,
            source,
            prompts,
            settings,
            self.events.clone(),
        );
        self.install_jobs_into(&runtime, tools.clone());
        runtime.install_history_access(self.history_access.clone());
        runtime.install_team_member_runs(self.team_runs.clone());
        if let Some(registry) = self.plugin_registry.get() {
            runtime.configure_plugin_registry(Arc::clone(registry));
        }
        runtime.recover().await?;
        if let Some(sup) = self.plugin_supervisor.get() {
            runtime.configure_plugin_supervisor(Arc::clone(sup));
        }
        if let Some(mcp) = self.mcp_manager.get() {
            runtime.configure_mcp_manager(Arc::clone(mcp));
        }
        self.runtime
            .set(runtime)
            .map_err(|_| RpcError::new(wire::CONFLICT, "runtime is already configured"))?;
        Ok(())
    }

    pub async fn configure_exports(
        self: &Arc<Self>,
        data_dir: std::path::PathBuf,
        settings: crate::exports::ExportSettings,
    ) -> Result<(), RpcError> {
        if self.initialized.load(Ordering::Acquire) || self.exports.get().is_some() {
            return Err(RpcError::new(
                wire::CONFLICT,
                "exports are already configured",
            ));
        }
        settings.validate()?;
        let store = self.storage.clone();
        let events = self.events.clone();
        // Core owns Runtime/KB/ExportService. A strong Core or Runtime capture
        // here would therefore keep the graph (including SQLite and the instance
        // lock) alive after the caller drops Core. Resolving the current Runtime
        // through Weak<Core> also supports exports-before-runtime startup order.
        let core = Arc::downgrade(self);
        let failed: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            if let Some(core) = Weak::upgrade(&core)
                && let Some(runtime) = core.runtime.get()
            {
                runtime.storage_failed();
            }
        });
        let service = tokio::task::spawn_blocking(move || {
            crate::exports::ExportService::new(store, &data_dir, settings, events, failed)
        })
        .await
        .map_err(|_| internal())??;
        self.exports
            .set(service.clone())
            .map_err(|_| RpcError::new(wire::CONFLICT, "exports are already configured"))?;
        Ok(())
    }
    /// Startup wiring for the durable harness overlay. Called before the
    /// runtime is configured; live_tools is exactly what built the ToolHost.
    pub fn configure_harness(&self, startup: HarnessStartup) -> Result<(), RpcError> {
        let HarnessStartup {
            owner,
            base,
            live_tools,
            effective_tools,
            source,
            revision,
            warning,
            read_only,
        } = startup;
        self.harness
            .set(HarnessState {
                owner,
                base,
                live_tools,
                read_only,
                mutable: std::sync::RwLock::new(HarnessMutable {
                    revision,
                    source,
                    effective_tools,
                    warning,
                }),
            })
            .map_err(|_| RpcError::new(wire::CONFLICT, "harness settings are already configured"))
    }

    fn harness_state(&self) -> Result<&HarnessState, RpcError> {
        self.harness
            .get()
            .ok_or_else(|| RpcError::new(wire::NOT_READY, "harness settings are unavailable"))
    }

    fn harness_view(
        &self,
        state: &HarnessState,
        mutable: &HarnessMutable,
        runtime: RuntimeSettings,
        prompts: crate::prompts::PromptSettings,
        saved: bool,
    ) -> Value {
        render_harness_view(
            &state.base,
            &state.live_tools,
            &state.read_only,
            mutable.revision,
            mutable.source,
            runtime,
            prompts,
            &mutable.effective_tools,
            mutable.warning.as_deref(),
            saved,
        )
    }

    pub async fn harness_settings_get(&self) -> Result<Value, RpcError> {
        let state = self.harness_state()?;
        let _guard = self.harness_write.lock().await;
        let runtime = self.runtime()?;
        let mutable = state
            .mutable
            .read()
            .unwrap_or_else(|error| error.into_inner());
        let runtime_settings = runtime.runtime_settings();
        Ok(self.harness_view(
            state,
            &mutable,
            runtime_settings,
            runtime.prompt_settings(),
            false,
        ))
    }

    /// Full-replacement save. Validation happens before the atomic write, and
    /// the live runtime/prompts are installed only after the file is durable.
    /// Tools are persisted for the next process; the live ToolHost is untouched.
    pub async fn harness_settings_save(
        &self,
        settings: EditableSettings,
        expected_revision: Option<u64>,
    ) -> Result<Value, RpcError> {
        let state = self.harness_state()?;
        if self.stopping.load(Ordering::Acquire) {
            return Err(RpcError::new(wire::NOT_READY, "core is stopping"));
        }
        let _guard = self.harness_write.lock().await;
        let current = state
            .mutable
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .revision;
        check_harness_revision(current, expected_revision)?;
        let runtime = self.runtime()?;
        let before = EditableSettings {
            runtime: runtime.runtime_settings(),
            prompts: runtime.prompt_settings(),
            tools: state.effective_tools(),
        };
        let (next, settings, changed) =
            persist_harness_save(&state.owner, current, expected_revision, &before, settings)
                .await?;
        runtime.install_configuration(settings.runtime.clone(), settings.prompts.clone());
        log::info!(
            "harness settings saved; revision={next} source=settings changed={changed} outcome=ok"
        );
        let mut mutable = state
            .mutable
            .write()
            .unwrap_or_else(|error| error.into_inner());
        mutable.revision = next;
        mutable.source = HarnessSource::Settings;
        mutable.effective_tools = settings.tools;
        mutable.warning = None;
        Ok(self.harness_view(
            state,
            &mutable,
            runtime.runtime_settings(),
            runtime.prompt_settings(),
            true,
        ))
    }

    /// Removes the overlay and restores the startup baseline. Runtime/prompts
    /// hot-revert; tools become restart-required only if the live ToolHost was
    /// built from a different value (for example an overlay-loaded process).
    pub async fn harness_settings_reset(
        &self,
        expected_revision: Option<u64>,
    ) -> Result<Value, RpcError> {
        let state = self.harness_state()?;
        if self.stopping.load(Ordering::Acquire) {
            return Err(RpcError::new(wire::NOT_READY, "core is stopping"));
        }
        let _guard = self.harness_write.lock().await;
        let current = state
            .mutable
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .revision;
        check_harness_revision(current, expected_revision)?;
        let runtime = self.runtime()?;
        let before = EditableSettings {
            runtime: runtime.runtime_settings(),
            prompts: runtime.prompt_settings(),
            tools: state.effective_tools(),
        };
        let changed = persist_harness_reset(
            &state.owner,
            current,
            expected_revision,
            &before,
            &state.base,
        )
        .await?;
        runtime.install_configuration(state.base.runtime.clone(), state.base.prompts.clone());
        log::info!("harness settings reset; revision=0 source=config changed={changed} outcome=ok");
        let mut mutable = state
            .mutable
            .write()
            .unwrap_or_else(|error| error.into_inner());
        mutable.revision = 0;
        mutable.source = HarnessSource::Config;
        mutable.effective_tools = state.base.tools.clone();
        mutable.warning = None;
        let runtime_settings = runtime.runtime_settings();
        Ok(self.harness_view(
            state,
            &mutable,
            runtime_settings,
            runtime.prompt_settings(),
            false,
        ))
    }

    /// Local workers read the host registry and launch tool daemons on demand.
    /// Register only on the runtime, leaving plugin management with the host.
    pub fn configure_worker_plugins(
        &self,
        data_dir: std::path::PathBuf,
    ) -> Result<Arc<crate::plugin_supervisor::PluginSupervisor>, RpcError> {
        let registry = Arc::new(crate::plugin_registry::PluginRegistry::new(data_dir));
        let supervisor = crate::plugin_supervisor::PluginSupervisor::new(registry);
        self.runtime()?
            .configure_plugin_supervisor(supervisor.clone());
        Ok(supervisor)
    }

    pub(crate) fn set_webui_port(&self, port: u16) {
        if let Some(runtime) = self.runtime.get() {
            runtime.webui_port.store(port, Ordering::Relaxed);
        }
    }

    fn browser_supervisor(&self) -> Option<&Arc<crate::plugin_supervisor::PluginSupervisor>> {
        self.runtime
            .get()?
            .tool_supervisor()
            .filter(|supervisor| supervisor.registry().browser_enabled())
    }

    /// Manual keyboard input and preview frames go directly to the bundled
    /// daemon. They are never model tool calls or session journal events.
    async fn browser_control(&self, mut params: Value) -> Result<Value, RpcError> {
        let session = params["session_id"]
            .as_str()
            .and_then(|id| id.parse::<Uuid>().ok())
            .ok_or_else(|| RpcError::invalid_params("session_id is required"))?;
        let Some(
            action @ ("frame" | "navigate" | "takeover" | "release" | "show" | "click" | "type"
            | "scroll" | "key" | "close"),
        ) = params["action"].as_str()
        else {
            return Err(RpcError::invalid_params("invalid browser action"));
        };
        let runtime = self.runtime()?;
        let _lease = runtime.workspace_gate().execute()?;
        let supervisor = self
            .browser_supervisor()
            .ok_or_else(|| RpcError::new(wire::NOT_READY, "browser_unavailable"))?;
        let lifecycle = self
            .with_store(move |store| Ok(store.session_metadata(session)?.lifecycle))
            .await?;
        if lifecycle != crate::journal::SessionLifecycle::Active && action != "close" {
            return Err(RpcError::new(wire::CONFLICT, "session is not active"));
        }
        if action == "navigate" && runtime.management_pending(session) {
            return Err(RpcError::new(wire::BUSY, "session management is pending"));
        }
        params["webui_port"] = json!(runtime.webui_port.load(Ordering::Relaxed));
        if let Some(route) = runtime.browser_route(&params).await? {
            params["ssh_bridge"] = json!(route);
            params["action"] = json!("navigate_ssh");
        } else if params["action"] == "navigate" {
            params["browser_proxy"] = runtime.browser_proxy(&params)?;
        }
        supervisor
            .call_tool_daemon_rpc(
                "browser",
                "browser.control",
                params,
                std::time::Duration::from_secs(28),
            )
            .await
    }

    pub(crate) async fn reconcile_worker_tool(&self, id: &str) {
        if let Some(supervisor) = self.runtime.get().and_then(|rt| rt.tool_supervisor()) {
            supervisor.reconcile_tool_if_running(id).await;
        }
    }

    /// Hot-reload provider settings from the host-owned settings directory on a running worker.
    pub(crate) async fn reload_provider_settings_from_disk(
        &self,
        check_credential: impl Fn(&std::path::Path) -> Result<(), RpcError>,
    ) -> Result<(), RpcError> {
        if self.stopping.load(Ordering::Acquire) {
            return Err(RpcError::new(wire::NOT_READY, "core is stopping"));
        }
        self.runtime()?
            .reload_provider_settings_from_disk(check_credential)
            .await
    }

    /// Hot-reload harness runtime and prompt settings from the host-owned settings
    /// directory on a running worker. Live tools remain frozen until restart.
    pub(crate) async fn workspace_ssh_status(
        &self,
        params: Value,
    ) -> Result<Option<Value>, RpcError> {
        let Some(runtime) = self.runtime.get() else {
            return Ok(None);
        };
        let backend = Arc::clone(runtime.workspace_backend());
        tokio::task::spawn_blocking(move || backend.workspace_ssh_status(params))
            .await
            .map_err(|_| internal())?
    }

    pub(crate) async fn workspace_ssh_close(
        &self,
        params: Value,
    ) -> Result<Option<Value>, RpcError> {
        let Some(runtime) = self.runtime.get() else {
            return Ok(None);
        };
        let backend = Arc::clone(runtime.workspace_backend());
        tokio::task::spawn_blocking(move || backend.workspace_ssh_close(params))
            .await
            .map_err(|_| internal())?
    }

    pub(crate) async fn workspace_ssh_reconnect(
        &self,
        connection_id: String,
        remote_root: String,
        trust_host_key_sha256: Option<String>,
        helper_binary_path: Option<String>,
    ) -> Result<Value, RpcError> {
        let Some(runtime) = self.runtime.get() else {
            return Ok(json!({ "reconnected": false }));
        };
        let backend = Arc::clone(runtime.workspace_backend());
        tokio::task::spawn_blocking(move || {
            backend.workspace_ssh_reconnect(
                &connection_id,
                &remote_root,
                trust_host_key_sha256,
                helper_binary_path,
            )
        })
        .await
        .map_err(|_| internal())?
    }

    pub(crate) fn set_web_read_proxy(&self, proxy: crate::network::ProxyRoutes) {
        if let Some(runtime) = self.runtime.get() {
            runtime.set_proxy_routes(proxy);
        }
        if let Some(mcp) = self.mcp_manager.get() {
            mcp.start_worker_connections();
        }
    }

    pub(crate) async fn reload_harness_settings_from_disk(&self) -> Result<(), RpcError> {
        let state = self.harness_state()?;
        if self.stopping.load(Ordering::Acquire) {
            return Err(RpcError::new(wire::NOT_READY, "core is stopping"));
        }
        let _guard = self.harness_write.lock().await;
        if self.stopping.load(Ordering::Acquire) {
            return Err(RpcError::new(wire::NOT_READY, "core is stopping"));
        }
        let runtime = self.runtime()?;
        let owner = state.owner.clone();
        let loaded = tokio::task::spawn_blocking(move || owner.load())
            .await
            .map_err(|_| harness_storage_error())?
            .map_err(|_| harness_storage_error())?;
        match loaded {
            Some(file) => {
                let editable = file.editable();
                runtime.install_configuration(editable.runtime, editable.prompts);
                let mut mutable = state
                    .mutable
                    .write()
                    .unwrap_or_else(|error| error.into_inner());
                mutable.revision = file.revision;
                mutable.source = HarnessSource::Settings;
                mutable.effective_tools = editable.tools;
                mutable.warning = None;
            }
            None => {
                runtime
                    .install_configuration(state.base.runtime.clone(), state.base.prompts.clone());
                let mut mutable = state
                    .mutable
                    .write()
                    .unwrap_or_else(|error| error.into_inner());
                mutable.revision = 0;
                mutable.source = HarnessSource::Config;
                mutable.effective_tools = state.base.tools.clone();
                mutable.warning = None;
            }
        }
        Ok(())
    }

    fn exports(&self) -> Result<&Arc<crate::exports::ExportService>, RpcError> {
        self.exports.get().ok_or_else(|| {
            RpcError::new(wire::NOT_READY, "temporary export service is unavailable")
        })
    }
    pub fn activate_services(&self) -> Result<(), RpcError> {
        if let Some(exports) = self.exports.get() {
            exports.start();
        }
        if let Some(runtime) = self.runtime.get() {
            runtime.activate();
        }
        Ok(())
    }

    pub async fn recover_team_dispatches(
        &self,
    ) -> Result<crate::team::TeamRecoveryReport, RpcError> {
        let process_epoch = self.process_epoch.clone();
        let report = self
            .with_store(move |store| store.recover_team_dispatches(&process_epoch))
            .await?;
        self.team_recovery_ok.store(true, Ordering::Release);
        Ok(report)
    }

    pub async fn start_team_coordinator(&self) -> Result<(), RpcError> {
        if !self.team_recovery_ok.load(Ordering::Acquire) {
            return Err(RpcError::new(
                wire::NOT_READY,
                "team recovery has not completed",
            ));
        }
        if self.team_coordinator.get().is_some() {
            return Ok(());
        }
        let coordinator = crate::runtime::TeamCoordinator::start(
            self.storage.clone(),
            self.runtime.get().cloned(),
            self.team_runs.clone(),
            self.events.clone(),
            self.process_epoch.clone(),
        )
        .await?;
        if let Some(runtime) = self.runtime.get() {
            runtime.install_team_coordinator(&coordinator);
        }
        let _ = self.team_coordinator.set(coordinator);
        Ok(())
    }

    pub fn mark_initialized(&self) -> Result<(), RpcError> {
        let _readiness = self
            .readiness_gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.stopping.load(Ordering::Acquire) {
            return Err(RpcError::new(wire::NOT_READY, "core is stopping"));
        }
        if !self.team_recovery_ok.load(Ordering::Acquire) {
            return Err(RpcError::new(
                wire::NOT_READY,
                "team recovery has not completed",
            ));
        }
        self.initialized.store(true, Ordering::Release);
        self.completion_read_ready.store(true, Ordering::Release);
        let dispatch_ready = self.team_coordinator.get().is_some()
            && self
                .runtime
                .get()
                .is_some_and(|runtime| runtime.is_active());
        self.team_dispatch_ready
            .store(dispatch_ready, Ordering::Release);
        if let Some(coordinator) = self.team_coordinator.get() {
            coordinator.set_readiness(dispatch_ready, true);
            if dispatch_ready {
                let (pending, stopped_leaders) = self
                    .storage
                    .lock()
                    .ok()
                    .map(|store| {
                        let pending = store.pending_member_delivery_sessions().unwrap_or_default();
                        (
                            pending,
                            store
                                .stopped_team_leader_wake_sessions()
                                .unwrap_or_default(),
                        )
                    })
                    .unwrap_or_default();
                for session in pending
                    .into_iter()
                    .collect::<std::collections::BTreeSet<_>>()
                {
                    coordinator.notify(session);
                }
                if let (Some(runtime), Ok(handle)) =
                    (self.runtime.get(), tokio::runtime::Handle::try_current())
                {
                    for session in stopped_leaders {
                        let runtime = runtime.clone();
                        handle.spawn(async move {
                            if let Err(error) = runtime.notify_team_message(session).await {
                                log::warn!(
                                    "could not recover stopped leader message wake: {error}"
                                );
                            }
                        });
                    }
                }
            }
        }
        Ok(())
    }

    /// Compatibility wrapper for tests and older callers that do not opt into
    /// auto dispatch. It deliberately leaves both team readiness flags false:
    /// only the host's recovery -> activate -> coordinator -> mark sequence may
    /// expose completion.read/auto capability.
    pub fn initialized(&self) {
        self.initialized.store(true, Ordering::Release);
        let _ = self.activate_services();
    }

    #[cfg(debug_assertions)]
    pub fn fail_next_member_finalizer_for_test(&self, member_id: Uuid) -> Result<(), RpcError> {
        self.runtime()?
            .fail_next_member_finalizer_for_test(member_id);
        Ok(())
    }

    pub fn completion_read_ready(&self) -> bool {
        self.completion_read_ready.load(Ordering::Acquire)
    }

    pub fn team_dispatch_ready(&self) -> bool {
        self.team_dispatch_ready.load(Ordering::Acquire)
            && self
                .team_coordinator
                .get()
                .is_some_and(|coordinator| coordinator.is_dispatch_ready())
    }

    pub fn team_recovery_ok(&self) -> bool {
        self.team_recovery_ok.load(Ordering::Acquire)
    }

    /// Durable leader-directed message wake only requires recovered storage and
    /// schema v13; a missing/late runtime delays the wake, it does not disable
    /// the operation_id contract.
    pub fn message_wake_ready(&self) -> bool {
        self.team_recovery_ok()
            && !self.stopping.load(Ordering::Acquire)
            && self
                .storage
                .lock()
                .ok()
                .is_some_and(|store| store.schema_version() >= 13)
    }

    /// Automatic completed/failed notices use the dedicated v14 origin. This
    /// advertises durable support, not immediate runtime execution or full M5.
    pub fn completion_wake_ready(&self) -> bool {
        self.team_recovery_ok()
            && !self.stopping.load(Ordering::Acquire)
            && self
                .storage
                .lock()
                .ok()
                .is_some_and(|store| store.schema_version() >= 14)
    }

    /// Task-linked manual completed/failed notices use their own v15 origin.
    /// Durable support does not promise immediate runtime delivery.
    pub fn manual_completion_wake_ready(&self) -> bool {
        self.team_recovery_ok()
            && !self.stopping.load(Ordering::Acquire)
            && self
                .storage
                .lock()
                .ok()
                .is_some_and(|store| store.schema_version() >= 15)
    }

    /// Read-only member tools have an independent capability gate: auto
    /// dispatch may be disabled while manual tool invocations remain available.
    pub fn member_tools_ready(&self) -> bool {
        self.team_recovery_ok()
            && !self.stopping.load(Ordering::Acquire)
            && self
                .runtime
                .get()
                .is_some_and(|runtime| runtime.is_active())
            && self
                .storage
                .lock()
                .ok()
                .is_some_and(|store| store.schema_version() >= 12)
    }

    /// Task-linked manual invocation has its own opt-in contract. It needs the
    /// active runtime and recovered v14 storage, but not member tools unless
    /// the selected task itself requests the tool loop.
    pub fn task_invoke_ready(&self) -> bool {
        self.team_recovery_ok()
            && !self.stopping.load(Ordering::Acquire)
            && self
                .runtime
                .get()
                .is_some_and(|runtime| runtime.is_active())
            && self
                .storage
                .lock()
                .ok()
                .is_some_and(|store| store.schema_version() >= 14)
    }

    pub fn notify_team_session(&self, session: Uuid) {
        if let Some(coordinator) = self.team_coordinator.get() {
            coordinator.notify(session);
        }
    }

    /// Debug-assertion-only, in-process integration-test hook; never an RPC.
    /// Normal optimized release builds exclude this fault-injection surface.
    #[cfg(debug_assertions)]
    #[doc(hidden)]
    pub fn fail_next_team_input_notify_for_test(&self) {
        if let Some(runtime) = self.runtime.get() {
            runtime.fail_next_team_input_notify_for_test();
        }
    }

    /// Test-only retry observation paired with the hidden failure hook above.
    #[cfg(debug_assertions)]
    #[doc(hidden)]
    pub async fn retry_team_input_notify_for_test(&self, session: Uuid) -> Result<(), RpcError> {
        self.runtime()?.notify_team_input(session).await
    }

    pub async fn drain_runtime(&self, timeout: std::time::Duration) {
        let start = std::time::Instant::now();
        self.begin_shutdown();
        // SSH workers still need their helper to cancel and collect the last
        // output and terminal receipt. Keep the plugin alive until then.
        if let Some(runtime) = self.runtime.get()
            && let Some(jobs) = runtime.jobs()
            && !jobs.drain(timeout.saturating_sub(start.elapsed())).await
        {
            log::warn!("background job cooperative cleanup exceeded shutdown budget");
        }
        if let Some(coordinator) = self.team_coordinator.get() {
            let remaining = timeout.saturating_sub(start.elapsed());
            if !coordinator.shutdown(remaining).await {
                log::warn!(
                    "team coordinator drain exceeded shutdown budget; active rows remain for recovery"
                );
            }
        }
        if !self
            .history_access
            .drain_image_uploads(timeout.saturating_sub(start.elapsed()))
            .await
        {
            log::warn!("image upload workers did not settle before the shutdown budget expired");
        }
        if let Some(supervisor) = self.plugin_supervisor.get() {
            supervisor.shutdown().await;
        }
        if let Some(mcp) = self.mcp_manager.get() {
            mcp.shutdown().await;
        }
        if let Some(exports) = self.exports.get()
            && !exports.drain(timeout.saturating_sub(start.elapsed())).await
        {
            log::warn!("export cooperative cleanup exceeded shutdown budget");
        }
        if let Some(runtime) = self.runtime.get() {
            runtime.drain(timeout.saturating_sub(start.elapsed())).await;
        }
    }

    pub fn begin_shutdown(&self) {
        let _readiness = self
            .readiness_gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.stopping.swap(true, Ordering::AcqRel) {
            return;
        }
        self.completion_read_ready.store(false, Ordering::Release);
        self.team_dispatch_ready.store(false, Ordering::Release);
        if let Some(coordinator) = self.team_coordinator.get() {
            coordinator.begin_shutdown();
        }
        let in_flight = self.team_runs.begin_shutdown();
        if in_flight != 0 {
            log::info!("team shutdown cancelled {in_flight} in-flight member run(s)");
        }
        // Grant creation holds this same registration lock through its short
        // in-memory mutation. Shutdown marks stopping first, then waits for any
        // admitted mutation before clearing authority; queued calls fail closed.
        {
            let _clients = self
                .clients
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            self.history_access.clear();
        }
        if let Some(exports) = self.exports.get() {
            exports.shutdown();
        }
        if let Some(runtime) = self.runtime.get() {
            if let Some(jobs) = runtime.jobs() {
                jobs.shutdown();
            }
            runtime.workspace_backend().shutdown();
            runtime.shutdown();
        }
    }

    pub fn shutdown(&self) {
        self.begin_shutdown();
    }

    pub(crate) fn bind_workbench_route(&self, workspace: Uuid) -> Result<(), RpcError> {
        if workspace.is_nil()
            || *self
                .history_access
                .workbench_route
                .get_or_init(|| workspace)
                != workspace
        {
            return Err(RpcError::invalid_params("worker workspace route changed"));
        }
        Ok(())
    }

    fn runtime(&self) -> Result<&Arc<RuntimeService>, RpcError> {
        self.runtime
            .get()
            .ok_or_else(|| RpcError::new(wire::NOT_READY, "model runtime is not configured"))
    }

    /// Persistence is synchronous SQLite work on the blocking pool; no
    /// Store lock is ever held across a provider request.
    async fn with_store<T, F>(&self, work: F) -> Result<T, RpcError>
    where
        T: Send + 'static,
        F: FnOnce(&mut Storage) -> Result<T, RpcError> + Send + 'static,
    {
        let store = self.storage.clone();
        tokio::task::spawn_blocking(move || {
            let mut store = store.lock().map_err(|_| internal())?;
            work(&mut store)
        })
        .await
        .map_err(|_| internal())?
    }

    fn disable_team_dispatch_for_recovery(&self) {
        self.team_dispatch_ready.store(false, Ordering::Release);
        if let Some(coordinator) = self.team_coordinator.get() {
            coordinator.set_readiness(false, self.completion_read_ready());
        }
    }

    async fn finalize_member_success(
        &self,
        session: Uuid,
        run_id: Uuid,
        member_id: Uuid,
        finalization: MemberSuccessFinalization,
    ) -> Result<crate::team::FinalizedRun, RpcError> {
        let MemberSuccessFinalization {
            output,
            finish_reason,
            usage,
            progress,
        } = finalization;
        let runs = self.team_runs.clone();
        let result = self
            .with_store(move |store| {
                runs.with_terminal_gate(|| {
                    if let Some(progress) = progress.as_ref() {
                        store.complete_member_run_progress(
                            session,
                            run_id,
                            member_id,
                            &output,
                            &finish_reason,
                            usage.as_ref(),
                            progress,
                        )
                    } else {
                        store.complete_member_run(
                            session,
                            run_id,
                            member_id,
                            &output,
                            &finish_reason,
                            usage.as_ref(),
                        )
                    }
                })
            })
            .await;
        if result.is_err() {
            self.disable_team_dispatch_for_recovery();
            self.emit_team_activity(
                session,
                "recovery_required",
                None,
                Some(run_id),
                None,
                Some(member_id),
                "finalizer_failed",
            );
        }
        result
    }

    async fn finalize_member_failure(
        &self,
        session: Uuid,
        run_id: Uuid,
        member_id: Uuid,
        finalization: MemberFailureFinalization,
    ) -> Result<crate::team::FinalizedRun, RpcError> {
        let MemberFailureFinalization {
            kind,
            code,
            http_status,
            progress,
        } = finalization;
        let runs = self.team_runs.clone();
        let result = self
            .with_store(move |store| {
                runs.with_terminal_gate(|| {
                    if let Some(progress) = progress.as_ref() {
                        store.fail_member_run_progress(
                            session,
                            run_id,
                            member_id,
                            &kind,
                            &code,
                            http_status,
                            progress,
                        )
                    } else {
                        store.fail_member_run_v2(
                            session,
                            run_id,
                            member_id,
                            &kind,
                            &code,
                            http_status,
                        )
                    }
                })
            })
            .await;
        if result.is_err() {
            self.disable_team_dispatch_for_recovery();
            self.emit_team_activity(
                session,
                "recovery_required",
                None,
                Some(run_id),
                None,
                Some(member_id),
                "finalizer_failed",
            );
        }
        result
    }

    /// Best-effort leader delivery after a durable manual notice. The caller
    /// invokes this only after member-run cleanup; failure leaves the same-id
    /// pending input for cold activation or an explicit later notify.
    async fn notify_manual_completion(&self, session: Uuid, finalized: &crate::team::FinalizedRun) {
        if finalized.late
            || finalized.run.dispatch_id.is_some()
            || finalized.notice_input_id.is_none()
        {
            return;
        }
        if let Some(runtime) = self.runtime.get()
            && let Err(error) = runtime.notify_team_input(session).await
        {
            log::warn!(
                "manual completion committed but leader notify failed for run {}: {error}",
                finalized.run.id
            );
        }
    }

    async fn record_member_late_success(
        &self,
        session: Uuid,
        run_id: Uuid,
        member_id: Uuid,
        output: String,
        finish_reason: String,
    ) -> Result<bool, RpcError> {
        let runs = self.team_runs.clone();
        self.with_store(move |store| {
            runs.with_terminal_gate(|| {
                store.record_late_success(session, run_id, member_id, &output, &finish_reason)
            })
        })
        .await
    }

    async fn record_member_late_failure(
        &self,
        session: Uuid,
        run_id: Uuid,
        member_id: Uuid,
        kind: String,
        code: String,
    ) -> Result<bool, RpcError> {
        let runs = self.team_runs.clone();
        self.with_store(move |store| {
            runs.with_terminal_gate(|| {
                store.record_late_failure(session, run_id, member_id, &kind, &code)
            })
        })
        .await
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_team_activity(
        &self,
        session: Uuid,
        kind: &str,
        dispatch_id: Option<Uuid>,
        run_id: Option<Uuid>,
        task_id: Option<Uuid>,
        member_id: Option<Uuid>,
        status: &str,
    ) {
        // Committed member activity can invalidate Observe even without the
        // separate completion-read capability. Preserve existing gating for
        // team mode and recovery diagnostics, which aren't member changes.
        if matches!(kind, "mode" | "recovery_required") && !self.completion_read_ready() {
            return;
        }
        let _ = self.events.send(wire::notification(
            "team.activity",
            json!({
                "session_id": session,
                "kind": kind,
                "dispatch_id": dispatch_id,
                "run_id": run_id,
                "task_id": task_id,
                "member_id": member_id,
                "status": status,
            }),
        ));
    }

    pub fn is_ready(&self) -> bool {
        self.initialized.load(Ordering::Acquire) && !self.stopping.load(Ordering::Acquire)
    }
    pub fn events(&self) -> broadcast::Receiver<Value> {
        self.events.subscribe()
    }
    pub(crate) fn client_events(&self) -> broadcast::Receiver<wire::CoreEvent> {
        self.client_events.subscribe()
    }
    pub fn clear_instance(&self, instance: Uuid) -> usize {
        let mut clients = self.clients.lock().unwrap_or_else(|e| e.into_inner());
        let references = clients.references(instance);
        let released = clients.clear_instance(instance);
        for client_ref in references {
            self.history_access.clear_client(client_ref);
        }
        released
    }
    pub fn references(&self, instance: Uuid) -> Vec<Uuid> {
        self.clients
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .references(instance)
    }
    fn ingress_settings_get(&self) -> Result<Value, RpcError> {
        let state = self
            .ingress_settings
            .get()
            .ok_or_else(|| RpcError::new(wire::NOT_READY, "ingress settings are unavailable"))?;
        render_ingress_settings_view(
            &state.owner,
            self.ingress.get(),
            state.source,
            state.warning.as_deref(),
        )
    }

    async fn ingress_settings_save(
        &self,
        ingress: crate::config::IngressConfig,
        expected_revision: Option<crate::ingress_settings::IngressRevision>,
    ) -> Result<Value, RpcError> {
        let state = self
            .ingress_settings
            .get()
            .ok_or_else(|| RpcError::new(wire::NOT_READY, "ingress settings are unavailable"))?;
        let owner = state.owner.clone();
        let result = tokio::task::spawn_blocking(move || owner.save(&ingress, expected_revision))
            .await
            .map_err(|_| {
                RpcError::new(
                    wire::STORAGE_ERROR,
                    "ingress settings could not be persisted",
                )
            })?;
        match result {
            Ok(_) => self.ingress_settings_get(),
            Err(error) => Err(map_ingress_save_error(error)),
        }
    }

    async fn ingress_settings_reset(
        &self,
        expected_revision: Option<crate::ingress_settings::IngressRevision>,
    ) -> Result<Value, RpcError> {
        let state = self
            .ingress_settings
            .get()
            .ok_or_else(|| RpcError::new(wire::NOT_READY, "ingress settings are unavailable"))?;
        let owner = state.owner.clone();
        let result = tokio::task::spawn_blocking(move || owner.reset(expected_revision))
            .await
            .map_err(|_| {
                RpcError::new(wire::STORAGE_ERROR, "ingress settings could not be reset")
            })?;
        match result {
            Ok(()) => self.ingress_settings_get(),
            Err(error) => Err(map_ingress_reset_error(error)),
        }
    }

    fn workspace_settings_get(&self) -> Result<Value, RpcError> {
        let state = self
            .workspace
            .get()
            .ok_or_else(|| RpcError::new(wire::NOT_READY, "workspace settings are unavailable"))?;
        let (effective, source, revision, warnings) = state.owner.view();
        Ok(json!({
            "effective": {"workspace_dir": effective},
            "source": source.as_str(),
            "revision": revision,
            "restart_required": true,
            "warnings": warnings,
            "current": {"workspace_dir": state.current},
            "limits": crate::workspace_settings::limits(),
            "apply": {"workspace": "restart_required"},
        }))
    }

    async fn workspace_settings_save(
        &self,
        workspace_dir: String,
        expected_revision: Option<u64>,
    ) -> Result<Value, RpcError> {
        let state = self
            .workspace
            .get()
            .ok_or_else(|| RpcError::new(wire::NOT_READY, "workspace settings are unavailable"))?;
        let owner = state.owner.clone();
        let result =
            tokio::task::spawn_blocking(move || owner.save(&workspace_dir, expected_revision))
                .await
                .map_err(|_| {
                    RpcError::new(
                        wire::STORAGE_ERROR,
                        "workspace settings could not be persisted",
                    )
                })?;
        match result {
            Ok(_) => self.workspace_settings_get(),
            Err(crate::workspace_settings::SaveError::Invalid(error)) => Err(
                RpcError::invalid_params("workspace path is invalid").with_data(json!({
                    "section": "workspace",
                    "field": "workspace_dir",
                    "code": error.code(),
                })),
            ),
            Err(crate::workspace_settings::SaveError::Conflict(current)) => Err(RpcError::new(
                wire::CONFLICT,
                "workspace settings revision mismatch",
            )
            .with_data(json!({
                "code": "workspace_settings_revision_mismatch",
                "current_revision": current,
            }))),
            Err(crate::workspace_settings::SaveError::File(_)) => Err(RpcError::new(
                wire::STORAGE_ERROR,
                "workspace settings could not be persisted",
            )),
        }
    }

    async fn workspace_settings_reset(
        &self,
        expected_revision: Option<u64>,
    ) -> Result<Value, RpcError> {
        let state = self
            .workspace
            .get()
            .ok_or_else(|| RpcError::new(wire::NOT_READY, "workspace settings are unavailable"))?;
        let owner = state.owner.clone();
        let result = tokio::task::spawn_blocking(move || owner.reset(expected_revision))
            .await
            .map_err(|_| {
                RpcError::new(wire::STORAGE_ERROR, "workspace settings could not be reset")
            })?;
        match result {
            Ok(()) => self.workspace_settings_get(),
            Err(crate::workspace_settings::ResetError::Conflict(current)) => Err(RpcError::new(
                wire::CONFLICT,
                "workspace settings revision mismatch",
            )
            .with_data(json!({
                "code": "workspace_settings_revision_mismatch",
                "current_revision": current,
            }))),
            Err(crate::workspace_settings::ResetError::File(_)) => Err(RpcError::new(
                wire::STORAGE_ERROR,
                "workspace settings could not be reset",
            )),
        }
    }

    pub fn status(&self) -> Value {
        let clients = self.clients.lock().unwrap_or_else(|e| e.into_inner());
        json!({"ready":self.is_ready(),"version":pa_plugin_protocol::APP_VERSION,"protocol":wire::ProtocolVersion::default(),"max_clients":clients.limit(),"active_clients":clients.len(),"implementation_stage":if self.runtime.get().is_some() { "M1" } else { "M0" }})
    }
    /// The instance is supplied by the owned subprocess channel, never by business params.
    pub async fn handle(
        &self,
        instance: Uuid,
        method: &str,
        params: Value,
    ) -> Result<Value, RpcError> {
        self.handle_from_ingress(instance, method, params, false)
            .await
    }

    pub(crate) async fn handle_from_ingress(
        &self,
        instance: Uuid,
        method: &str,
        params: Value,
        operator: bool,
    ) -> Result<Value, RpcError> {
        match method {
            "core.status" => {
                object::<Empty>(params)?;
                Ok(self.status())
            }
            "client.open" => {
                if !self.is_ready() {
                    return Err(RpcError::new(wire::NOT_READY, "core is not ready"));
                }
                let value: wire::OpenClient = object(params)?;
                let reference = self
                    .clients
                    .lock()
                    .map_err(|_| internal())?
                    .open(instance, &value.key)?;
                Ok(json!(wire::ClientReference {
                    client_ref: reference
                }))
            }
            "client.close" => {
                let value: wire::ClientReference = object(params)?;
                let released = self
                    .clients
                    .lock()
                    .map_err(|_| internal())?
                    .close(instance, value.client_ref)?;
                self.history_access.clear_client(value.client_ref);
                Ok(json!({"released":released}))
            }
            "rpc.dispatch" => {
                let request: wire::ForwardRequest = object(params)?;
                let response = self
                    .dispatch_registered(
                        instance,
                        request,
                        operator,
                        self.team_enabled_by_default,
                        self.blackboard_enabled_by_default,
                    )
                    .await?;
                Ok(json!({"response":response}))
            }
            _ => Err(RpcError::new(-32601, "unknown internal bridge method")),
        }
    }
    pub(crate) async fn dispatch_from_workspace_host(
        &self,
        instance: Uuid,
        request: wire::ForwardRequest,
        team_enabled_by_default: bool,
        blackboard_enabled_by_default: bool,
    ) -> Result<Value, RpcError> {
        self.dispatch_registered(
            instance,
            request,
            true,
            team_enabled_by_default,
            blackboard_enabled_by_default,
        )
        .await
    }

    async fn dispatch_registered(
        &self,
        instance: Uuid,
        request: wire::ForwardRequest,
        operator: bool,
        team_enabled_by_default: bool,
        blackboard_enabled_by_default: bool,
    ) -> Result<Value, RpcError> {
        if !self.is_ready() {
            return Err(RpcError::new(wire::NOT_READY, "core is not ready"));
        }
        if !self
            .clients
            .lock()
            .map_err(|_| internal())?
            .contains(instance, request.client_ref)
        {
            return Err(RpcError::new(
                wire::CLIENT_CLOSED,
                "client reference is not registered for this plugin",
            ));
        }
        let subject = request.client_ref.to_string();
        Ok(self
            .envelope_with_access(
                request.request,
                &subject,
                operator,
                team_enabled_by_default,
                blackboard_enabled_by_default,
            )
            .await)
    }

    async fn envelope_with_access(
        &self,
        input: Value,
        subject: &str,
        operator: bool,
        team_enabled_by_default: bool,
        blackboard_enabled_by_default: bool,
    ) -> Value {
        if let Some(items) = input.as_array() {
            if items.is_empty() || items.len() > wire::MAX_BATCH_ITEMS {
                return wire::failure(
                    Value::Null,
                    RpcError::new(-32600, "batch must contain 1..64 requests"),
                );
            }
            let mut output = Vec::new();
            for item in items {
                if let Some(value) = self
                    .single(
                        item.clone(),
                        subject,
                        operator,
                        team_enabled_by_default,
                        blackboard_enabled_by_default,
                    )
                    .await
                {
                    output.push(value);
                }
            }
            if output.is_empty() {
                Value::Null
            } else {
                Value::Array(output)
            }
        } else {
            self.single(
                input,
                subject,
                operator,
                team_enabled_by_default,
                blackboard_enabled_by_default,
            )
            .await
            .unwrap_or(Value::Null)
        }
    }
    async fn single(
        &self,
        input: Value,
        subject: &str,
        operator: bool,
        team_enabled_by_default: bool,
        blackboard_enabled_by_default: bool,
    ) -> Option<Value> {
        if let Err(error) = wire::validate_request(&input) {
            return Some(wire::failure(Value::Null, error));
        }
        let id = input.get("id").cloned();
        let method = input["method"].as_str().expect("validated method");
        let result = self
            .business_request(
                method,
                input.get("params").cloned().unwrap_or_else(|| json!({})),
                subject,
                operator,
                team_enabled_by_default,
                blackboard_enabled_by_default,
                id.as_ref(),
            )
            .await;
        if result
            .as_ref()
            .err()
            .is_some_and(|error| error.code == wire::STORAGE_ERROR)
            && let Some(runtime) = self.runtime.get()
        {
            runtime.storage_failed();
        }
        id.map(|id| match result {
            Ok(result) => wire::success(id, result),
            Err(error) => wire::failure(id, error),
        })
    }
    #[cfg(test)]
    async fn business(&self, method: &str, params: Value) -> Result<Value, RpcError> {
        self.business_with_subject(method, params, "operator").await
    }

    fn image_upload_owner(&self, subject: &str) -> Result<image_uploads::Owner, RpcError> {
        if !cfg!(any(target_os = "linux", windows)) || self.runtime.get().is_none() {
            return Err(RpcError::new(
                wire::NOT_READY,
                "image uploads are unavailable",
            ));
        }
        let client = Uuid::parse_str(subject).map_err(|_| {
            RpcError::new(
                wire::CLIENT_CLOSED,
                "image upload requires a registered client",
            )
        })?;
        Ok(image_uploads::Owner {
            client,
            clients: self.clients.clone(),
            history: self.history_access.clone(),
            stopping: self.stopping.clone(),
        })
    }

    fn observation_client(clients: &Mutex<ClientRegistry>, subject: &str) -> Result<(), RpcError> {
        let clients = clients.lock().map_err(|_| internal())?;
        if Uuid::parse_str(subject)
            .ok()
            .and_then(|reference| clients.owner_of(reference))
            .is_none()
        {
            return Err(RpcError::new(
                wire::CLIENT_CLOSED,
                "member observation requires a registered client",
            ));
        }
        Ok(())
    }

    #[cfg(test)]
    async fn business_with_subject(
        &self,
        method: &str,
        params: Value,
        subject: &str,
    ) -> Result<Value, RpcError> {
        self.business_with_access(method, params, subject, subject == "operator")
            .await
    }

    #[cfg(test)]
    async fn business_with_access(
        &self,
        method: &str,
        params: Value,
        subject: &str,
        operator: bool,
    ) -> Result<Value, RpcError> {
        self.business_request(
            method,
            params,
            subject,
            operator,
            self.team_enabled_by_default,
            self.blackboard_enabled_by_default,
            None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn business_request(
        &self,
        method: &str,
        params: Value,
        subject: &str,
        operator: bool,
        team_enabled_by_default: bool,
        blackboard_enabled_by_default: bool,
        request_id: Option<&Value>,
    ) -> Result<Value, RpcError> {
        if method.starts_with("job.") {
            let runtime = self.runtime()?;
            // All job operations, including remote cancellation, resolve the
            // durable (session_id, job_id) pair in the same service.
            let jobs = runtime
                .jobs()
                .ok_or_else(|| RpcError::new(wire::NOT_READY, "background jobs are unavailable"))?;
            return jobs.handle(method, params).await;
        }
        match method {
            "system.info" => {
                object::<Empty>(params)?;
                let mut result = self.status();
                result["schema_version"] = json!(
                    self.storage
                        .lock()
                        .map_err(|_| internal())?
                        .schema_version()
                );
                let mut capabilities = vec![
                    "session.create",
                    "session.list",
                    "session.list.page",
                    "session.search",
                    "session.search.page",
                    "session.event.get",
                    "session.get",
                    "session.events",
                    "session.submit",
                    "session.command",
                    "session.stop",
                    "session.resume",
                    "session.state",
                    "session.metadata",
                    "session.archive",
                    "session.delete",
                    "session.restore",
                    "tool.verification.list",
                    "tool.verification.submit",
                    "session.transcript",
                    "job.list",
                    "job.status",
                    "job.output",
                    "job.wait",
                    "job.cancel",
                    "session.export",
                    "session.asset",
                    "approval.list",
                    "approval.window",
                    "approval.inspect",
                    "approval.decide",
                    "question.list",
                    "question.answer",
                    "question.cancel",
                    "provider.info",
                    "provider.catalog",
                    "provider.test",
                    "provider.settings.get",
                    "provider.settings.save",
                    "provider.settings.reset",
                    "session.configuration",
                    "session.skills",
                    "session.skills.read",
                    "session.model.select",
                    "session.prompt.set",
                    "team.get",
                    "team.member.create",
                    "team.member.list",
                    "team.member.stop",
                    "team.member.invoke",
                    "team.message.send",
                    "team.message.list",
                    "session.blackboard.list",
                    "session.plan.get",
                    "tasknode.list",
                ];
                if operator {
                    capabilities.extend([
                        "team.mode.set",
                        "workspace.note.get",
                        "workspace.note.set",
                        "session.blackboard.set",
                        "tool.verification.acknowledge",
                        "session.disk_usage",
                        "session.fork",
                        "approval.session_grant",
                    ]);
                }
                if operator && Self::observation_client(&self.clients, subject).is_ok() {
                    capabilities.extend([team_observation::METHOD, "team.member.observe.steps"]);
                }
                if self.message_wake_ready() {
                    capabilities.push("team.message.wake");
                }
                if self.completion_wake_ready() {
                    capabilities.push("team.completion.wake");
                }
                if self.manual_completion_wake_ready() {
                    capabilities.push("team.manual_completion.wake");
                }
                // Direct write-only credentials need the durable provider
                // settings owner; an old or partial Core must not advertise it.
                if self
                    .runtime
                    .get()
                    .is_some_and(|runtime| runtime.supports_managed_credentials())
                {
                    capabilities.push("provider.settings.credentials");
                }
                if self.member_tools_ready() {
                    capabilities.push("team.member.tools");
                }
                if self.task_invoke_ready() {
                    capabilities.push("team.member.task_invoke");
                }
                if self.runtime.get().is_some() {
                    capabilities.extend([
                        "session.state.window",
                        "session.transcript.window",
                        "session.transcript.preview",
                    ]);
                    if operator {
                        if self.browser_supervisor().is_some() {
                            capabilities.push("browser.control");
                        }
                        capabilities.extend([
                            "session.title.set",
                            "session.permission.set",
                            "session.auto_continue.set",
                        ]);
                        #[cfg(any(all(target_os = "linux", not(target_env = "uclibc")), windows))]
                        {
                            let is_local = self
                                .runtime
                                .get()
                                .is_none_or(|rt| rt.workspace_backend().location().is_local());
                            capabilities.extend(
                                crate::workspace_files::CAPABILITIES.iter().copied().filter(
                                    |cap| is_local || *cap != "workspace.files.open_external",
                                ),
                            );
                        }
                        if self
                            .runtime
                            .get()
                            .is_some_and(|rt| rt.workspace_backend().capabilities().shell)
                        {
                            capabilities.extend([
                                "workspace.terminal.open",
                                "workspace.terminal.input",
                                "workspace.terminal.output",
                                "workspace.terminal.resize",
                                "workspace.terminal.close",
                            ]);
                        }
                    }
                    capabilities.push("session.thinking.set");
                    capabilities.push("session.settings.live");
                    capabilities.push("provider.models.discover");
                    if crate::tools::EXECUTOR_DISCOVERY_SUPPORTED {
                        capabilities.push("tool.executors.discover");
                    }
                }
                if self.plugins.get().is_some() {
                    // The host can only act on an explicit restart after Core
                    // validates this RPC, so advertise the pair together.
                    capabilities.extend(["plugin.status", "plugin.restart"]);
                }
                if self.plugin_registry.get().is_some() {
                    capabilities.extend(crate::plugin_registry::CAPABILITIES);
                    if operator {
                        capabilities.push("provider.auth");
                        if self.runtime.get().is_some() {
                            capabilities.push("provider.quota");
                        }
                    }
                }
                if self.plugin_supervisor.get().is_some() {
                    capabilities.extend(crate::plugin_registry::SUPERVISOR_CAPABILITIES);
                    if operator {
                        capabilities.push("plugin.check");
                    }
                }
                if self.mcp_manager.get().is_some() {
                    capabilities.extend(crate::mcp::MCP_CAPABILITIES);
                }
                if self.runtime.get().is_some() {
                    capabilities.push("session.transcript.artifacts");
                }
                if cfg!(any(target_os = "linux", windows)) && self.runtime.get().is_some() {
                    capabilities.push("session.input.images");
                    result["image_input_limits"] = json!({"version":1,"source":"workspace_path",
                        "formats":["image/png","image/jpeg"],"max_images":crate::images::MAX_IMAGES,
                        "max_image_bytes":crate::images::MAX_IMAGE_BYTES,"max_total_bytes":crate::images::MAX_TOTAL_IMAGE_BYTES,
                        "max_width":crate::images::MAX_IMAGE_SIDE,"max_height":crate::images::MAX_IMAGE_SIDE});
                    capabilities.extend([
                        image_uploads::CAPABILITY,
                        image_uploads::BEGIN,
                        image_uploads::CHUNK,
                        image_uploads::FINISH,
                        image_uploads::STATUS,
                        image_uploads::CANCEL,
                        image_uploads::LIST,
                    ]);
                    result["image_upload_limits"] = image_uploads::limits();
                }
                if self.completion_read_ready() {
                    capabilities.push("team.completion.list");
                    capabilities.push("team.completion.report");
                }
                if self.ingress.get().is_some() {
                    capabilities.push("ingress.info");
                }
                if self.ingress_settings.get().is_some() {
                    capabilities.extend([
                        "ingress.settings.get",
                        "ingress.settings.save",
                        "ingress.settings.reset",
                    ]);
                }
                if self.workspace.get().is_some() {
                    capabilities.extend([
                        "workspace.settings.get",
                        "workspace.settings.save",
                        "workspace.settings.reset",
                    ]);
                }
                if cfg!(any(target_os = "linux", windows))
                    && result["schema_version"].as_u64().is_some_and(|v| v >= 21)
                {
                    capabilities.extend([
                        "workspace.list",
                        "workspace.get",
                        "workspace.archive",
                        "workspace.restore",
                    ]);
                }
                // Harness settings are advertised only when this process
                // actually wired the overlay owner and runtime, so an older or
                // partial Core keeps the settings UI hidden.
                if self.harness.get().is_some() && self.runtime.get().is_some() {
                    capabilities.extend([
                        "harness.settings.get",
                        "harness.settings.save",
                        "harness.settings.reset",
                    ]);
                }
                result["capabilities"] = json!(capabilities);
                result["model_runtime"] = self
                    .runtime
                    .get()
                    .map(|runtime| runtime.configuration_status())
                    .unwrap_or_else(|| json!({"configured":false,"ready":false}));
                let member_tools = self.member_tools_ready();
                let persistence_schema = self
                    .storage
                    .lock()
                    .map(|store| store.schema_version())
                    .unwrap_or(0);
                result["team"] = json!({
                    "single_turn": true,
                    "tools": member_tools,
                    "no_tools": !member_tools,
                    "read_only_tools": member_tools,
                    "member_mutation_tools": if member_tools {
                        json!(crate::team::MEMBER_MUTATING_TOOL_NAMES)
                    } else {
                        json!([])
                    },
                    "member_approval_policy": "command_human",
                    "auto_dispatch": false,
                    "queue_stealing": false,
                    "await": false,
                    "auto_wake": false,
                    "message_wake": self.message_wake_ready(),
                    "completion_wake": self.completion_wake_ready(),
                    "manual_completion_wake": self.manual_completion_wake_ready(),
                    "task_invoke": self.task_invoke_ready(),
                    "persistence": format!("sqlite_v{persistence_schema}"),
                });
                Ok(result)
            }
            "plugin.status" => {
                object::<Empty>(params)?;
                self.plugin_status()
            }
            "plugin.list" => self.dispatch_plugin_registry("plugin.list", params).await,
            "plugin.get" => self.dispatch_plugin_registry("plugin.get", params).await,
            "plugin.inspect" => {
                self.dispatch_plugin_registry("plugin.inspect", params)
                    .await
            }
            "plugin.install" => {
                self.dispatch_plugin_registry("plugin.install", params)
                    .await
            }
            "plugin.uninstall" => {
                self.dispatch_plugin_registry("plugin.uninstall", params)
                    .await
            }
            "plugin.enable" => self.dispatch_plugin_registry("plugin.enable", params).await,
            "plugin.disable" => {
                self.dispatch_plugin_registry("plugin.disable", params)
                    .await
            }
            "plugin.update" => self.dispatch_plugin_registry("plugin.update", params).await,
            "plugin.config.get" => {
                self.dispatch_plugin_registry("plugin.config.get", params)
                    .await
            }
            "plugin.config.set" => {
                self.dispatch_plugin_registry("plugin.config.set", params)
                    .await
            }
            "plugin.check" if operator => {
                self.dispatch_plugin_registry("plugin.check", params).await
            }
            "plugin.start" => self.dispatch_plugin_registry("plugin.start", params).await,
            "plugin.stop" => self.dispatch_plugin_registry("plugin.stop", params).await,
            "plugin.reload" => self.dispatch_plugin_registry("plugin.reload", params).await,
            "plugin.logs" => self.dispatch_plugin_registry("plugin.logs", params).await,
            "capabilities.manifest" => {
                self.dispatch_plugin_registry("capabilities.manifest", params)
                    .await
            }
            "plugin.restart" => {
                // Strict shape: no extra fields, no false, no missing confirm.
                let args: ExplicitPluginRestart = object(params)?;
                if !args.confirm {
                    return Err(RpcError::invalid_params("confirm must be true"));
                }
                if self.plugins.get().is_none() || !self.is_ready() {
                    return Err(RpcError::new(
                        wire::NOT_READY,
                        "plugin restart is not available",
                    ));
                }
                Ok(json!({"accepted":true}))
            }
            "provider.info" => {
                object::<Empty>(params)?;
                Ok(self.runtime()?.configuration_status())
            }
            "provider.catalog" => {
                object::<Empty>(params)?;
                Ok(self.runtime()?.catalog_info())
            }
            "provider.test" => {
                let selection: crate::journal::ModelSelection = object(params)?;
                self.runtime()?.probe_model(selection).await
            }
            "provider.models.discover" => {
                // Strict shape: saved {provider_id} or draft
                // {provider_id, profile, base_url, api_key?}. Unknown fields,
                // env/file references, headers and proxies are rejected.
                let args: crate::providers::discovery::DiscoverModelsParams = object(params)?;
                self.runtime()?.discover_models(args).await
            }
            "tool.executors.discover" => {
                object::<Empty>(params)?;
                Ok(self.runtime()?.discover_executors())
            }
            "mcp.settings.get" => {
                object::<Empty>(params)?;
                let mgr = self
                    .mcp_manager
                    .get()
                    .ok_or_else(|| RpcError::new(wire::NOT_READY, "mcp client is unavailable"))?;
                Ok(mgr.settings_get().await)
            }
            "mcp.settings.save" => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct SaveMcpSettings {
                    expected_revision: u64,
                    servers: Vec<crate::mcp::McpServerSaveInput>,
                }
                let args: SaveMcpSettings = object(params)?;
                let mgr = self
                    .mcp_manager
                    .get()
                    .ok_or_else(|| RpcError::new(wire::NOT_READY, "mcp client is unavailable"))?;
                mgr.settings_save(args.expected_revision, args.servers)
                    .await
            }
            "mcp.settings.reset" => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct ResetMcpSettings {
                    expected_revision: u64,
                }
                let args: ResetMcpSettings = object(params)?;
                let mgr = self
                    .mcp_manager
                    .get()
                    .ok_or_else(|| RpcError::new(wire::NOT_READY, "mcp client is unavailable"))?;
                mgr.settings_reset(args.expected_revision).await
            }
            "mcp.server.refresh" => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct RefreshMcpServer {
                    #[serde(default)]
                    server_id: Option<String>,
                    #[serde(default)]
                    draft: Option<crate::mcp::McpServerSaveInput>,
                }
                let args: RefreshMcpServer = object(params)?;
                let mgr = self
                    .mcp_manager
                    .get()
                    .ok_or_else(|| RpcError::new(wire::NOT_READY, "mcp client is unavailable"))?;
                mgr.refresh_or_probe(args.server_id.as_deref(), args.draft)
                    .await
            }
            "ingress.info" => {
                object::<Empty>(params)?;
                let mut value = self.ingress.get().map(IngressInfo::value).ok_or_else(|| {
                    RpcError::new(wire::NOT_READY, "ingress information is unavailable")
                })?;
                if let Some(state) = self.ingress_settings.get() {
                    value["source"] = json!(state.source.as_str());
                }
                Ok(value)
            }
            "ingress.settings.get" => {
                object::<Empty>(params)?;
                self.ingress_settings_get()
            }
            "ingress.settings.save" => {
                let args: SaveIngressSettings = object(params)?;
                self.ingress_settings_save(args.ingress, args.expected_revision)
                    .await
            }
            "ingress.settings.reset" => {
                let args: ResetIngressSettings = object(params)?;
                self.ingress_settings_reset(args.expected_revision).await
            }
            "workspace.note.get" | "workspace.note.set" => {
                if !operator {
                    return Err(RpcError::new(
                        wire::NOT_FOUND,
                        "workspace notes require an operator ingress",
                    ));
                }
                if method == "workspace.note.get" {
                    object::<Empty>(params)?;
                    self.with_store(|store| {
                        let _lease = store.workspace_gate().observe()?;
                        store
                            .read_workspace_note()
                            .map(|text| crate::workspace_note::view(&text))
                    })
                    .await
                } else {
                    let update: crate::workspace_note::Update = object(params)?;
                    let (_lease, dir) = self
                        .with_store(|store| {
                            Ok((
                                store.workspace_gate().execute()?,
                                store.prepare_workspace_note_dir()?,
                            ))
                        })
                        .await?;
                    // Keep the file tool executor out of every RPC's stack frame.
                    Box::pin(update.save(dir)).await
                }
            }
            "workspace.settings.get" => {
                object::<Empty>(params)?;
                self.workspace_settings_get()
            }
            "workspace.get" | "workspace.list" => {
                if !cfg!(any(target_os = "linux", windows)) {
                    return Err(RpcError::new(
                        wire::NOT_READY,
                        "workspace lifecycle is unsupported on this platform",
                    ));
                }
                if method == "workspace.get" {
                    object::<Empty>(params)?;
                    let mut workspace = self.with_store(|store| store.workspace_info()).await?;
                    if let Some(runtime) = self.runtime.get() {
                        let backend = runtime.workspace_backend();
                        let conn_state = backend.refresh_connection_state().await;
                        workspace["location"] = json!(backend.location().wire_location());
                        workspace["connection_state"] = json!(conn_state);
                        if !backend.location().is_local() {
                            workspace["remote_root"] = json!(backend.location().display_path());
                            workspace["capabilities"] = json!(backend.capabilities());
                            if let Some((remote_state, remote_detail)) = backend.remote_diagnostic()
                            {
                                workspace["remote_state"] = json!(remote_state);
                                if let Some(detail) = remote_detail {
                                    workspace["remote_detail"] = json!(detail);
                                }
                            }
                        }
                    }
                    let (running_session_ids, pending_approval_session_ids) =
                        self.runtime.get().map_or_else(
                            || (Vec::new(), Vec::new()),
                            |runtime| {
                                (
                                    runtime.running_session_ids(),
                                    runtime.pending_approval_session_ids(),
                                )
                            },
                        );
                    Ok(json!({
                        "workspace": workspace,
                        "running_session_ids": running_session_ids,
                        "pending_approval_session_ids": pending_approval_session_ids,
                    }))
                } else {
                    let args: ListWorkspaces = object(params)?;
                    self.with_store(move |store| {
                        let lifecycle = match args.lifecycle.as_deref().unwrap_or("active") {
                            "all" => None,
                            value => Some(value),
                        };
                        store.workspace_list(lifecycle)
                    })
                    .await
                }
            }
            "workspace.archive" | "workspace.restore" => {
                if !cfg!(any(target_os = "linux", windows))
                    || !self.initialized.load(Ordering::SeqCst)
                    || self.stopping.load(Ordering::Acquire)
                    || self
                        .runtime
                        .get()
                        .is_some_and(|r| !r.workspace_management_ready())
                {
                    return Err(RpcError::new(
                        wire::NOT_READY,
                        "workspace management requires a healthy recovered Core",
                    ));
                }
                let args: crate::storage::WorkspaceActionArgs = object(params)?;
                let archived = method == "workspace.archive";
                let runtime = self.runtime.get().cloned();
                let access = self.history_access.clone();
                let actor = subject.to_owned();
                let (response, changed) = self
                    .with_store(move |store| {
                        let transition = store.change_workspace(args, archived, &actor)?;
                        if transition.changed {
                            if let Some(runtime) = runtime {
                                let controls = transition
                                    .sessions
                                    .iter()
                                    .map(|id| {
                                        store
                                            .controls_versioned(*id)
                                            .map(|controls| (*id, controls))
                                    })
                                    .collect::<Result<Vec<_>, _>>()?;
                                runtime.publish_workspace_controls(controls)?;
                            }
                            for session in transition.sessions {
                                access.fence(session)?.commit()?;
                            }
                        }
                        if let Some(guard) = transition.guard {
                            guard.finish()?;
                        }
                        Ok((transition.response, transition.changed))
                    })
                    .await?;
                if changed {
                    let _ = self
                        .events
                        .send(wire::notification("workspace.changed", response.clone()));
                }
                Ok(response)
            }
            "workspace.files.list"
            | "workspace.git.status"
            | "workspace.git.diff"
            | "workspace.git.review"
            | "workspace.git.write"
            | "workspace.files.read"
            | "workspace.files.write"
            | "workspace.files.mkdir"
            | "workspace.files.open_external"
            | "workspace.files.inspect_document" => {
                if !operator {
                    return Err(RpcError::new(
                        wire::NOT_FOUND,
                        "workspace files require an operator ingress",
                    ));
                }
                #[cfg(not(any(all(target_os = "linux", not(target_env = "uclibc")), windows)))]
                {
                    let _ = params;
                    Err(RpcError::new(
                        wire::NOT_READY,
                        "workspace files are unavailable on this platform",
                    ))
                }
                #[cfg(any(all(target_os = "linux", not(target_env = "uclibc")), windows))]
                {
                    let op = crate::workspace_backend::WorkspaceFileOp::from_rpc_method(method)
                        .ok_or_else(internal)?;
                    let runtime = self.runtime()?;
                    let gate = Arc::clone(runtime.workspace_gate());
                    let lease = if op.requires_write_lease() {
                        gate.execute()?
                    } else {
                        gate.observe()?
                    };
                    let writable = gate.is_active();
                    let backend = Arc::clone(runtime.workspace_backend());
                    tokio::task::spawn_blocking(move || {
                        let _lease = lease;
                        backend.workspace_file_op(op, writable, params)
                    })
                    .await
                    .map_err(|_| internal())?
                }
            }
            "browser.control" => {
                if !operator {
                    return Err(RpcError::new(
                        wire::NOT_FOUND,
                        "browser control requires an operator ingress",
                    ));
                }
                self.browser_control(params).await
            }
            "workspace.terminal.open"
            | "workspace.terminal.input"
            | "workspace.terminal.output"
            | "workspace.terminal.resize"
            | "workspace.terminal.close" => {
                if !operator {
                    return Err(RpcError::new(
                        wire::NOT_FOUND,
                        "workspace terminal requires an operator ingress",
                    ));
                }
                let op = crate::workspace_backend::WorkspaceTerminalOp::from_rpc_method(method)
                    .ok_or_else(internal)?;
                let runtime = self.runtime()?;
                let gate = Arc::clone(runtime.workspace_gate());
                let lease = if op.requires_write_lease() {
                    gate.execute()?
                } else {
                    gate.observe()?
                };
                let backend = Arc::clone(runtime.workspace_backend());
                let log_display = (op == crate::workspace_backend::WorkspaceTerminalOp::Open)
                    .then(|| backend.location().display_path());
                let result = tokio::task::spawn_blocking(move || {
                    let _lease = lease;
                    backend.workspace_terminal_op(op, params)
                })
                .await
                .map_err(|_| internal())?;
                if result.is_ok()
                    && let Some(display_path) = log_display
                {
                    log::info!("operator opened workspace terminal on {display_path}");
                }
                result
            }
            "workspace.settings.save" => {
                let args: SaveWorkspaceSettings = object(params)?;
                self.workspace_settings_save(args.workspace_dir, args.expected_revision)
                    .await
            }
            "workspace.settings.reset" => {
                let args: ResetWorkspaceSettings = object(params)?;
                self.workspace_settings_reset(args.expected_revision).await
            }
            "provider.quota" if operator => {
                let runtime = self.runtime()?;
                let registry = runtime.registry();
                let report = registry
                    .quota(object(params)?, tokio_util::sync::CancellationToken::new())
                    .await?;
                if !Arc::ptr_eq(&registry, &runtime.registry()) {
                    return Err(RpcError::new(wire::CONFLICT, "provider settings changed"));
                }
                Ok(report)
            }
            "provider.auth" if operator => {
                let registry = self
                    .plugin_registry
                    .get()
                    .ok_or_else(|| RpcError::new(wire::NOT_READY, "oauth_plugin_unavailable"))?;
                crate::providers::plugin::provider_auth(
                    registry,
                    params,
                    self.runtime.get().map(|runtime| runtime.registry()),
                    tokio_util::sync::CancellationToken::new(),
                )
                .await
            }
            "provider.settings.get" => {
                object::<Empty>(params)?;
                self.runtime()?.provider_settings_get().await
            }
            "provider.settings.save" => {
                let args: SaveProviderSettings = object(params)?;
                self.runtime()?.provider_settings_save_request(args).await
            }
            "provider.settings.reset" => {
                let args: ResetProviderSettings = object(params)?;
                self.runtime()?
                    .provider_settings_reset(args.expected_revision)
                    .await
            }
            "harness.settings.get" => {
                object::<Empty>(params)?;
                self.harness_settings_get().await
            }
            "harness.settings.save" => {
                let args = harness_save_args(params)?;
                self.harness_settings_save(args.settings, args.expected_revision)
                    .await
            }
            "harness.settings.reset" => {
                let args: ResetHarnessSettings = object(params)?;
                self.harness_settings_reset(args.expected_revision).await
            }
            "session.configuration" => {
                let args: SessionId = object(params)?;
                self.runtime()?.session_configuration(args.session_id).await
            }
            "session.skills" => {
                let args: SessionId = object(params)?;
                self.runtime()?.skill_catalog(args.session_id).await
            }
            "session.skills.read" => {
                let args: SkillRead = object(params)?;
                self.runtime()?.skill_read(args.session_id, args.id).await
            }
            "session.model.select" => {
                let args: SelectModel = object(params)?;
                self.runtime()?
                    .select_model(args.session_id, args.operation_id, args.selection)
                    .await
            }
            "session.permission.set" => {
                if !operator {
                    return Err(RpcError::new(
                        wire::NOT_READY,
                        "session permission requires an operator ingress",
                    ));
                }
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct SetPermission {
                    session_id: Uuid,
                    operation_id: Uuid,
                    expected_revision: u64,
                    mode: crate::permission::PermissionMode,
                    #[serde(default)]
                    confirm_dangerous: bool,
                }
                let args: SetPermission = object(params)?;
                self.runtime()?
                    .set_permission_mode(
                        args.session_id,
                        args.operation_id,
                        args.expected_revision,
                        args.mode,
                        args.confirm_dangerous,
                    )
                    .await
            }
            "session.thinking.set" => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct SetThinking {
                    session_id: Uuid,
                    operation_id: Uuid,
                    expected_revision: u64,
                    level: Option<String>,
                }
                if params.get("level").is_none() {
                    return Err(RpcError::invalid_params(
                        "level is required; pass null to inherit",
                    ));
                }
                let args: SetThinking = object(params)?;
                self.runtime()?
                    .set_thinking_level(
                        args.session_id,
                        args.operation_id,
                        args.expected_revision,
                        args.level,
                    )
                    .await
            }
            "session.prompt.set" => {
                if params.get("prompt").is_none() {
                    return Err(RpcError::invalid_params(
                        "prompt must be explicitly supplied, or null to inherit",
                    ));
                }
                let args: SetPrompt = object(params)?;
                self.runtime()?
                    .set_prompt_with_mode(
                        args.session_id,
                        args.operation_id,
                        args.prompt,
                        args.mode,
                    )
                    .await
            }
            "session.command" => {
                let args: UserCommandRequest = object(params)?;
                let command = crate::commands::parse(&args.command)?
                    .ok_or_else(|| RpcError::invalid_params("expected an explicit user command"))?;
                match command {
                    crate::commands::UserCommand::Stop => {
                        let state = self
                            .runtime()?
                            .stop(args.session_id, StopMode::Boundary)
                            .await?;
                        Ok(
                            json!({"command":"/stop","control_only":true,"queued":false,"state":state}),
                        )
                    }
                    crate::commands::UserCommand::Compact => {
                        self.runtime()?.request_compact(args.session_id).await
                    }
                    crate::commands::UserCommand::Skill { selector } => {
                        let runtime = self.runtime()?;
                        runtime
                            .clone()
                            .select_skill(args.session_id, selector)
                            .await
                    }
                }
            }
            "session.submit" => {
                let args: SubmitInput = object(params)?;
                if crate::commands::parse(&args.text)?.is_some() {
                    return Err(RpcError::invalid_params(
                        "control commands use session.command and are never enqueued",
                    ));
                }
                let owner = if args
                    .images
                    .iter()
                    .any(|source| matches!(source, crate::images::InputImageSource::Upload(_)))
                {
                    Some(self.image_upload_owner(subject)?)
                } else {
                    None
                };
                self.runtime()?
                    .submit_attachment_sources(
                        args.session_id,
                        args.operation_id,
                        args.text,
                        args.images,
                        owner,
                    )
                    .await
            }
            image_uploads::BEGIN => {
                let owner = self.image_upload_owner(subject)?;
                let args: image_uploads::BeginArgs = object(params)?;
                let request = args.request()?;
                // The blocking Begin may complete even if its HTTP waiter is dropped.
                self.history_access
                    .start_image_upload_sweeper(self.stopping.clone());
                let store = self.storage.clone();
                tokio::task::spawn_blocking(move || {
                    let store = store.lock().map_err(|_| internal())?;
                    store.require_image_upload_session(request.session_id)?;
                    owner.begin(request, args, || {
                        if store.image_upload_was_used(request.upload_id)? {
                            return Err(image_uploads::unavailable());
                        }
                        Ok(())
                    })
                })
                .await
                .map_err(|_| internal())?
            }
            image_uploads::LIST => {
                let _: Empty = object(params)?;
                self.image_upload_owner(subject)?.list()
            }
            image_uploads::CHUNK => self.image_upload_owner(subject)?.chunk(object(params)?),
            image_uploads::FINISH | image_uploads::STATUS | image_uploads::CANCEL => {
                let owner = self.image_upload_owner(subject)?;
                let request = object::<image_uploads::Request>(params)?.validate()?;
                match method {
                    image_uploads::FINISH => owner.finish(request).await,
                    image_uploads::STATUS => owner.status(request),
                    _ => owner.cancel(request),
                }
            }
            "session.stop" => {
                let args: StopSession = object(params)?;
                self.runtime()?
                    .stop(args.session_id, args.mode.unwrap_or(StopMode::Boundary))
                    .await
            }
            "session.resume" => {
                let args: ResumeSession = object(params)?;
                let result = self
                    .runtime()?
                    .resume(args.session_id, args.reset_budget)
                    .await?;
                self.notify_team_session(args.session_id);
                Ok(result)
            }
            "session.archive" | "session.delete" | "session.restore" => {
                let args: SessionOperation = object(params)?;
                let action = match method {
                    "session.archive" => crate::journal::SessionAction::Archive,
                    "session.delete" => crate::journal::SessionAction::Delete,
                    _ => crate::journal::SessionAction::Restore,
                };
                self.runtime()?
                    .lifecycle(args.session_id, args.operation_id, action)
                    .await
            }
            "tool.verification.list" => {
                let args: SessionId = object(params)?;
                self.runtime()?.verification_state(args.session_id).await
            }
            "tool.verification.acknowledge" => {
                if !operator {
                    return Err(RpcError::new(
                        wire::NOT_FOUND,
                        "tool outcome acknowledgement unavailable",
                    ));
                }
                let args: AcknowledgeEffect = object(params)?;
                self.runtime()?
                    .acknowledge_unknown_effect(
                        args.session_id,
                        args.operation_id,
                        args.call_id,
                        args.primary_event_id,
                    )
                    .await
            }
            "tool.verification.submit" => {
                let args: VerifyEffect = object(params)?;
                self.runtime()?
                    .verify_effect(
                        args.session_id,
                        args.operation_id,
                        args.call_id,
                        args.resolution,
                        args.evidence,
                    )
                    .await
            }
            "session.metadata" => {
                let args: SessionId = object(params)?;
                self.with_store(move |store| {
                    let metadata = store.session_metadata(args.session_id)?;
                    let archived_at = store.archive_fields(args.session_id, metadata.lifecycle)?;
                    let mut value = serde_json::to_value(metadata).map_err(|_| internal())?;
                    if let Some(at) = archived_at {
                        value["archived_at"] = json!(at);
                    }
                    Ok(value)
                })
                .await
            }
            "session.state" => {
                let args: ReadSessionState = object(params)?;
                self.runtime()?
                    .state_for_client(args.session_id, args.window, operator)
                    .await
            }
            "session.transcript" => {
                let args: ReadEvents = object(params)?;
                if args.window {
                    return Err(RpcError::invalid_params(
                        "window is only supported by session.events",
                    ));
                }
                let runtime = self.runtime()?;
                let limit = args.limit.unwrap_or(32);
                match args.cursor()? {
                    JournalCursor::After(after) => {
                        runtime
                            .transcript_after(args.session_id, after, limit, operator)
                            .await
                    }
                    JournalCursor::Tail => {
                        runtime
                            .transcript_older(args.session_id, None, limit, operator)
                            .await
                    }
                    JournalCursor::Before(before) => {
                        runtime
                            .transcript_older(args.session_id, Some(before), limit, operator)
                            .await
                    }
                }
            }
            "session.transcript.preview" => {
                let args: ReadTranscriptPreview = object(params)?;
                let section = match (args.section, args.tool_call_index) {
                    (TranscriptSection::Body, None) => {
                        crate::runtime::TranscriptPreviewSection::Body
                    }
                    (TranscriptSection::Thinking, None) => {
                        crate::runtime::TranscriptPreviewSection::Thinking
                    }
                    (TranscriptSection::ToolArguments, Some(index)) if index < 64 => {
                        crate::runtime::TranscriptPreviewSection::ToolArguments(index)
                    }
                    _ => {
                        return Err(RpcError::invalid_params(
                            "tool_call_index must be 0..63 for tool_arguments and omitted otherwise",
                        ));
                    }
                };
                use crate::runtime::TranscriptPreviewCursor;
                let cursor = match (args.before_byte, args.from_byte) {
                    (Some(byte), None) => TranscriptPreviewCursor::Before(byte),
                    (None, Some(byte)) => TranscriptPreviewCursor::From(byte),
                    (None, None) => TranscriptPreviewCursor::Default,
                    _ => {
                        return Err(RpcError::invalid_params(
                            "before_byte and from_byte are mutually exclusive",
                        ));
                    }
                };
                self.runtime()?
                    .transcript_preview(args.session_id, args.event_id, section, cursor, operator)
                    .await
            }
            "session.export" => {
                let args: ExportSession = object(params)?;
                self.exports()?
                    .export(
                        args.session_id,
                        args.operation_id.unwrap_or_else(Uuid::new_v4),
                        args.format,
                    )
                    .await
            }
            "session.asset" => {
                use base64::Engine;
                let args: ReadAsset = object(params)?;
                Storage::validate_asset_reference(&args.reference)?;
                let limit = args.limit.unwrap_or(49152);
                if !(1..=65536).contains(&limit) {
                    return Err(RpcError::invalid_params(
                        "asset page limit must be 1..65536",
                    ));
                }
                if let Some(id) = args.export_id {
                    return self
                        .exports()?
                        .read(
                            args.session_id,
                            id,
                            args.reference,
                            args.offset.unwrap_or(0),
                            limit,
                        )
                        .await;
                }
                let store = self.storage.clone();
                tokio::task::spawn_blocking(move || {
                    let authorize =
                        |store: &Storage| store.get_session(args.session_id).map(|_| ());
                    let assets = {
                        let store = store.lock().map_err(|_| internal())?;
                        authorize(&store)?;
                        store.workspace_assets()
                    };
                    let offset = args.offset.unwrap_or(0);
                    let page = assets.requested_page(&args.reference, offset, limit);
                    {
                        // Re-verify session visibility after releasing the lock.
                        let store = store.lock().map_err(|_| internal())?;
                        authorize(&store)?;
                    }
                    let (page, bytes) = page?;
                    let end = offset + page.len() as u64;
                    Ok(
                        json!({"data_base64":base64::engine::general_purpose::STANDARD.encode(page),
                        "next_offset":end,"eof":end==bytes,"bytes":bytes}),
                    )
                })
                .await
                .map_err(|_| internal())?
            }
            "approval.list" => {
                let args: SessionId = object(params)?;
                self.runtime()?.approvals(args.session_id).await
            }
            "approval.window" => {
                let args: ApprovalWindow = object(params)?;
                if let Some(id) = args.approval_id {
                    if args.history || args.before.is_some() {
                        return Err(RpcError::invalid_params(
                            "approval_id cannot be combined with history",
                        ));
                    }
                    return self.runtime()?.approval_status(args.session_id, id).await;
                }
                let before = match args.before {
                    Some(raw) if args.history => Some(
                        raw.parse::<i64>()
                            .ok()
                            .filter(|n| *n > 0 && n.to_string() == raw)
                            .ok_or_else(|| {
                                RpcError::invalid_params("invalid approval history cursor")
                            })?,
                    ),
                    Some(_) => return Err(RpcError::invalid_params("before requires history")),
                    None => None,
                };
                self.runtime()?
                    .approval_window(args.session_id, args.history, before)
                    .await
            }
            "approval.inspect" => {
                if !operator {
                    return Err(RpcError::new(
                        wire::NOT_FOUND,
                        "approval inspection unavailable",
                    ));
                }
                let args: ApprovalInspect = object(params)?;
                match (args.approval_id, args.evaluation_id) {
                    (Some(id), None) => self.runtime()?.inspect_approval(args.session_id, id).await,
                    (None, Some(id)) => {
                        self.runtime()?
                            .inspect_approval_evaluation(args.session_id, id)
                            .await
                    }
                    _ => Err(RpcError::invalid_params(
                        "exactly one approval_id or evaluation_id is required",
                    )),
                }
            }
            "approval.decide" => {
                let args: ApprovalDecision = object(params)?;
                if args.remember_session && !operator {
                    return Err(RpcError::new(wire::NOT_FOUND, "session grant unavailable"));
                }
                let runtime = self.runtime()?;
                if args.summary || args.remember_session {
                    runtime
                        .approve_with_options(
                            args.session_id,
                            args.approval_id,
                            args.approved,
                            args.reason,
                            args.summary,
                            args.remember_session,
                        )
                        .await
                } else {
                    runtime
                        .approve(
                            args.session_id,
                            args.approval_id,
                            args.approved,
                            args.reason,
                        )
                        .await
                }
            }
            "question.list" => {
                let args: QuestionList = object(params)?;
                self.runtime()?
                    .questions(args.session_id, args.limit.unwrap_or(50))
                    .await
            }
            "question.answer" => {
                let args: QuestionAnswer = object(params)?;
                self.runtime()?
                    .answer_question(
                        args.session_id,
                        args.question_id,
                        args.operation_id,
                        json!({"text":args.text,"option_ids":args.option_ids}),
                    )
                    .await
            }
            "question.cancel" => {
                let args: QuestionCancel = object(params)?;
                self.runtime()?
                    .cancel_question(args.session_id, args.question_id)
                    .await
            }
            "team.completion.list" => {
                if !self.completion_read_ready() {
                    return Err(RpcError::new(
                        wire::NOT_READY,
                        "team completion history is not ready",
                    ));
                }
                let args: ListTeamCompletions = object(params)?;
                let limit = args.limit.unwrap_or(50);
                let completions = self
                    .with_store(move |store| store.completion_list(args.session_id, limit))
                    .await?;
                serde_json::to_value(completions).map_err(|_| internal())
            }
            "team.completion.report" => {
                if !self.completion_read_ready() {
                    return Err(RpcError::new(
                        wire::NOT_READY,
                        "team completion history is not ready",
                    ));
                }
                let args: CompletionReportRequest = object(params)?;
                let report = self
                    .with_store(move |store| {
                        store.completion_report(args.session_id, args.completion_id)
                    })
                    .await?;
                let (untrusted_report, report_truncated) = match report {
                    Some((text, truncated)) => (Some(text), truncated),
                    None => (None, false),
                };
                Ok(json!({
                    "untrusted_report": untrusted_report,
                    "report_truncated": report_truncated,
                }))
            }
            "session.title.set" => {
                if !operator {
                    return Err(RpcError::new(
                        wire::NOT_READY,
                        "session title editing requires an operator ingress",
                    ));
                }
                let args: crate::runtime::SetSessionTitle = object(params)?;
                self.runtime()?.set_session_title(args).await
            }
            "team.mode.set" => {
                if !operator {
                    return Err(RpcError::new(
                        wire::NOT_READY,
                        "team mode requires an operator ingress",
                    ));
                }
                let args: SetTeamMode = object(params)?;
                let result = if let Some(runtime) = self.runtime.get() {
                    runtime
                        .set_session_team_mode(args.session_id, args.enabled)
                        .await?
                } else {
                    self.with_store(move |store| {
                        RuntimeService::set_team_mode_without_runtime(
                            store,
                            args.session_id,
                            args.enabled,
                        )
                    })
                    .await?
                };
                if result["changed"] == true {
                    self.emit_team_activity(
                        args.session_id,
                        "mode",
                        None,
                        None,
                        None,
                        None,
                        if args.enabled { "enabled" } else { "disabled" },
                    );
                }
                Ok(result)
            }
            team_observation::METHOD => {
                if !operator {
                    return Err(RpcError::new(
                        wire::NOT_READY,
                        "member observation requires an operator ingress",
                    ));
                }
                Self::observation_client(&self.clients, subject)?;
                let args: team_observation::Request = object(params)?;
                let clients = self.clients.clone();
                let subject = subject.to_owned();
                self.with_store(move |store| {
                    let observation = store.observe_team_member(args)?;
                    let result = serde_json::to_value(observation).map_err(|_| internal())?;
                    // The client may have closed while the storage read was in flight.
                    Self::observation_client(&clients, &subject)?;
                    Ok(result)
                })
                .await
            }
            "team.get" => {
                let args: TeamGet = object(params)?;
                let mut view = self
                    .with_store(move |store| {
                        store.team_view_with_board_window(args.session_id, args.board_window)
                    })
                    .await?;
                view.capabilities.auto_dispatch = false;
                view.capabilities.tools = self.member_tools_ready();
                view.capabilities.message_wake = self.message_wake_ready();
                view.capabilities.completion_wake = self.completion_wake_ready();
                view.capabilities.manual_completion_wake = self.manual_completion_wake_ready();
                view.capabilities.task_invoke = self.task_invoke_ready();
                let budget = board_result_limit(request_id)?;
                if serde_json::to_vec(&view).map_err(|_| internal())?.len() > budget {
                    // Other team fields can leave less than a normal board page.
                    view.board = crate::team::BoardView::default();
                    let empty_board = serde_json::to_vec(&view.board)
                        .map_err(|_| internal())?
                        .len();
                    let metadata =
                        serde_json::to_vec(&view).map_err(|_| internal())?.len() - empty_board;
                    let available = budget.saturating_sub(metadata);
                    if available < empty_board + br#","next_key":"""#.len() {
                        return Err(RpcError::new(
                            wire::RESPONSE_TOO_LARGE,
                            "team metadata exceeds the response frame",
                        ));
                    }
                    view.board = match self
                        .with_store(move |store| {
                            store.board_page_with_limit(args.session_id, Some(""), available)
                        })
                        .await
                    {
                        Ok(page) => page,
                        Err(error) if error.code == wire::RESPONSE_TOO_LARGE => {
                            crate::team::BoardView {
                                next_key: Some(String::new()),
                                ..Default::default()
                            }
                        }
                        Err(error) => return Err(error),
                    };
                }
                serde_json::to_value(view).map_err(|_| internal())
            }
            "team.member.create" => {
                let args: CreateTeamMember = object(params)?;
                if let Some(role) = args.role.as_deref()
                    && !matches!(role, "member" | "worker")
                {
                    return Err(RpcError::invalid_params(
                        "created team members must use role member",
                    ));
                }
                if let Some(selection) = &args.model_selection {
                    self.runtime()?.validate_selection_with_thinking(
                        selection,
                        args.thinking_level.as_deref(),
                    )?;
                } else if let Some(level) = args.thinking_level.as_deref() {
                    let runtime = self.runtime()?;
                    let session_id = args.session_id;
                    let inherited = self
                        .with_store(move |store| Ok(store.session_metadata(session_id)?.selection))
                        .await?
                        .or_else(|| runtime.default_selection())
                        .ok_or_else(|| {
                            RpcError::new(
                                wire::NOT_READY,
                                "no active model selection to validate thinking_level",
                            )
                        })?;
                    runtime.validate_selection_with_thinking(&inherited, Some(level))?;
                }
                let member = self
                    .with_store(move |store| {
                        store.create_member_with_options(
                            args.session_id,
                            &args.name,
                            args.model_selection.as_ref(),
                            args.thinking_level.as_deref(),
                            &args.context,
                            args.read_only,
                            crate::team::MAX_TEAM_MEMBERS,
                        )
                    })
                    .await?;
                self.notify_team_session(args.session_id);
                serde_json::to_value(member).map_err(|_| internal())
            }
            "team.member.list" => {
                let args: SessionId = object(params)?;
                let members = self
                    .with_store(move |store| store.members(args.session_id))
                    .await?;
                serde_json::to_value(members).map_err(|_| internal())
            }
            "team.member.stop" => {
                let args: TeamMemberRef = object(params)?;
                let session_id = args.session_id;
                let member_id = args.member_id;
                let runs = self.team_runs.clone();
                let (member, changed) = self
                    .with_store(move |store| {
                        runs.with_terminal_gate(|| {
                            let outcome = store.stop_member_with_change(session_id, member_id)?;
                            // A registered invocation may not yet have a durable run row.
                            runs.cancel_member(session_id, member_id);
                            Ok(outcome)
                        })
                    })
                    .await?;
                if changed {
                    self.emit_team_activity(
                        session_id,
                        "completion",
                        None,
                        None,
                        None,
                        Some(member_id),
                        "stopped",
                    );
                    self.team_runs.notify_changed();
                    self.notify_team_session(session_id);
                    // The settlement input is already committed with the stop.
                    // Waking is best-effort so an unavailable runtime cannot make
                    // the stop itself fail.
                    if let Ok(runtime) = self.runtime() {
                        let _ = runtime.notify_team_input(session_id).await;
                    }
                }
                serde_json::to_value(member).map_err(|_| internal())
            }
            "team.message.send" => {
                let args: SendTeamMessage = object(params)?;
                let session_id = args.session_id;
                let outcome = self
                    .with_store(move |store| {
                        store.send_message_with_operation(
                            args.session_id,
                            args.sender_member_id,
                            args.recipient_member_id,
                            &args.content,
                            args.operation_id,
                        )
                    })
                    .await?;
                if outcome.inserted {
                    self.emit_team_activity(
                        session_id,
                        "message",
                        None,
                        None,
                        None,
                        outcome.message.member_id,
                        "delivered",
                    );
                }
                if outcome.leader_directed {
                    if let Some(runtime) = self.runtime.get() {
                        let notified = if outcome.inserted {
                            runtime.notify_team_message(session_id).await
                        } else {
                            runtime.notify_team_input(session_id).await
                        };
                        if let Err(error) = notified {
                            // A failed hint does not undo the message/input commit.
                            log::warn!("team message committed but wake notify failed: {error}");
                        }
                    }
                } else {
                    self.notify_team_session(session_id);
                }
                serde_json::to_value(outcome.message).map_err(|_| internal())
            }
            "team.message.list" => {
                let args: ListTeamMessages = object(params)?;
                let limit = args.limit.unwrap_or(100);
                const LIST_FRAME_BUDGET_BYTES: usize = crate::wire::MAX_FRAME_BYTES / 2;
                const SINGLE_MESSAGE_MAX_BYTES: usize = LIST_FRAME_BUDGET_BYTES - 64;
                let messages = self
                    .with_store(move |store| {
                        let all = store
                            .messages(args.session_id, args.member_id, limit)?
                            .into_iter()
                            .map(|message| {
                                let (run_id, receipt) = store.message_receipt(message.id)?;
                                let mut value =
                                    serde_json::to_value(message).map_err(|_| internal())?;
                                if let Some(run_id) = run_id {
                                    value["run_id"] = json!(run_id);
                                    value["injected_at"] = json!(receipt);
                                } else if let Some(step_id) = receipt {
                                    value["consumed_by"] = json!(step_id);
                                }
                                Ok(value)
                            })
                            .collect::<Result<Vec<_>, RpcError>>()?;
                        let mut kept_rev = Vec::with_capacity(all.len());
                        let mut used_bytes = 2usize;
                        for mut value in all.into_iter().rev() {
                            let mut row_bytes = serde_json::to_vec(&value)
                                .map(|b| b.len())
                                .unwrap_or(usize::MAX);
                            if row_bytes > SINGLE_MESSAGE_MAX_BYTES
                                && let Some(content) = value
                                    .get("content")
                                    .and_then(Value::as_str)
                                    .map(str::to_owned)
                            {
                                value["content_truncated"] = json!(true);
                                value["content"] = json!("");
                                let overhead = serde_json::to_vec(&value)
                                    .map(|b| b.len())
                                    .unwrap_or(SINGLE_MESSAGE_MAX_BYTES);
                                let content_budget =
                                    SINGLE_MESSAGE_MAX_BYTES.saturating_sub(overhead) + 2;
                                // Keep `member_message_completion` payloads valid JSON
                                // by shrinking only `untrusted_report` when possible.
                                let compacted = serde_json::from_str::<Value>(&content)
                                    .ok()
                                    .and_then(|mut parsed| {
                                        let obj = parsed.as_object_mut()?;
                                        if obj.get("kind").and_then(Value::as_str)
                                            != Some("member_message_completion")
                                        {
                                            return None;
                                        }
                                        let report = obj
                                            .get("untrusted_report")
                                            .and_then(Value::as_str)
                                            .map(str::to_owned)?;
                                        obj.insert("untrusted_report".into(), json!(""));
                                        obj.insert(
                                            "untrusted_report_truncated".into(),
                                            json!(true),
                                        );
                                        let base_str = serde_json::to_string(&*obj).ok()?;
                                        let base_outer =
                                            crate::team::json_string_encoded_len(&base_str);
                                        // Double-escaping expands report at most 2x beyond single escape.
                                        let inner_budget = content_budget
                                            .saturating_sub(base_outer)
                                            .saturating_sub(64)
                                            / 2;
                                        let (clipped, _) =
                                            crate::team::truncate_str_to_json_encoded_len(
                                                &report,
                                                inner_budget,
                                            );
                                        obj.insert("untrusted_report".into(), json!(clipped));
                                        let candidate = serde_json::to_string(&*obj).ok()?;
                                        (crate::team::json_string_encoded_len(&candidate)
                                            <= content_budget)
                                            .then_some(candidate)
                                    });
                                let final_content = match compacted {
                                    Some(json_notice) => json_notice,
                                    None => crate::team::truncate_str_to_json_encoded_len(
                                        &content,
                                        content_budget,
                                    )
                                    .0
                                    .to_owned(),
                                };
                                value["content"] = json!(final_content);
                                row_bytes = serde_json::to_vec(&value)
                                    .map(|b| b.len())
                                    .unwrap_or(usize::MAX);
                            }
                            if !kept_rev.is_empty()
                                && used_bytes.saturating_add(row_bytes + 1)
                                    > LIST_FRAME_BUDGET_BYTES
                            {
                                break;
                            }
                            used_bytes = used_bytes.saturating_add(row_bytes + 1);
                            kept_rev.push(value);
                        }
                        kept_rev.reverse();
                        Ok(kept_rev)
                    })
                    .await?;
                Ok(Value::Array(messages))
            }
            "session.blackboard.list" => {
                let args: SessionId = object(params)?;
                let board = self
                    .with_store(move |store| store.observe_blackboard(args.session_id))
                    .await?;
                serde_json::to_value(board).map_err(|_| internal())
            }
            "session.blackboard.set" => {
                if !operator {
                    return Err(RpcError::new(
                        wire::NOT_READY,
                        "blackboard mode requires an operator ingress",
                    ));
                }
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct SetBlackboard {
                    session_id: Uuid,
                    #[serde(default)]
                    enabled: Option<bool>,
                    #[serde(default)]
                    content: Option<String>,
                }
                let args: SetBlackboard = object(params)?;
                if args.enabled.is_none() && args.content.is_none() {
                    return Err(RpcError::invalid_params(
                        "session.blackboard.set requires enabled or content",
                    ));
                }
                let session_id = args.session_id;
                let next_enabled = args.enabled;
                let next_content = args.content;
                let (board, changed) = self
                    .with_store(move |store| {
                        let mut changed = false;
                        if let Some(enabled) = next_enabled {
                            let (previous, current) =
                                store.set_blackboard_mode(session_id, enabled)?;
                            changed |= previous != current;
                        }
                        let board = if let Some(content) = next_content {
                            changed = true;
                            store.write_blackboard_file(session_id, &content)?
                        } else {
                            store.blackboard(session_id)?
                        };
                        Ok((board, changed))
                    })
                    .await?;
                if changed {
                    let _ = self.events.send(wire::notification(
                        "session.blackboard.changed",
                        json!({"session_id": session_id, "enabled": board.enabled}),
                    ));
                }
                let mut value = serde_json::to_value(board).map_err(|_| internal())?;
                if let Some(obj) = value.as_object_mut() {
                    obj.insert("changed".into(), json!(changed));
                }
                Ok(value)
            }
            "session.auto_continue.set" => {
                if !operator {
                    return Err(RpcError::new(
                        wire::NOT_READY,
                        "auto_continue control requires an operator ingress",
                    ));
                }
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct SetAutoContinue {
                    session_id: Uuid,
                    action: crate::runtime::auto_continue_tools::ControlAction,
                }
                let args: SetAutoContinue = object(params)?;
                self.runtime()?
                    .set_auto_continue(args.session_id, args.action)
                    .await
            }
            "tasknode.list" | "session.plan.get" => {
                let args: SessionId = object(params)?;
                let plan = self
                    .with_store(move |store| store.plan(args.session_id))
                    .await?;
                serde_json::to_value(plan).map_err(|_| internal())
            }
            "team.member.invoke" => {
                let args: InvokeTeamMember = object(params)?;
                if !crate::team::valid_message(&args.input) {
                    return Err(RpcError::invalid_params(
                        "member input must be nonblank and at most 256 KiB",
                    ));
                }
                let task_id = args.task_id;
                if task_id.is_some() && !self.task_invoke_ready() {
                    return Err(RpcError::new(
                        wire::NOT_READY,
                        "task-linked member invocation is not ready",
                    ));
                }
                let tools = args.tools;
                if tools && !self.member_tools_ready() {
                    return Err(RpcError::new(wire::NOT_READY, "member tools are not ready"));
                }
                let runtime = self.runtime.get().cloned().ok_or_else(|| {
                    RpcError::new(wire::NOT_READY, "model runtime is not configured")
                })?;
                let session = args.session_id;
                let member_id = args.member_id;
                let input = args.input;
                let store = self.storage.clone();
                let (member, session_selection, history) = tokio::task::spawn_blocking(move || {
                    let store = store.lock().map_err(|_| internal())?;
                    let member = store.member(session, member_id)?;
                    let session_selection = store.session_metadata(session)?.selection;
                    let history = store.member_history(session, member_id)?;
                    Ok::<_, RpcError>((member, session_selection, history))
                })
                .await
                .map_err(|_| internal())??;
                if member.role == crate::team::MEMBER_ROLE_LEADER {
                    return Err(RpcError::new(
                        wire::CONFLICT,
                        "the leader is driven by the session runtime, not team.member.invoke",
                    ));
                }
                if member.status != crate::team::MEMBER_STATUS_ACTIVE {
                    return Err(RpcError::new(wire::CONFLICT, "team member is stopped"));
                }
                let selection = member
                    .model_selection
                    .clone()
                    .or(session_selection)
                    .or_else(|| runtime.default_selection())
                    .ok_or_else(|| {
                        RpcError::new(wire::NOT_READY, "member has no available model selection")
                    })?;
                let model = runtime.resolve_member_model(
                    &selection,
                    member.thinking_level.as_deref(),
                    tools,
                )?;
                let settings = runtime.live_settings();
                settings.validate()?;
                let limits = tools
                    .then(|| serde_json::to_value(&settings))
                    .transpose()
                    .map_err(|_| internal())?;
                let (system, member_instructions) =
                    runtime.member_system_prompt(&member, tools).await?;
                let mut messages = Vec::with_capacity(history.len() + 2);
                messages.push(json!({"role":"system","content":system}));
                for message in &history {
                    messages.push(json!({"role":message.role,"content":message.content}));
                }
                messages.push(json!({"role":"user","content":input}));
                // Starting a run persists its input in the member's history.
                // Reject an oversized single turn before it can block later turns.
                let (model, single_request) = if tools {
                    (model, None)
                } else {
                    let (model, body) = runtime.prepare_member_turn(model, &messages, &settings)?;
                    (model, Some(body))
                };
                let run_id = Uuid::new_v4();
                let token = CancellationToken::new();
                if !self
                    .team_runs
                    .register(run_id, session, member_id, None, token.clone())
                {
                    return Err(RpcError::new(wire::NOT_READY, "team runtime is stopping"));
                }
                let store = self.storage.clone();
                let selection_for_run = selection.clone();
                let input_for_run = input.clone();
                let started = tokio::task::spawn_blocking(move || {
                    let mut store = store.lock().map_err(|_| internal())?;
                    if let Some(limits) = limits.as_ref() {
                        store.start_member_tool_run_with_id(
                            session,
                            run_id,
                            member_id,
                            Some(&selection_for_run),
                            &input_for_run,
                            task_id,
                            None,
                            limits,
                        )
                    } else {
                        store.start_member_run_with_id(
                            session,
                            run_id,
                            member_id,
                            Some(&selection_for_run),
                            &input_for_run,
                            task_id,
                            None,
                        )
                    }
                })
                .await
                .map_err(|_| internal())?;
                let started = match started {
                    Ok(run) => run,
                    Err(error) => {
                        self.team_runs.unregister(run_id);
                        return Err(error);
                    }
                };
                debug_assert_eq!(started.id, run_id);
                self.emit_team_activity(
                    session,
                    "run",
                    None,
                    Some(run_id),
                    started.task_id,
                    Some(member_id),
                    "running",
                );
                let result = if let Some(body) = single_request {
                    runtime
                        .send_member_turn(
                            session,
                            run_id,
                            member_id,
                            (model, body),
                            &settings,
                            token.clone(),
                        )
                        .await
                        .map(|(resolved, completion)| (resolved, completion, None))
                        .map_err(|error| (error, None))
                } else {
                    Box::pin(runtime.member_tool_loop_with_cancel(
                        self.team_runs.clone(),
                        session,
                        run_id,
                        &member,
                        model,
                        settings,
                        messages,
                        member_instructions,
                        token.clone(),
                        None,
                    ))
                    .await
                    .map(|success| (success.resolved, success.completion, Some(success.progress)))
                    .map_err(|failure| (failure.error, Some(failure.progress)))
                };
                if token.is_cancelled() || !self.team_runs.is_accepting() {
                    let store = self.storage.clone();
                    let (run, completion_id) = tokio::task::spawn_blocking(move || {
                        let store = store.lock().map_err(|_| internal())?;
                        let run = store.run_by_id(session, run_id, member_id)?;
                        let completion_id =
                            store.completion_id_for_run(session, run_id, member_id)?;
                        Ok::<_, RpcError>((run, completion_id))
                    })
                    .await
                    .map_err(|_| internal())??;
                    self.team_runs.unregister(run_id);
                    let Some(run) = run else {
                        return Err(RpcError::new(wire::NOT_READY, "member invocation stopped"));
                    };
                    if !self.team_runs.is_accepting() {
                        return Err(RpcError::new(
                            wire::NOT_READY,
                            "member invocation stopped during shutdown",
                        ));
                    }
                    if run.status == "running" {
                        return Err(RpcError::new(wire::NOT_READY, "member invocation stopped"));
                    }
                    match &result {
                        Ok((_, completion, _)) => {
                            let content = completion
                                .message
                                .get("content")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_owned();
                            if !content.trim().is_empty() {
                                let _ = self
                                    .record_member_late_success(
                                        session,
                                        run_id,
                                        member_id,
                                        content,
                                        completion.finish_reason.clone(),
                                    )
                                    .await;
                            }
                        }
                        Err((error, _)) => {
                            let data = error.data.clone().unwrap_or(Value::Null);
                            let kind = data
                                .get("kind")
                                .and_then(Value::as_str)
                                .unwrap_or("provider")
                                .to_owned();
                            let code = data
                                .get("code")
                                .and_then(Value::as_str)
                                .unwrap_or("member_provider_error")
                                .to_owned();
                            let _ = self
                                .record_member_late_failure(session, run_id, member_id, kind, code)
                                .await;
                        }
                    }
                    self.notify_team_session(session);
                    let outcome = if run.status == "completed" {
                        "completed"
                    } else if run.error_kind.as_deref() == Some("cancelled") {
                        "stopped"
                    } else {
                        "late"
                    };
                    let invocation = crate::team::MemberInvocation {
                        invocation_id: run_id,
                        member_id,
                        selection,
                        mode: if tools {
                            "tool_loop".into()
                        } else {
                            "single_turn".into()
                        },
                        tools,
                        content: String::new(),
                        finish_reason: outcome.into(),
                        usage: None,
                        run,
                        outcome: outcome.into(),
                        completion_id,
                    };
                    return serde_json::to_value(invocation).map_err(|_| internal());
                }
                match result {
                    Ok((resolved, completion, progress)) => {
                        let content = completion
                            .message
                            .get("content")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned();
                        if content.trim().is_empty() {
                            let finalized = self
                                .finalize_member_failure(
                                    session,
                                    run_id,
                                    member_id,
                                    MemberFailureFinalization {
                                        kind: "protocol".into(),
                                        code: "member_no_text".into(),
                                        http_status: None,
                                        progress: progress.clone(),
                                    },
                                )
                                .await?;
                            self.team_runs.unregister(run_id);
                            self.notify_manual_completion(session, &finalized).await;
                            self.notify_team_session(session);
                            self.emit_team_activity(
                                session,
                                "completion",
                                None,
                                Some(run_id),
                                None,
                                Some(member_id),
                                finalized
                                    .completion_status
                                    .as_deref()
                                    .unwrap_or(&finalized.run.status),
                            );
                            let mut error =
                                RpcError::new(wire::NOT_READY, "member model returned no text")
                                    .with_data(json!({
                                        "kind":"protocol","code":"member_no_text",
                                        "invocation_id":run_id,
                                        "outcome": if finalized.late { "late" } else { "failed" },
                                    }));
                            if finalized.late {
                                let _ = self
                                    .record_member_late_failure(
                                        session,
                                        run_id,
                                        member_id,
                                        "protocol".into(),
                                        "member_no_text".into(),
                                    )
                                    .await;
                            }
                            error.data = Some(json!({
                                "kind":"protocol","code":"member_no_text",
                                "invocation_id":run_id,
                                "outcome": if finalized.late { "late" } else { "failed" },
                                "completion_id":finalized.completion_id,
                            }));
                            return Err(error);
                        }
                        let output = content.clone();
                        let finish_reason = completion.finish_reason.clone();
                        let usage = completion.usage.clone();
                        let finalized = self
                            .finalize_member_success(
                                session,
                                run_id,
                                member_id,
                                MemberSuccessFinalization {
                                    output: output.clone(),
                                    finish_reason: finish_reason.clone(),
                                    usage: usage.clone(),
                                    progress: progress.clone(),
                                },
                            )
                            .await?;
                        if finalized.late {
                            let _ = self
                                .record_member_late_success(
                                    session,
                                    run_id,
                                    member_id,
                                    output,
                                    finish_reason,
                                )
                                .await;
                            self.team_runs.unregister(run_id);
                            self.notify_team_session(session);
                            let outcome =
                                if finalized.run.error_kind.as_deref() == Some("cancelled") {
                                    "stopped"
                                } else {
                                    "late"
                                };
                            let invocation = crate::team::MemberInvocation {
                                invocation_id: run_id,
                                member_id,
                                selection,
                                mode: if tools {
                                    "tool_loop".into()
                                } else {
                                    "single_turn".into()
                                },
                                tools,
                                content: String::new(),
                                finish_reason: outcome.into(),
                                usage: None,
                                run: finalized.run,
                                outcome: outcome.into(),
                                completion_id: finalized.completion_id,
                            };
                            return serde_json::to_value(invocation).map_err(|_| internal());
                        }
                        self.team_runs.unregister(run_id);
                        self.notify_manual_completion(session, &finalized).await;
                        self.notify_team_session(session);
                        self.emit_team_activity(
                            session,
                            "completion",
                            None,
                            Some(run_id),
                            finalized.run.task_id,
                            Some(member_id),
                            finalized
                                .completion_status
                                .as_deref()
                                .unwrap_or(&finalized.run.status),
                        );
                        let invocation = crate::team::MemberInvocation {
                            invocation_id: run_id,
                            member_id,
                            selection: resolved,
                            mode: if tools {
                                "tool_loop".into()
                            } else {
                                "single_turn".into()
                            },
                            tools,
                            content,
                            finish_reason: completion.finish_reason,
                            usage: completion.usage,
                            run: finalized.run,
                            outcome: "completed".into(),
                            completion_id: finalized.completion_id,
                        };
                        serde_json::to_value(invocation).map_err(|_| internal())
                    }
                    Err((error, progress)) => {
                        let data = error.data.clone().unwrap_or(Value::Null);
                        let kind = data
                            .get("kind")
                            .and_then(Value::as_str)
                            .unwrap_or("provider")
                            .to_owned();
                        let code = data
                            .get("code")
                            .and_then(Value::as_str)
                            .unwrap_or("member_provider_error")
                            .to_owned();
                        let http_status = data
                            .get("http_status")
                            .and_then(Value::as_u64)
                            .and_then(|value| u16::try_from(value).ok());
                        let finalized = self
                            .finalize_member_failure(
                                session,
                                run_id,
                                member_id,
                                MemberFailureFinalization {
                                    kind: kind.clone(),
                                    code: code.clone(),
                                    http_status,
                                    progress,
                                },
                            )
                            .await?;
                        if finalized.late {
                            let _ = self
                                .record_member_late_failure(
                                    session,
                                    run_id,
                                    member_id,
                                    kind.clone(),
                                    code.clone(),
                                )
                                .await;
                        }
                        self.team_runs.unregister(run_id);
                        self.notify_manual_completion(session, &finalized).await;
                        self.notify_team_session(session);
                        self.emit_team_activity(
                            session,
                            "completion",
                            None,
                            Some(run_id),
                            None,
                            Some(member_id),
                            finalized
                                .completion_status
                                .as_deref()
                                .unwrap_or(&finalized.run.status),
                        );
                        let mut error = error;
                        error.data = Some(json!({
                            "kind": kind,
                            "code": code,
                            "http_status": http_status,
                            "invocation_id": run_id,
                            "outcome": if finalized.late { "late" } else { "failed" },
                            "completion_id": finalized.completion_id,
                        }));
                        Err(error)
                    }
                }
            }
            "session.fork" if operator => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct ForkSession {
                    operation_id: Uuid,
                    session_id: Uuid,
                    event_id: Option<Uuid>,
                }
                let args: ForkSession = object(params)?;
                let session = self
                    .with_store(move |store| {
                        store.fork_session(
                            args.operation_id,
                            args.session_id,
                            args.event_id,
                            team_enabled_by_default,
                            blackboard_enabled_by_default,
                        )
                    })
                    .await?;
                serde_json::to_value(session).map_err(|_| internal())
            }
            "session.create" => {
                let args: CreateSession = object(params)?;
                let store = self.storage.clone();
                let runtime = self.runtime.get().cloned();
                let (session, event) = tokio::task::spawn_blocking(move || {
                    let mut store = store.lock().map_err(|_| internal())?;
                    let existing = store.creation_selection_for_operation(args.operation_id)?;
                    let selection = if let Some(frozen) = existing {
                        args.selection.or(frozen)
                    } else {
                        let selected = args.selection.or_else(|| {
                            runtime.as_ref().and_then(|value| value.default_selection())
                        });
                        if let Some(selection) = &selected {
                            runtime
                                .as_ref()
                                .ok_or_else(|| {
                                    RpcError::new(wire::NOT_READY, "model catalog is unavailable")
                                })?
                                .validate_selection(selection)?;
                        }
                        selected
                    };
                    let team_enabled = operator && team_enabled_by_default;
                    let blackboard_enabled = operator && blackboard_enabled_by_default;
                    let session = store.create_session_with_defaults(
                        args.operation_id,
                        args.title.as_deref(),
                        selection,
                        args.interactive.unwrap_or(true),
                        team_enabled,
                        blackboard_enabled,
                    )?;
                    let event = store.events(session.id, 0, 1)?.into_iter().next();
                    Ok::<_, RpcError>((session, event))
                })
                .await
                .map_err(|_| internal())??;
                if let Some(event) = event {
                    let _ = self.events.send(wire::notification(
                        "session.event",
                        json!({"session_id":session.id,"event":event}),
                    ));
                }
                serde_json::to_value(session).map_err(|_| internal())
            }
            "session.search.page" => {
                let args: crate::storage::SearchWorkspace = object(params)?;
                let store = self.storage.clone();
                tokio::task::spawn_blocking(move || {
                    store
                        .lock()
                        .map_err(|_| internal())?
                        .workspace_history_search(args)
                })
                .await
                .map_err(|_| internal())?
            }
            "session.search" => {
                let args: crate::storage::SearchSession = object(params)?;
                let store = self.storage.clone();
                tokio::task::spawn_blocking(move || {
                    store.lock().map_err(|_| internal())?.session_search(args)
                })
                .await
                .map_err(|_| internal())?
            }
            "session.event.get" => {
                let args: crate::storage::ReadSessionEvent = object(params)?;
                let store = self.storage.clone();
                tokio::task::spawn_blocking(move || {
                    store
                        .lock()
                        .map_err(|_| internal())?
                        .session_event_get(args)
                })
                .await
                .map_err(|_| internal())?
            }
            "session.list.page" => {
                let args: crate::storage::ListSessionPage = object(params)?;
                let store = self.storage.clone();
                tokio::task::spawn_blocking(move || {
                    let mut store = store.lock().map_err(|_| internal())?;
                    store.session_list_page(args)
                })
                .await
                .map_err(|_| internal())?
            }
            "session.list" => {
                let args: ListSessions = object(params)?;
                self.with_store(move |store| {
                    let mut page = store.session_list_page(crate::storage::ListSessionPage {
                        limit: args.limit,
                        lifecycle: args.lifecycle,
                        query: None,
                        cursor: None,
                    })?;
                    Ok(json!({
                        "sessions": page["sessions"].take(),
                        "metadata": page["metadata"].take(),
                        "truncated": page["has_more"].take(),
                    }))
                })
                .await
            }
            "session.disk_usage" => {
                if !operator {
                    return Err(RpcError::new(
                        wire::NOT_FOUND,
                        "session disk usage unavailable",
                    ));
                }
                let args: SessionId = object(params)?;
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
                let scan = self
                    .with_store(move |store| store.prepare_disk_usage(args.session_id))
                    .await?;
                let cancel = CancellationToken::new();
                let _cancel_when_dropped = cancel.clone().drop_guard();
                tokio::task::spawn_blocking(move || {
                    scan.measure(|| cancel.is_cancelled() || std::time::Instant::now() >= deadline)
                })
                .await
                .map_err(|_| internal())?
            }
            "session.get" => {
                let args: SessionId = object(params)?;
                let store = self.storage.clone();
                let session = tokio::task::spawn_blocking(move || {
                    store
                        .lock()
                        .map_err(|_| internal())?
                        .get_session(args.session_id)
                })
                .await
                .map_err(|_| internal())??;
                serde_json::to_value(session).map_err(|_| internal())
            }
            "session.events" => {
                let args: ReadEvents = object(params)?;
                let limit = bounded_limit(args.limit)?;
                let cursor = args.cursor()?;
                let store = self.storage.clone();
                tokio::task::spawn_blocking(move || {
                    let mut store = store.lock().map_err(|_| internal())?;
                    let (events, next, more) = match cursor {
                        JournalCursor::After(after) => {
                            let (events, next, more) =
                                store.event_page(args.session_id, after, limit, args.window)?;
                            (events, next, args.window.then_some(more))
                        }
                        JournalCursor::Tail => {
                            let (events, next) = store.event_tail(args.session_id, limit)?;
                            (events, next, None)
                        }
                        JournalCursor::Before(_) => {
                            return Err(RpcError::invalid_params(
                                "before_seq is only supported by session.transcript",
                            ));
                        }
                    };
                    for event in &events {
                        crate::projection::validate_observed_response_compat_warning(
                            &|reference| store.read_asset(reference),
                            event,
                        )?;
                    }
                    let mut result = json!({"events":events,"next_seq":next});
                    if let Some(more) = more {
                        result["has_more"] = json!(more);
                    }
                    Ok(result)
                })
                .await
                .map_err(|_| internal())?
            }
            _ => Err(RpcError::new(
                -32601,
                "method is not available in this implementation stage",
            )),
        }
    }
}
fn internal() -> RpcError {
    RpcError::new(-32603, "internal core error")
}
fn object<T: for<'de> Deserialize<'de>>(params: Value) -> Result<T, RpcError> {
    serde_json::from_value(params)
        .map_err(|_| RpcError::invalid_params("invalid method parameters"))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListWorkspaces {
    #[serde(default)]
    lifecycle: Option<String>,
}

/// Structured envelope errors for harness settings save. Serde messages can
/// contain submitted values, so only a fixed code is returned; field-level
/// range/cross-reference errors are produced later by EditableSettings.
fn harness_save_args(params: Value) -> Result<SaveHarnessSettings, RpcError> {
    serde_json::from_value::<SaveHarnessSettings>(params).map_err(|error| {
        let text = error.to_string();
        let code = if text.contains("unknown field") {
            "unknown_field"
        } else if text.contains("missing field") {
            "missing_field"
        } else {
            "invalid_structure"
        };
        RpcError::invalid_params("invalid harness settings parameters")
            .with_data(json!({"section": "settings", "code": code}))
    })
}
fn bounded_limit(limit: Option<usize>) -> Result<usize, RpcError> {
    let value = limit.unwrap_or(100);
    if !(1..=1000).contains(&value) {
        return Err(RpcError::invalid_params("limit must be between 1 and 1000"));
    }
    Ok(value)
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Empty {}
/// The only accepted explicit-restart payload: exactly confirm=true. Any
/// other field, a false value, a missing field, or a non-boolean is rejected
/// before readiness is even considered.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ExplicitPluginRestart {
    confirm: bool,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateSession {
    operation_id: Uuid,
    title: Option<String>,
    selection: Option<crate::journal::ModelSelection>,
    #[serde(default)]
    interactive: Option<bool>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListSessions {
    limit: Option<usize>,
    lifecycle: Option<String>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SessionId {
    session_id: Uuid,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SkillRead {
    session_id: Uuid,
    id: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct QuestionList {
    session_id: Uuid,
    limit: Option<usize>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct QuestionAnswer {
    session_id: Uuid,
    question_id: Uuid,
    operation_id: Uuid,
    text: Option<String>,
    option_ids: Option<Vec<String>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct QuestionCancel {
    session_id: Uuid,
    question_id: Uuid,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SetTeamMode {
    session_id: Uuid,
    enabled: bool,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadSessionState {
    session_id: Uuid,
    #[serde(default)]
    window: bool,
}
#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum TranscriptSection {
    Body,
    Thinking,
    ToolArguments,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadTranscriptPreview {
    session_id: Uuid,
    event_id: Uuid,
    section: TranscriptSection,
    tool_call_index: Option<usize>,
    #[serde(default, deserialize_with = "deserialize_preview_cursor")]
    before_byte: Option<usize>,
    #[serde(default, deserialize_with = "deserialize_preview_cursor")]
    from_byte: Option<usize>,
}

fn deserialize_preview_cursor<'de, D: serde::Deserializer<'de>>(
    input: D,
) -> Result<Option<usize>, D::Error> {
    usize::deserialize(input).map(Some)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadEvents {
    session_id: Uuid,
    #[serde(default, deserialize_with = "deserialize_cursor")]
    after_seq: Option<String>,
    #[serde(default, deserialize_with = "deserialize_cursor")]
    before_seq: Option<String>,
    #[serde(default)]
    tail: bool,
    #[serde(default)]
    window: bool,
    limit: Option<usize>,
}
fn deserialize_cursor<'de, D: serde::Deserializer<'de>>(
    input: D,
) -> Result<Option<String>, D::Error> {
    String::deserialize(input).map(Some)
}

enum JournalCursor {
    After(u64),
    Before(u64),
    Tail,
}
impl ReadEvents {
    fn cursor(&self) -> Result<JournalCursor, RpcError> {
        fn seq(text: &str) -> Result<u64, RpcError> {
            let value: u64 = text
                .parse()
                .map_err(|_| RpcError::invalid_params("invalid sequence"))?;
            if value.to_string() != text {
                return Err(RpcError::invalid_params("noncanonical sequence"));
            }
            Ok(value)
        }
        match (
            self.after_seq.as_deref(),
            self.before_seq.as_deref(),
            self.tail,
        ) {
            (Some(after), None, false) => Ok(JournalCursor::After(seq(after)?)),
            (None, Some(before), false) => Ok(JournalCursor::Before(seq(before)?)),
            (None, None, true) => Ok(JournalCursor::Tail),
            (None, None, false) => Ok(JournalCursor::After(0)),
            _ => Err(RpcError::invalid_params(
                "after_seq, before_seq and tail are mutually exclusive",
            )),
        }
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UserCommandRequest {
    session_id: Uuid,
    command: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SubmitInput {
    session_id: Uuid,
    operation_id: Uuid,
    text: String,
    #[serde(default)]
    images: Vec<crate::images::InputImageSource>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StopSession {
    session_id: Uuid,
    mode: Option<StopMode>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ResumeSession {
    session_id: Uuid,
    #[serde(default)]
    reset_budget: bool,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ApprovalWindow {
    session_id: Uuid,
    #[serde(default)]
    history: bool,
    before: Option<String>,
    approval_id: Option<Uuid>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ApprovalInspect {
    session_id: Uuid,
    approval_id: Option<Uuid>,
    evaluation_id: Option<Uuid>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ApprovalDecision {
    session_id: Uuid,
    approval_id: Uuid,
    approved: bool,
    #[serde(default)]
    reason: String,
    #[serde(default)]
    summary: bool,
    #[serde(default)]
    remember_session: bool,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadAsset {
    session_id: Uuid,
    export_id: Option<Uuid>,
    reference: crate::storage::AssetRef,
    offset: Option<u64>,
    limit: Option<usize>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SessionOperation {
    session_id: Uuid,
    operation_id: Uuid,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct VerifyEffect {
    session_id: Uuid,
    operation_id: Uuid,
    call_id: Uuid,
    resolution: crate::journal::VerificationResolution,
    evidence: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AcknowledgeEffect {
    session_id: Uuid,
    operation_id: Uuid,
    call_id: Uuid,
    primary_event_id: Uuid,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ResetHarnessSettings {
    #[serde(default)]
    pub(crate) expected_revision: Option<u64>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SaveHarnessSettings {
    settings: EditableSettings,
    #[serde(default)]
    expected_revision: Option<u64>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SaveIngressSettings {
    pub(crate) ingress: crate::config::IngressConfig,
    #[serde(default)]
    pub(crate) expected_revision: Option<crate::ingress_settings::IngressRevision>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ResetIngressSettings {
    #[serde(default)]
    pub(crate) expected_revision: Option<crate::ingress_settings::IngressRevision>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SaveWorkspaceSettings {
    workspace_dir: String,
    #[serde(default)]
    expected_revision: Option<u64>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ResetWorkspaceSettings {
    #[serde(default)]
    expected_revision: Option<u64>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SaveProviderSettings {
    pub(crate) catalog: ProviderCatalog,
    /// Clients which omit automatic ceilings can explicitly declare the old fallback value.
    #[serde(default)]
    pub(crate) explicit_output_limits: bool,
    #[serde(default)]
    pub(crate) expected_revision: Option<String>,
    #[serde(default)]
    pub(crate) credentials: BTreeMap<String, String>,
    #[serde(default)]
    pub(crate) clear_credentials: Vec<String>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ResetProviderSettings {
    #[serde(default)]
    pub(crate) expected_revision: Option<String>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SelectModel {
    session_id: Uuid,
    operation_id: Uuid,
    selection: crate::journal::ModelSelection,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SetPrompt {
    session_id: Uuid,
    operation_id: Uuid,
    prompt: Option<String>,
    #[serde(default)]
    mode: crate::prompts::PromptMode,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ExportSession {
    session_id: Uuid,
    operation_id: Option<Uuid>,
    #[serde(default)]
    format: crate::exports::ExportFormat,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateTeamMember {
    session_id: Uuid,
    #[serde(alias = "member_name")]
    name: String,
    #[serde(default)]
    role: Option<String>,
    #[serde(default)]
    model_selection: Option<crate::journal::ModelSelection>,
    #[serde(default)]
    thinking_level: Option<String>,
    #[serde(default, alias = "persona")]
    context: String,
    #[serde(default)]
    read_only: bool,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TeamMemberRef {
    session_id: Uuid,
    member_id: Uuid,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct InvokeTeamMember {
    session_id: Uuid,
    member_id: Uuid,
    #[serde(alias = "message")]
    input: String,
    /// Explicit opt-in to the bounded member tool loop. Omitting this field
    /// preserves the legacy exactly-one-request invocation; member commands
    /// can request operator approval through the parent session.
    #[serde(default)]
    tools: bool,
    /// Explicit opt-in to the task-linked manual lifecycle. Omitting this field
    /// preserves the legacy dispatch-less, task-less invocation byte contract.
    #[serde(default)]
    task_id: Option<Uuid>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SendTeamMessage {
    session_id: Uuid,
    #[serde(default, alias = "from_member_id", alias = "from", alias = "sender")]
    sender_member_id: Option<Uuid>,
    #[serde(default, alias = "to_member_id", alias = "to", alias = "recipient")]
    recipient_member_id: Option<Uuid>,
    #[serde(alias = "text")]
    content: String,
    #[serde(default)]
    operation_id: Option<Uuid>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListTeamCompletions {
    session_id: Uuid,
    #[serde(default)]
    limit: Option<u32>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CompletionReportRequest {
    session_id: Uuid,
    completion_id: Uuid,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListTeamMessages {
    session_id: Uuid,
    #[serde(default)]
    member_id: Option<Uuid>,
    #[serde(default)]
    limit: Option<usize>,
}
fn board_result_limit(request_id: Option<&Value>) -> Result<usize, RpcError> {
    // The saved payload must fit alongside the caller's original JSON-RPC ID.
    let id_bytes = serde_json::to_vec(request_id.unwrap_or(&Value::Null))
        .map_err(|_| internal())?
        .len();
    Ok(wire::MAX_FRAME_BYTES
        .saturating_sub(br#"{"jsonrpc":"2.0","id":,"result":}"#.len() + id_bytes))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TeamGet {
    session_id: Uuid,
    #[serde(default)]
    board_window: bool,
}
#[cfg(test)]
#[path = "../tests/unit/core/basic.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/unit/core/browser.rs"]
mod browser_control_tests;
#[cfg(test)]
#[path = "../tests/unit/core/operator_session_controls.rs"]
mod operator_session_controls_tests;
#[cfg(test)]
#[path = "../tests/unit/core/team_observation.rs"]
mod team_observation_tests;

#[cfg(test)]
#[path = "../tests/unit/core/session_search.rs"]
mod session_search_tests;

#[cfg(test)]
#[path = "../tests/unit/core/session_history.rs"]
mod session_history_tests;

#[cfg(test)]
#[path = "../tests/unit/core/creation_choice.rs"]
mod creation_choice_tests;

#[cfg(test)]
#[path = "../tests/unit/core/asset_request.rs"]
mod asset_request_tests;

#[cfg(test)]
#[path = "../tests/unit/core/user_command.rs"]
mod user_command_tests;

#[cfg(test)]
#[path = "../tests/unit/core/questions.rs"]
mod question_tests;

#[cfg(test)]
#[path = "../tests/unit/core/harness_settings.rs"]
mod harness_settings_tests;

#[cfg(test)]
#[path = "../tests/unit/core/workspace_settings.rs"]
mod workspace_settings_tests;

#[cfg(test)]
#[path = "../tests/unit/core/plugin_status.rs"]
mod plugin_status_tests;

#[cfg(all(test, target_os = "linux"))]
#[path = "../tests/unit/core/workspaces.rs"]
mod workspace_tests;

#[cfg(all(test, target_os = "linux"))]
mod image_upload_rpc_tests {
    use super::*;
    use base64::Engine as _;

    #[tokio::test(start_paused = true)]
    async fn dropped_image_upload_begin_still_starts_idle_expiry() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let mut store = Storage::open(&temp.path().join("data"), &workspace).unwrap();
        let session = store.create_session(Uuid::new_v4(), "expiry").unwrap().id;
        let core = Core::new(store, 2);
        core.configure_runtime(
            Arc::new(ToolHost::new(&workspace, ToolSettings::default()).unwrap()),
            None,
            None,
            RuntimeSettings::default(),
        )
        .await
        .unwrap();
        core.initialized();
        let instance = Uuid::new_v4();
        let client = core
            .handle(instance, "client.open", json!({"key":"expiry"}))
            .await
            .unwrap()["client_ref"]
            .clone();
        {
            let held = core.storage.lock().unwrap();
            let mut begin = Box::pin(core.handle(
                instance,
                "rpc.dispatch",
                json!({
                    "client_ref":client,
                    "request":wire::request(1,image_uploads::BEGIN,json!({
                        "session_id":session,"upload_id":Uuid::new_v4(),
                        "bytes":1,"sha256":"a".repeat(64)
                    }))
                }),
            ));
            let mut context = std::task::Context::from_waker(futures_util::task::noop_waker_ref());
            assert!(std::future::Future::poll(begin.as_mut(), &mut context).is_pending());
            drop(begin);
            drop(held);
        }
        let wall_deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while core.history_access.image_upload_entry_count() == 0 {
            assert!(
                std::time::Instant::now() < wall_deadline,
                "blocking Begin never settled"
            );
            tokio::task::yield_now().await;
        }
        assert_eq!(core.history_access.image_upload_entry_count(), 1);
        tokio::task::yield_now().await;
        tokio::time::advance(std::time::Duration::from_secs(630)).await;
        tokio::task::yield_now().await;
        // No upload RPC ran to trigger lazy pruning.
        assert_eq!(core.history_access.image_upload_entry_count(), 0);
        core.drain_runtime(std::time::Duration::from_secs(1)).await;
    }

    #[tokio::test]
    async fn image_upload_rpc_lists_only_its_logical_client_and_never_publishes_staging() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path().join("workspace");
        let data = temp.path().join("data");
        std::fs::create_dir(&workspace).unwrap();
        let mut store = Storage::open(&data, &workspace).unwrap();
        let session = store
            .create_session(Uuid::new_v4(), "image uploads")
            .unwrap();
        let core = Core::new(store, 4);
        core.configure_runtime(
            Arc::new(ToolHost::new(&workspace, ToolSettings::default()).unwrap()),
            None,
            None,
            RuntimeSettings::default(),
        )
        .await
        .unwrap();
        core.initialized();
        let instance = Uuid::new_v4();
        let first = core
            .handle(instance, "client.open", json!({"key":"first"}))
            .await
            .unwrap()["client_ref"]
            .clone();
        let other = core
            .handle(instance, "client.open", json!({"key":"second"}))
            .await
            .unwrap()["client_ref"]
            .clone();
        let call = |client: &Value, method, params| json!({"client_ref":client,"request":wire::request(1,method,params)});
        let bytes = crate::images::tests::png_bytes(2, 3, false);
        let asset = crate::images::reference(&bytes);
        let upload = Uuid::new_v4();
        let binding = json!({"session_id":session.id,"upload_id":upload});
        let begun = core.handle(instance, "rpc.dispatch", call(&first, image_uploads::BEGIN,
            json!({"session_id":session.id,"upload_id":upload,"bytes":bytes.len(),"sha256":asset.sha256})
        )).await.unwrap();
        assert_eq!(begun["response"]["result"]["received"], 0);
        let chunked = core
            .handle(
                instance,
                "rpc.dispatch",
                call(
                    &first,
                    image_uploads::CHUNK,
                    json!({"session_id":session.id,"upload_id":upload,"offset":0,
                "data_base64":base64::engine::general_purpose::STANDARD.encode(&bytes)}),
                ),
            )
            .await
            .unwrap();
        assert_eq!(chunked["response"]["result"]["received"], bytes.len());
        let ready = core
            .handle(
                instance,
                "rpc.dispatch",
                call(&first, image_uploads::FINISH, binding.clone()),
            )
            .await
            .unwrap();
        assert_eq!(ready["response"]["result"]["state"], "ready");
        let hidden = core
            .handle(
                instance,
                "rpc.dispatch",
                call(&other, image_uploads::STATUS, binding.clone()),
            )
            .await
            .unwrap();
        assert_eq!(hidden["response"]["error"]["code"], wire::NOT_FOUND);
        let list = core
            .handle(
                instance,
                "rpc.dispatch",
                call(&other, image_uploads::LIST, json!({})),
            )
            .await
            .unwrap();
        assert_eq!(list["response"]["result"]["uploads"], json!([]));
        let list = core
            .handle(
                instance,
                "rpc.dispatch",
                call(&first, image_uploads::LIST, json!({})),
            )
            .await
            .unwrap();
        let row = &list["response"]["result"]["uploads"][0];
        assert_eq!(row["session_id"], json!(session.id));
        assert_eq!(row["upload_id"], json!(upload));
        assert_eq!(row["media_type"], "image/png");
        assert_eq!(row.as_object().unwrap().len(), 10);
        assert!(
            !data
                .join("assets")
                .join(session.workspace_id.to_string())
                .join(asset.sha256)
                .exists()
        );
        assert!(
            core.storage
                .lock()
                .unwrap()
                .list_inputs(session.id)
                .unwrap()
                .is_empty()
        );

        let closed_list = core
            .handle(
                instance,
                "rpc.dispatch",
                call(
                    &first,
                    image_uploads::LIST,
                    json!({"session_id":session.id}),
                ),
            )
            .await
            .unwrap();
        assert_eq!(closed_list["response"]["error"]["code"], -32602);
        core.handle(instance, "client.close", json!({"client_ref":first}))
            .await
            .unwrap();
        let reopened = core
            .handle(instance, "client.open", json!({"key":"first"}))
            .await
            .unwrap()["client_ref"]
            .clone();
        assert_ne!(reopened, first);
        let list = core
            .handle(
                instance,
                "rpc.dispatch",
                call(&reopened, image_uploads::LIST, json!({})),
            )
            .await
            .unwrap();
        assert_eq!(list["response"]["result"]["uploads"], json!([]));
        core.drain_runtime(std::time::Duration::from_secs(1)).await;
    }
}
