//! Multi-plugin process supervisor and hot-reload coordinator.
//!
//! Manages non-builtin installed plugins declared in `PluginRegistry`:
//! - `daemon` plugins run as isolated child processes (`env_clear` + `env_allowlist`,
//!   private stdin JSON bootstrap without logging secrets, separate Unix process group
//!   for clean teardown, monotonic generation fencing, bounded stdout/stderr ring buffer,
//!   startup readiness detection, and capped exponential backoff on unexpected exits).
//! - `oneshot` plugins (e.g., per-request stdio helpers) are tracked as `ready` when enabled
//!   without spawning idle background daemons.
//! - Built-in protected `webui` remains supervised by `src/host.rs`.

use std::collections::{HashMap, VecDeque};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::Utc;
use futures_util::future::join_all;
use pa_plugin_protocol::{
    self as wire, MAX_FRAME_BYTES, RpcError,
    workspace::{self as workspace_proto, HandshakeParams, HandshakeResult},
};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::{ChildStdin, Command};
use tokio::sync::{Mutex as AsyncMutex, oneshot};
use tokio::time::{sleep, timeout};
use tokio_util::sync::CancellationToken;

use std::path::Path;

mod tool_images;

use crate::plugin_registry::{
    BUILTIN_WEBUI_ID, LaunchSpec, MANIFEST_FILE, ManagedStatus, PluginLifecycle, PluginRegistry,
    ResolvedAdaptorTool, RestartPolicy, RuntimeSnapshot, validate_plugin_id,
};
use crate::settings_file;

const MAX_LOG_LINES: usize = 200;
const MAX_LOG_BYTES: usize = 64 * 1024;
const MAX_LINE_BYTES: usize = 512;
const DEFAULT_LOG_TAIL: usize = 80;
const BACKOFF_BASE_MS: u64 = 500;
const BACKOFF_MAX_MS: u64 = 30_000;
const BOOTSTRAP_WRITE_TIMEOUT: Duration = Duration::from_secs(1);
const WORKSPACE_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
const KILL_REAP_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_TOOL_STDOUT_BYTES: usize = 256 * 1024;
const MAX_TOOL_RESULT_BYTES: usize = 64 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ProcessState {
    Stopped,
    Starting,
    Running,
    Stopping,
    Backoff,
    Failed,
    Ready,
    Error,
}

impl ProcessState {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Stopped => "stopped",
            Self::Starting => "starting",
            Self::Running => "running",
            Self::Stopping => "stopping",
            Self::Backoff => "backoff",
            Self::Failed => "failed",
            Self::Ready => "ready",
            Self::Error => "error",
        }
    }

    const fn is_active(self) -> bool {
        matches!(self, Self::Starting | Self::Running)
    }
}

#[derive(Clone, Debug)]
struct LogEntry {
    seq: u64,
    stream: &'static str,
    at: String,
    text: String,
    truncated: bool,
}

#[derive(Default)]
struct LogRing {
    next_seq: u64,
    bytes: usize,
    dropped: u64,
    entries: VecDeque<LogEntry>,
}

impl LogRing {
    fn push(&mut self, stream: &'static str, text: String, truncated: bool) {
        self.next_seq = self.next_seq.saturating_add(1);
        let entry_bytes = text.len();
        while self.entries.len() >= MAX_LOG_LINES
            || (self.bytes.saturating_add(entry_bytes) > MAX_LOG_BYTES && !self.entries.is_empty())
        {
            if let Some(old) = self.entries.pop_front() {
                self.bytes = self.bytes.saturating_sub(old.text.len());
                self.dropped = self.dropped.saturating_add(1);
            }
        }
        self.bytes = self.bytes.saturating_add(entry_bytes);
        self.entries.push_back(LogEntry {
            seq: self.next_seq,
            stream,
            at: now_rfc3339(),
            text,
            truncated,
        });
    }

    fn tail(&self, limit: usize) -> (Vec<Value>, u64) {
        let count = limit.clamp(1, MAX_LOG_LINES);
        let skip = self.entries.len().saturating_sub(count);
        let items = self
            .entries
            .iter()
            .skip(skip)
            .map(|entry| {
                json!({
                    "seq": entry.seq,
                    "stream": entry.stream,
                    "at": entry.at,
                    "text": entry.text,
                    "truncated": entry.truncated,
                })
            })
            .collect();
        (items, self.dropped)
    }
}

struct Slot {
    state: ProcessState,
    generation: u64,
    pid: Option<u32>,
    restart_attempt: u32,
    started_at: Option<String>,
    stopped_at: Option<String>,
    last_exit_code: Option<i32>,
    last_error: Option<String>,
    applied_digest: Option<String>,
    applied_config_revision: Option<u64>,
    ready_signaled: bool,
    stop_requested: bool,
    manual_stop: bool,
    shutdown_timeout_ms: u64,
    rpc_kind: Option<RpcKind>,
    stdin: Option<Arc<AsyncMutex<ChildStdin>>>,
    next_rpc_id: u64,
    pending_rpc: HashMap<u64, oneshot::Sender<Result<Value, RpcError>>>,
    workspace_handshake: Option<HandshakeResult>,
    cancel: CancellationToken,
    kill: CancellationToken,
    exited: CancellationToken,
    logs: LogRing,
}

impl Default for Slot {
    fn default() -> Self {
        let exited = CancellationToken::new();
        exited.cancel();
        Self {
            state: ProcessState::Stopped,
            generation: 0,
            pid: None,
            restart_attempt: 0,
            started_at: None,
            stopped_at: None,
            last_exit_code: None,
            last_error: None,
            applied_digest: None,
            applied_config_revision: None,
            ready_signaled: false,
            stop_requested: false,
            manual_stop: false,
            shutdown_timeout_ms: 3_000,
            rpc_kind: None,
            stdin: None,
            next_rpc_id: 1,
            pending_rpc: HashMap::new(),
            workspace_handshake: None,
            cancel: CancellationToken::new(),
            kill: CancellationToken::new(),
            exited,
            logs: LogRing::default(),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RpcKind {
    Tool,
    Workspace,
}

impl Slot {
    fn fail_all_pending(&mut self, reason: &str) {
        for (_, tx) in self.pending_rpc.drain() {
            let _ = tx.send(Err(RpcError::new(wire::NOT_READY, reason)
                .with_data(json!({ "code": "plugin_disconnected" }))));
        }
    }

    fn to_status(&self) -> ManagedStatus {
        ManagedStatus {
            runtime_state: self.state.as_str().to_string(),
            pid: self.pid,
            generation: self.generation,
            restart_attempt: self.restart_attempt,
            started_at: self.started_at.clone(),
            stopped_at: self.stopped_at.clone(),
            last_exit_code: self.last_exit_code,
            last_error: self.last_error.clone(),
            applied_digest: self.applied_digest.clone(),
            applied_config_revision: self.applied_config_revision,
            ready_signaled: self.ready_signaled,
            workspace_protocol: self
                .workspace_handshake
                .as_ref()
                .map(|hs| format!("{}.{}", hs.protocol.major, hs.protocol.minor)),
            workspace_capabilities: self
                .workspace_handshake
                .as_ref()
                .map(|hs| hs.capabilities.clone())
                .unwrap_or_default(),
        }
    }
}

struct ReconcileOutcome {
    id: String,
    action: &'static str,
    error: Option<String>,
}

/// In-process supervisor for all non-builtin plugins registered in `PluginRegistry`.
pub struct PluginSupervisor {
    registry: Arc<PluginRegistry>,
    slots: Mutex<HashMap<String, Slot>>,
    op_locks: Mutex<HashMap<String, Arc<AsyncMutex<()>>>>,
    shutting_down: AtomicBool,
}

impl PluginSupervisor {
    pub fn new(registry: Arc<PluginRegistry>) -> Arc<Self> {
        Arc::new(Self {
            registry,
            slots: Mutex::new(HashMap::new()),
            op_locks: Mutex::new(HashMap::new()),
            shutting_down: AtomicBool::new(false),
        })
    }

    pub fn registry(&self) -> &Arc<PluginRegistry> {
        &self.registry
    }

    pub fn enabled_adaptor_tools(&self) -> Vec<ResolvedAdaptorTool> {
        self.registry.enabled_adaptor_tools()
    }

    /// Sends one bounded JSON-RPC 2.0 request over a running RPC-capable daemon's stdio.
    pub async fn call_daemon_rpc(
        &self,
        plugin_id: &str,
        method: &str,
        params: Value,
        rpc_timeout: Duration,
    ) -> Result<Value, RpcError> {
        self.call_daemon_rpc_inner(plugin_id, None, method, params, rpc_timeout, None)
            .await
    }

    pub(crate) async fn call_daemon_rpc_inner(
        &self,
        plugin_id: &str,
        expected_gen: Option<u64>,
        method: &str,
        params: Value,
        rpc_timeout: Duration,
        cancel: Option<&CancellationToken>,
    ) -> Result<Value, RpcError> {
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(RpcError::new(wire::NOT_READY, "plugin tool cancelled")
                .with_data(json!({"code":"tool_cancelled"})));
        }
        let (stdin, req_id, my_gen, rx) = {
            let mut guard = self
                .slots
                .lock()
                .map_err(|_| storage_error("supervisor_lock_poisoned"))?;
            let slot = guard.get_mut(plugin_id).ok_or_else(|| {
                RpcError::new(
                    wire::NOT_READY,
                    format!("plugin '{plugin_id}' is not running"),
                )
                .with_data(json!({ "code": "plugin_not_running" }))
            })?;
            let state_ok = if expected_gen.is_some() || slot.rpc_kind == Some(RpcKind::Tool) {
                slot.state.is_active()
            } else {
                slot.state == ProcessState::Running
            };
            if slot.rpc_kind.is_none() || !state_ok {
                return Err(RpcError::new(
                    wire::NOT_READY,
                    format!("plugin '{plugin_id}' is not ready for RPC"),
                )
                .with_data(json!({ "code": "plugin_not_running" })));
            }
            if let Some(gen_id) = expected_gen
                && slot.generation != gen_id
            {
                return Err(RpcError::new(
                    wire::NOT_READY,
                    format!("plugin '{plugin_id}' generation changed"),
                )
                .with_data(json!({ "code": "plugin_disconnected" })));
            }
            let stdin = slot.stdin.clone().ok_or_else(|| {
                RpcError::new(
                    wire::NOT_READY,
                    format!("plugin '{plugin_id}' stdin is closed"),
                )
                .with_data(json!({ "code": "plugin_disconnected" }))
            })?;
            let req_id = slot.next_rpc_id;
            slot.next_rpc_id = slot.next_rpc_id.wrapping_add(1).max(1);
            let (tx, rx) = oneshot::channel();
            slot.pending_rpc.insert(req_id, tx);
            (stdin, req_id, slot.generation, rx)
        };

        let frame = wire::request(req_id, method, params);
        let mut encoded = serde_json::to_vec(&frame).map_err(|_| {
            self.remove_pending_rpc(plugin_id, my_gen, req_id);
            RpcError::new(-32603, "failed to serialize plugin RPC request")
        })?;
        encoded.push(b'\n');
        if encoded.len() > MAX_FRAME_BYTES {
            self.remove_pending_rpc(plugin_id, my_gen, req_id);
            return Err(RpcError::new(
                wire::RESPONSE_TOO_LARGE,
                "plugin RPC request exceeds frame limit",
            ));
        }

        let write_result = timeout(BOOTSTRAP_WRITE_TIMEOUT, async {
            let mut writer = stdin.lock().await;
            writer.write_all(&encoded).await?;
            writer.flush().await
        })
        .await;
        if !matches!(write_result, Ok(Ok(()))) {
            self.remove_pending_rpc(plugin_id, my_gen, req_id);
            return Err(RpcError::new(
                wire::NOT_READY,
                format!("failed to write RPC '{method}' to plugin '{plugin_id}'"),
            )
            .with_data(json!({ "code": "plugin_disconnected" })));
        }

        // Finish writing a whole frame before cancelling. The daemon may
        // still be serving other sessions over the same pipe.
        let wait = timeout(rpc_timeout, rx);
        let reply = match cancel {
            None => wait.await,
            Some(token) => tokio::select! {
                biased;
                reply = wait => reply,
                _ = token.cancelled() => {
                    self.remove_pending_rpc(plugin_id, my_gen, req_id);
                    return Err(RpcError::new(wire::NOT_READY, "plugin tool cancelled")
                        .with_data(json!({"code":"tool_cancelled"})));
                }
            },
        };
        match reply {
            Ok(Ok(reply)) => reply,
            Ok(Err(_)) => Err(RpcError::new(
                wire::NOT_READY,
                format!("plugin '{plugin_id}' disconnected during '{method}'"),
            )
            .with_data(json!({ "code": "plugin_disconnected" }))),
            Err(_) => {
                self.remove_pending_rpc(plugin_id, my_gen, req_id);
                Err(RpcError::new(
                    wire::NOT_READY,
                    format!("plugin '{plugin_id}' timed out handling '{method}'"),
                )
                .with_data(json!({ "code": "timeout" })))
            }
        }
    }

    fn remove_pending_rpc(&self, plugin_id: &str, expected_gen: u64, req_id: u64) {
        if let Ok(mut guard) = self.slots.lock()
            && let Some(slot) = guard.get_mut(plugin_id)
            && slot.generation == expected_gen
        {
            slot.pending_rpc.remove(&req_id);
        }
    }

    /// Returns the verified handshake for an active workspace plugin serving `backend_id`.
    pub fn workspace_backend_status(
        &self,
        backend_id: &str,
    ) -> Result<(String, HandshakeResult), RpcError> {
        let Some(plugin) = self.registry.workspace_plugin_for_backend(backend_id) else {
            return Err(RpcError::new(
                wire::NOT_READY,
                format!("workspace backend plugin for '{backend_id}' is not enabled"),
            )
            .with_data(json!({"code": "workspace_plugin_unavailable", "backend_id": backend_id})));
        };
        let guard = self
            .slots
            .lock()
            .map_err(|_| storage_error("supervisor_lock_poisoned"))?;
        let Some(slot) = guard.get(&plugin.plugin_id) else {
            return Err(RpcError::new(
                wire::NOT_READY,
                format!("workspace plugin '{}' is not running", plugin.plugin_id),
            )
            .with_data(
                json!({"code": "workspace_plugin_not_running", "plugin_id": plugin.plugin_id}),
            ));
        };
        if slot.state != ProcessState::Running {
            let reason = slot
                .last_error
                .as_deref()
                .unwrap_or_else(|| slot.state.as_str());
            return Err(RpcError::new(
                wire::NOT_READY,
                format!(
                    "workspace plugin '{}' is unavailable ({reason})",
                    plugin.plugin_id
                ),
            )
            .with_data(json!({
                "code": "workspace_plugin_failed",
                "plugin_id": plugin.plugin_id,
                "runtime_state": slot.state.as_str(),
            })));
        }
        let Some(hs) = slot.workspace_handshake.clone() else {
            return Err(RpcError::new(
                wire::NOT_READY,
                format!(
                    "workspace plugin '{}' has not completed handshake",
                    plugin.plugin_id
                ),
            ));
        };
        Ok((plugin.plugin_id, hs))
    }

    /// Ensures the enabled workspace plugin for `backend_id` is running and handshaken.
    /// Failure is isolated to the requested remote backend and never affects local workspaces.
    pub async fn ensure_workspace_backend(
        self: &Arc<Self>,
        backend_id: &str,
    ) -> Result<(String, HandshakeResult), RpcError> {
        if let Ok(ready) = self.workspace_backend_status(backend_id) {
            return Ok(ready);
        }
        let Some(plugin) = self.registry.workspace_plugin_for_backend(backend_id) else {
            return Err(RpcError::new(
                wire::NOT_READY,
                format!("workspace backend plugin for '{backend_id}' is not enabled"),
            )
            .with_data(json!({"code": "workspace_plugin_unavailable", "backend_id": backend_id})));
        };
        let outcome = self.reconcile_one(&plugin.plugin_id, false, true).await;
        if let Some(err) = outcome.error {
            return Err(RpcError::new(
                wire::NOT_READY,
                format!("workspace plugin '{}' failed: {err}", plugin.plugin_id),
            )
            .with_data(json!({
                "code": "workspace_plugin_failed",
                "plugin_id": plugin.plugin_id,
                "detail": err,
            })));
        }
        self.workspace_backend_status(backend_id)
    }

    pub async fn call_workspace_rpc(
        self: &Arc<Self>,
        backend_id: &str,
        method: &str,
        params: Value,
        rpc_timeout: Duration,
    ) -> Result<Value, RpcError> {
        let (plugin_id, _) = self.ensure_workspace_backend(backend_id).await?;
        self.call_daemon_rpc(&plugin_id, method, params, rpc_timeout)
            .await
    }

    /// A host-side edit can disable a worker's running tool. Do not launch
    /// unrelated or as-yet unused plugins when reflecting that change.
    pub(crate) async fn reconcile_tool_if_running(self: &Arc<Self>, id: &str) {
        let running = self.slots.lock().is_ok_and(|slots| {
            slots
                .get(id)
                .is_some_and(|slot| slot.rpc_kind == Some(RpcKind::Tool) && slot.state.is_active())
        });
        if running {
            self.reconcile_one(id, false, false).await;
        }
    }

    /// Bind the operator RPC to the generation selected before writing.
    pub(crate) async fn call_tool_daemon_rpc(
        self: &Arc<Self>,
        id: &str,
        method: &str,
        params: Value,
        rpc_timeout: Duration,
    ) -> Result<Value, RpcError> {
        let spec = self
            .read_launch_spec(id)
            .await?
            .ok_or_else(|| not_found_error(id))?;
        let generation = self.tool_generation(&spec).await?;
        self.call_daemon_rpc_inner(id, Some(generation), method, params, rpc_timeout, None)
            .await
    }

    /// Close only the affected session. A lifecycle transition must never
    /// start a new daemon or send an old cancellation to its replacement.
    pub(crate) async fn close_browser_session(
        &self,
        session: uuid::Uuid,
        cancelled_generation: Option<u64>,
    ) -> Result<(), RpcError> {
        let id = crate::plugin_registry::PRESET_BROWSER_ID;
        let generation = self.slots.lock().ok().and_then(|slots| {
            slots
                .get(id)
                .filter(|s| s.rpc_kind == Some(RpcKind::Tool) && s.state.is_active())
                .map(|s| s.generation)
        });
        let Some(generation) = generation else {
            return Ok(());
        };
        if cancelled_generation.is_some_and(|expected| expected != generation)
            || !self.registry.browser_enabled()
        {
            return Ok(());
        }
        self.call_daemon_rpc_inner(
            id, Some(generation), "browser.control",
            json!({"action":"close","session_id":session,"cancel_tool":cancelled_generation.is_some()}),
            Duration::from_secs(5), None,
        ).await.map(|_| ())
    }

    async fn tool_generation(self: &Arc<Self>, spec: &LaunchSpec) -> Result<u64, RpcError> {
        if !spec.enabled
            || spec.manifest.kind != "tool"
            || spec.manifest.lifecycle != PluginLifecycle::Daemon
        {
            return Err(RpcError::new(wire::NOT_READY, "tool daemon is not enabled"));
        }
        let id = &spec.id;
        let current = |slot: &Slot| {
            slot.state.is_active()
                && slot.stdin.is_some()
                && slot.rpc_kind == Some(RpcKind::Tool)
                && slot.applied_digest.as_ref() == Some(&spec.manifest_digest)
                && slot.applied_config_revision == Some(spec.config_revision)
        };
        if let Ok(slots) = self.slots.lock()
            && let Some(slot) = slots.get(id)
        {
            if slot.manual_stop {
                return Err(RpcError::new(
                    wire::NOT_READY,
                    "tool daemon is manually stopped",
                ));
            }
            if current(slot) {
                return Ok(slot.generation);
            }
        }
        let outcome = self.reconcile_one(id, false, true).await;
        if let Some(err) = outcome.error {
            return Err(RpcError::new(
                wire::NOT_READY,
                format!("tool daemon '{id}' failed: {err}"),
            ));
        }
        let slots = self
            .slots
            .lock()
            .map_err(|_| storage_error("supervisor_lock_poisoned"))?;
        slots
            .get(id)
            .filter(|s| current(s))
            .map(|s| s.generation)
            .ok_or_else(|| RpcError::new(wire::NOT_READY, "tool daemon is unavailable or changed"))
    }

    /// Invokes a declared adaptor tool on an enabled `kind == "tool"` plugin using
    /// bounded JSON-RPC 2.0 over stdio (`tool.invoke`). No shell is invoked, host
    /// env is filtered strictly to `env_allowlist`, stdin secret config bytes are
    /// zeroized immediately after write, and the child process group is reaped on
    /// timeout or failure. Output must be treated by callers as untrusted data.
    pub async fn invoke_tool(
        self: &Arc<Self>,
        wire_name: &str,
        arguments: Value,
        workspace_dir: Option<&Path>,
    ) -> Result<Value, RpcError> {
        self.invoke_tool_with_context(
            wire_name,
            arguments,
            workspace_dir,
            json!({}),
            CancellationToken::new(),
        )
        .await
        .map(|(value, _)| value)
    }

    pub(crate) async fn invoke_tool_with_context(
        self: &Arc<Self>,
        wire_name: &str,
        arguments: Value,
        workspace_dir: Option<&Path>,
        mut context: Value,
        cancel: CancellationToken,
    ) -> Result<(Value, Vec<crate::tools::Artifact>), RpcError> {
        let tool = self
            .registry
            .enabled_adaptor_tools()
            .into_iter()
            .find(|item| item.wire_name == wire_name)
            .ok_or_else(|| {
                RpcError::new(
                    wire::NOT_FOUND,
                    format!("plugin adaptor tool '{wire_name}' is not enabled"),
                )
            })?;
        let spec = self
            .read_launch_spec(&tool.plugin_id)
            .await?
            .ok_or_else(|| {
                RpcError::new(
                    wire::NOT_FOUND,
                    format!("plugin '{}' is not installed", tool.plugin_id),
                )
            })?;
        if !spec.enabled || spec.manifest.kind != "tool" {
            return Err(RpcError::new(
                wire::CONFLICT,
                format!("plugin '{}' is not an enabled tool plugin", tool.plugin_id),
            ));
        }
        if !spec.source_dir.join(MANIFEST_FILE).is_file() {
            return Err(RpcError::new(
                wire::NOT_READY,
                format!("plugin '{}' source directory is missing", tool.plugin_id),
            ));
        }
        if cancel.is_cancelled() {
            return Err(RpcError::new(wire::NOT_READY, "plugin tool cancelled"));
        }
        let mut result_val = if spec.manifest.lifecycle == PluginLifecycle::Daemon {
            let generation = self.tool_generation(&spec).await?;
            context["tool"] = json!(tool.tool_name);
            context["arguments"] = arguments;
            context["workspace_dir"] = json!(workspace_dir.map(Path::to_string_lossy));
            let browser_session = (spec.id == crate::plugin_registry::PRESET_BROWSER_ID
                && self.registry.browser_enabled())
            .then(|| context["session_id"].as_str()?.parse::<uuid::Uuid>().ok())
            .flatten();
            let result = self
                .call_daemon_rpc_inner(
                    &spec.id,
                    Some(generation),
                    "tool.invoke",
                    context,
                    Duration::from_millis(tool.timeout_ms),
                    Some(&cancel),
                )
                .await;
            // A hung tool may never read another frame. Stop only the generation
            // that owned this call, leaving a concurrent hot reload untouched.
            if let Err(error) = &result
                && error.data.as_ref().is_some_and(|data| {
                    matches!(data["code"].as_str(), Some("timeout" | "tool_cancelled"))
                })
            {
                if let Some(session) = browser_session
                    && self
                        .close_browser_session(session, Some(generation))
                        .await
                        .is_ok()
                {
                    return Err(error.clone());
                }
                let op = self.op_lock(&spec.id);
                let _guard = op.lock().await;
                if self.slots.lock().is_ok_and(|slots| {
                    slots
                        .get(&spec.id)
                        .is_some_and(|s| s.generation == generation && s.state.is_active())
                }) {
                    self.stop_locked(&spec.id, false).await;
                }
            }
            result?
        } else {
            self.invoke_oneshot(&spec, &tool, arguments, workspace_dir, cancel)
                .await?
        };
        let images = result_val
            .as_object_mut()
            .and_then(|obj| obj.remove("pa_image_artifacts"));
        let (artifacts, image_meta) = if let Some(images) = images {
            let data = spec.data_dir;
            tokio::task::spawn_blocking(move || tool_images::import(&data, images))
                .await
                .map_err(|_| storage_error("plugin_image_import_failed"))??
        } else {
            (Vec::new(), Vec::new())
        };
        let serialized_len = serde_json::to_vec(&result_val)
            .map(|v| v.len())
            .unwrap_or(usize::MAX);
        let truncated = serialized_len > MAX_TOOL_RESULT_BYTES;
        if truncated {
            let text = serde_json::to_string(&result_val).unwrap_or_default();
            let mut end = MAX_TOOL_RESULT_BYTES.min(text.len());
            while !text.is_char_boundary(end) {
                end -= 1;
            }
            result_val = json!({
                "truncated": true,
                "preview": &text[..end],
                "original_bytes": serialized_len,
            });
        }
        let mut result = json!({
            "plugin_id": tool.plugin_id,
            "tool": tool.tool_name,
            "untrusted_plugin_output": true,
            "truncated": truncated,
            "result": result_val,
        });
        if !image_meta.is_empty() {
            result["images"] = Value::Array(image_meta);
        }
        Ok((result, artifacts))
    }

    async fn invoke_oneshot(
        &self,
        spec: &LaunchSpec,
        tool: &ResolvedAdaptorTool,
        arguments: Value,
        workspace_dir: Option<&Path>,
        cancel: CancellationToken,
    ) -> Result<Value, RpcError> {
        let program = resolve_plugin_program(&spec.source_dir, &spec.manifest.command);
        let mut cmd = Command::new(program);
        cmd.args(&spec.manifest.args)
            .current_dir(&spec.source_dir)
            .env_clear()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        crate::platform::configure_no_window_tokio(&mut cmd);
        crate::platform::inherit_windows_baseline_env_tokio(&mut cmd);
        for key in &spec.manifest.env_allowlist {
            if key.eq_ignore_ascii_case("PA_DESKTOP_BROWSER_TOKEN") {
                continue;
            }
            if let Some(val) = std::env::var_os(key) {
                cmd.env(key, val);
            }
        }
        cmd.env("PA_PLUGIN_ID", &spec.id);
        cmd.env("PA_PLUGIN_DATA_DIR", &spec.data_dir);
        if let Some(dir) = workspace_dir {
            cmd.env("PA_WORKSPACE_DIR", dir);
        }
        #[cfg(unix)]
        {
            // SAFETY: setpgid(0, 0) is async-signal-safe and places the child in
            // its own process group so timeout cleanup kills grandchildren too.
            unsafe {
                cmd.pre_exec(|| {
                    nix::unistd::setpgid(
                        nix::unistd::Pid::from_raw(0),
                        nix::unistd::Pid::from_raw(0),
                    )
                    .map_err(std::io::Error::from)
                });
            }
        }
        let mut child = cmd.spawn().map_err(|err| {
            RpcError::new(
                wire::NOT_READY,
                format!("failed to spawn plugin '{}': {err}", spec.id),
            )
        })?;
        let child_pid = child.id();
        #[cfg(windows)]
        let _child_job = crate::platform::WindowsJob::attach_tokio_child(
            &child,
            &format!("plugin tool '{}'", spec.id),
        );
        let req_payload = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tool.invoke",
            "params": {
                "tool": tool.tool_name,
                "arguments": arguments,
                "config": spec.config_values,
                "workspace_dir": workspace_dir.map(|p| p.to_string_lossy().into_owned()),
            }
        });
        let mut req_bytes = serde_json::to_vec(&req_payload)
            .map_err(|_| RpcError::new(-32603, "failed to encode plugin tool request"))?;
        req_bytes.push(b'\n');
        if let Some(mut stdin) = child.stdin.take() {
            let write_res = timeout(BOOTSTRAP_WRITE_TIMEOUT, async {
                stdin.write_all(&req_bytes).await?;
                stdin.shutdown().await
            })
            .await;
            req_bytes.fill(0);
            std::hint::black_box(&req_bytes);
            if write_res.is_err() || matches!(write_res, Ok(Err(_))) {
                kill_tool_child(&mut child, child_pid).await;
                return Err(RpcError::new(
                    wire::NOT_READY,
                    format!("failed writing request to plugin '{}'", spec.id),
                ));
            }
        } else {
            req_bytes.fill(0);
            std::hint::black_box(&req_bytes);
        }
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let deadline = Duration::from_millis(tool.timeout_ms);
        let run_fut = async {
            let out_task = async move {
                match stdout {
                    Some(stream) => read_capped(stream, MAX_TOOL_STDOUT_BYTES).await,
                    None => Ok((Vec::new(), false)),
                }
            };
            let err_task = async move {
                match stderr {
                    Some(stream) => read_capped(stream, 8192).await,
                    None => Ok((Vec::new(), false)),
                }
            };
            let (out_res, err_res, status_res) = tokio::join!(out_task, err_task, child.wait());
            (out_res, err_res, status_res)
        };
        let result = tokio::select! {
            result = timeout(deadline, run_fut) => result,
            _ = cancel.cancelled() => {
                kill_tool_child(&mut child, child_pid).await;
                return Err(RpcError::new(wire::NOT_READY,"plugin tool cancelled"));
            }
        };
        let Ok((out_res, err_res, status_res)) = result else {
            kill_tool_child(&mut child, child_pid).await;
            return Err(RpcError::new(
                -32603,
                format!(
                    "plugin tool '{}' timed out after {} ms",
                    tool.wire_name, tool.timeout_ms
                ),
            ));
        };
        let (out_bytes, out_truncated) = out_res.unwrap_or_default();
        let (err_bytes, _) = err_res.unwrap_or_default();
        if !err_bytes.is_empty()
            && let Ok(mut guard) = self.slots.lock()
        {
            let slot = guard.entry(spec.id.clone()).or_default();
            let err_text = String::from_utf8_lossy(&err_bytes);
            for line in err_text.lines().take(8) {
                let mut end = MAX_LINE_BYTES.min(line.len());
                while !line.is_char_boundary(end) {
                    end -= 1;
                }
                slot.logs
                    .push("stderr", line[..end].to_owned(), end < line.len());
            }
        }
        let status = status_res.map_err(|err| {
            RpcError::new(
                -32603,
                format!("failed waiting on plugin '{}': {err}", spec.id),
            )
        })?;
        if out_truncated {
            return Err(RpcError::new(
                -32603,
                format!(
                    "plugin tool '{}' output exceeded 256 KiB cap",
                    tool.wire_name
                ),
            ));
        }
        let stdout_text = String::from_utf8(out_bytes).map_err(|_| {
            RpcError::new(
                -32603,
                format!("plugin tool '{}' emitted non-UTF-8 stdout", tool.wire_name),
            )
        })?;
        let mut parsed_reply: Option<Value> = None;
        for line in stdout_text.lines().rev() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Ok(val) = serde_json::from_str::<Value>(trimmed)
                && val.get("jsonrpc").and_then(Value::as_str) == Some("2.0")
                && val.get("id") == Some(&json!(1))
            {
                parsed_reply = Some(val);
                break;
            }
        }
        let Some(reply) = parsed_reply else {
            let code = status.code().unwrap_or(-1);
            return Err(RpcError::new(
                -32603,
                format!(
                    "plugin tool '{}' exited ({code}) without a valid JSON-RPC 2.0 response",
                    tool.wire_name
                ),
            ));
        };
        if let Some(err_obj) = reply.get("error").filter(|v| !v.is_null()) {
            let msg = err_obj
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("plugin tool returned an error");
            let rpc_code = err_obj
                .get("code")
                .and_then(Value::as_i64)
                .unwrap_or(-32603);
            return Err(RpcError::new(
                rpc_code,
                msg.chars().take(500).collect::<String>(),
            ));
        }
        Ok(reply.get("result").cloned().unwrap_or(Value::Null))
    }

    /// Populates `snapshot.supervised` and `snapshot.managed` from live in-memory state.
    pub fn apply_snapshot(&self, snapshot: &mut RuntimeSnapshot) {
        snapshot.supervised = true;
        snapshot.managed = self
            .slots
            .lock()
            .map(|guard| {
                guard
                    .iter()
                    .map(|(id, slot)| (id.clone(), slot.to_status()))
                    .collect()
            })
            .unwrap_or_default();
    }

    /// Spawns background autostart reconciliation without blocking server startup.
    pub fn spawn_autostart(self: &Arc<Self>) {
        let supervisor = Arc::clone(self);
        tokio::spawn(async move {
            let _ = supervisor.reconcile_all(false).await;
        });
    }

    /// Unified RPC dispatcher covering both registry CRUD (with automatic hot-reload)
    /// and runtime lifecycle controls (`plugin.start`, `plugin.stop`, `plugin.reload`, `plugin.logs`).
    pub async fn dispatch_rpc(
        self: &Arc<Self>,
        method: &'static str,
        params: Value,
        mut snapshot: RuntimeSnapshot,
    ) -> Result<Value, RpcError> {
        match method {
            "plugin.check" => {
                let args: IdParams = parse_params(params)?;
                if args.id != crate::plugin_registry::PRESET_BROWSER_ID
                    || !self.registry.browser_enabled()
                {
                    return Err(RpcError::new(wire::NOT_READY, "browser is not enabled"));
                }
                self.call_tool_daemon_rpc(
                    &args.id,
                    "browser.check",
                    json!({}),
                    Duration::from_secs(15),
                )
                .await
            }
            "plugin.start" => {
                let args: IdParams = parse_params(params)?;
                self.start_plugin(&args.id, snapshot).await
            }
            "plugin.stop" => {
                let args: IdParams = parse_params(params)?;
                self.stop_plugin(&args.id, snapshot).await
            }
            "plugin.reload" => {
                let args: ReloadParams = parse_params(params)?;
                self.reload_rpc(args.id.as_deref(), args.force, snapshot)
                    .await
            }
            "plugin.logs" => {
                let args: LogsParams = parse_params(params)?;
                self.logs_rpc(&args.id, args.tail.unwrap_or(DEFAULT_LOG_TAIL))
            }
            "plugin.list"
            | "plugin.get"
            | "plugin.inspect"
            | "plugin.config.get"
            | "capabilities.manifest" => {
                self.apply_snapshot(&mut snapshot);
                let registry = Arc::clone(&self.registry);
                tokio::task::spawn_blocking(move || {
                    registry.dispatch_rpc(method, params, &snapshot)
                })
                .await
                .map_err(|_| storage_error("plugin_registry_task_failed"))?
            }
            "plugin.install" | "plugin.uninstall" | "plugin.enable" | "plugin.disable"
            | "plugin.update" | "plugin.config.set" => {
                self.apply_snapshot(&mut snapshot);
                let registry = Arc::clone(&self.registry);
                let mut result = tokio::task::spawn_blocking(move || {
                    registry.dispatch_rpc(method, params, &snapshot)
                })
                .await
                .map_err(|_| storage_error("plugin_registry_task_failed"))??;

                let target_id = extract_target_id(method, &result);
                if let Some(id) = target_id {
                    let outcome = self.reconcile_one(&id, false, false).await;
                    self.registry.clear_restart_required(&id);
                    let mut refreshed = RuntimeSnapshot::default();
                    self.apply_snapshot(&mut refreshed);
                    if method != "plugin.uninstall" {
                        let reg = Arc::clone(&self.registry);
                        let id_clone = id.clone();
                        if let Ok(Ok(Some(view))) = tokio::task::spawn_blocking(move || {
                            reg.plugin_view(&id_clone, &refreshed)
                        })
                        .await
                            && let Some(obj) = result.as_object_mut()
                        {
                            obj.insert("plugin".to_string(), view);
                        }
                    }
                    if let Some(obj) = result.as_object_mut() {
                        let still_stale = obj
                            .get("plugin")
                            .and_then(|p| p.get("restart_required"))
                            .and_then(Value::as_bool)
                            .unwrap_or(false);
                        obj.insert("restart_required".to_string(), json!(still_stale));
                        obj.insert("hot_reloaded".to_string(), json!(true));
                        obj.insert("hot_reload_action".to_string(), json!(outcome.action));
                        if let Some(err) = outcome.error {
                            obj.insert("hot_reload_error".to_string(), json!(err));
                        }
                    }
                }
                Ok(result)
            }
            _ => Err(RpcError::new(
                -32601,
                format!("unknown plugin method: {method}"),
            )),
        }
    }

    pub async fn start_plugin(
        self: &Arc<Self>,
        id: &str,
        mut snapshot: RuntimeSnapshot,
    ) -> Result<Value, RpcError> {
        validate_plugin_id(id)?;
        if id == BUILTIN_WEBUI_ID {
            return Err(ingress_host_error(id));
        }
        if self.shutting_down.load(Ordering::Acquire) {
            return Err(RpcError::new(
                wire::NOT_READY,
                "supervisor is shutting down",
            ));
        }
        let op = self.op_lock(id);
        let _guard = op.lock().await;
        let spec = self
            .read_launch_spec(id)
            .await?
            .ok_or_else(|| not_found_error(id))?;
        if !spec.enabled {
            return Err(RpcError::new(
                wire::CONFLICT,
                format!("plugin '{id}' is disabled; enable it before starting"),
            )
            .with_data(json!({"code": "plugin_disabled", "id": id})));
        }
        if spec.manifest.lifecycle == PluginLifecycle::Oneshot {
            return Err(RpcError::new(
                wire::CONFLICT,
                format!("plugin '{id}' uses oneshot lifecycle and runs per request"),
            )
            .with_data(json!({"code": "plugin_oneshot_not_daemon", "id": id})));
        }
        if !spec.source_dir.join(MANIFEST_FILE).is_file() {
            self.mark_error(id, "source_manifest_missing");
            return Err(RpcError::new(
                wire::CONFLICT,
                format!("plugin '{id}' source directory or plugin.json is missing"),
            )
            .with_data(json!({"code": "manifest_not_found", "id": id})));
        }
        let already_running = self
            .slots
            .lock()
            .ok()
            .and_then(|g| g.get(id).map(|s| s.state.is_active()))
            .unwrap_or(false);
        if !already_running {
            self.stop_locked(id, false).await;
            if let Err(err) = self.spawn_locked(spec, 0).await {
                return Err(RpcError::new(
                    wire::CONFLICT,
                    format!("failed to start plugin '{id}': {err}"),
                )
                .with_data(json!({"code": "plugin_spawn_failed", "id": id, "detail": err})));
            }
        }
        self.registry.clear_restart_required(id);
        self.apply_snapshot(&mut snapshot);
        let view = self.read_plugin_view(id, snapshot).await?;
        Ok(json!({
            "started": !already_running,
            "already_running": already_running,
            "plugin": view,
        }))
    }

    pub async fn stop_plugin(
        self: &Arc<Self>,
        id: &str,
        mut snapshot: RuntimeSnapshot,
    ) -> Result<Value, RpcError> {
        validate_plugin_id(id)?;
        if id == BUILTIN_WEBUI_ID {
            return Err(ingress_host_error(id));
        }
        let op = self.op_lock(id);
        let _guard = op.lock().await;
        let spec = self
            .read_launch_spec(id)
            .await?
            .ok_or_else(|| not_found_error(id))?;
        let was_active = self.stop_locked(id, true).await;
        if spec.manifest.lifecycle == PluginLifecycle::Oneshot
            && let Ok(mut guard) = self.slots.lock()
            && let Some(slot) = guard.get_mut(id)
        {
            slot.state = if spec.enabled {
                ProcessState::Ready
            } else {
                ProcessState::Stopped
            };
        }
        self.apply_snapshot(&mut snapshot);
        let view = self.read_plugin_view(id, snapshot).await?;
        Ok(json!({
            "stopped": was_active,
            "plugin": view,
        }))
    }

    async fn reload_rpc(
        self: &Arc<Self>,
        id: Option<&str>,
        force: bool,
        mut snapshot: RuntimeSnapshot,
    ) -> Result<Value, RpcError> {
        if self.shutting_down.load(Ordering::Acquire) {
            return Err(RpcError::new(
                wire::NOT_READY,
                "supervisor is shutting down",
            ));
        }
        if let Some(id) = id {
            validate_plugin_id(id)?;
            if id == BUILTIN_WEBUI_ID {
                return Err(ingress_host_error(id));
            }
            if self.read_launch_spec(id).await?.is_none() {
                return Err(not_found_error(id));
            }
            let outcome = self.reconcile_one(id, force, force).await;
            self.registry.clear_restart_required(id);
            self.apply_snapshot(&mut snapshot);
            let view = self.read_plugin_view(id, snapshot).await?;
            return Ok(json!({
                "id": outcome.id,
                "action": outcome.action,
                "error": outcome.error,
                "plugin": view,
                "restart_required": false,
            }));
        }
        let outcomes = self.reconcile_all(force).await?;
        self.registry.clear_all_restart_required();
        self.apply_snapshot(&mut snapshot);
        let results: Vec<Value> = outcomes
            .into_iter()
            .map(|o| json!({"id": o.id, "action": o.action, "error": o.error}))
            .collect();
        let registry = Arc::clone(&self.registry);
        let list = tokio::task::spawn_blocking(move || {
            registry.dispatch_rpc("plugin.list", json!({}), &snapshot)
        })
        .await
        .map_err(|_| storage_error("plugin_registry_task_failed"))??;
        Ok(json!({
            "results": results,
            "plugins": list["plugins"],
            "revision": list["revision"],
            "restart_required": list["restart_required"],
        }))
    }

    fn logs_rpc(&self, id: &str, tail: usize) -> Result<Value, RpcError> {
        validate_plugin_id(id)?;
        if id == BUILTIN_WEBUI_ID {
            return Ok(json!({
                "id": id,
                "entries": [],
                "dropped": 0,
                "note": "builtin_ingress_logs_in_core_log",
            }));
        }
        let guard = self
            .slots
            .lock()
            .map_err(|_| storage_error("supervisor_lock_poisoned"))?;
        let (entries, dropped) = guard
            .get(id)
            .map(|slot| slot.logs.tail(tail))
            .unwrap_or_else(|| (Vec::new(), 0));
        Ok(json!({
            "id": id,
            "entries": entries,
            "dropped": dropped,
        }))
    }

    async fn reconcile_all(
        self: &Arc<Self>,
        force: bool,
    ) -> Result<Vec<ReconcileOutcome>, RpcError> {
        if self.shutting_down.load(Ordering::Acquire) {
            return Ok(Vec::new());
        }
        let reg = Arc::clone(&self.registry);
        let specs = tokio::task::spawn_blocking(move || reg.all_launch_specs())
            .await
            .map_err(|_| storage_error("plugin_registry_task_failed"))??;
        let mut ids: Vec<String> = specs.into_iter().map(|s| s.id).collect();
        if let Ok(guard) = self.slots.lock() {
            for existing in guard.keys() {
                if !ids.contains(existing) {
                    ids.push(existing.clone());
                }
            }
        }
        ids.sort();
        let futs = ids.into_iter().map(|id| {
            let sup = Arc::clone(self);
            async move { sup.reconcile_one(&id, force, false).await }
        });
        Ok(join_all(futs).await)
    }

    async fn reconcile_one(
        self: &Arc<Self>,
        id: &str,
        force_restart: bool,
        explicit_start: bool,
    ) -> ReconcileOutcome {
        if self.shutting_down.load(Ordering::Acquire) || id == BUILTIN_WEBUI_ID {
            return ReconcileOutcome {
                id: id.to_string(),
                action: "skipped",
                error: None,
            };
        }
        let op = self.op_lock(id);
        let _guard = op.lock().await;
        let spec = match self.read_launch_spec(id).await {
            Ok(spec) => spec,
            Err(err) => {
                return ReconcileOutcome {
                    id: id.to_string(),
                    action: "error",
                    error: Some(err.message),
                };
            }
        };
        let Some(spec) = spec else {
            self.stop_locked(id, false).await;
            if let Ok(mut guard) = self.slots.lock() {
                guard.remove(id);
            }
            return ReconcileOutcome {
                id: id.to_string(),
                action: "removed",
                error: None,
            };
        };
        if !spec.enabled {
            let was = self.stop_locked(id, false).await;
            if let Ok(mut guard) = self.slots.lock() {
                let slot = guard.entry(id.to_string()).or_default();
                slot.state = ProcessState::Stopped;
                slot.applied_digest = None;
                slot.applied_config_revision = None;
                slot.last_error = None;
                slot.manual_stop = false;
            }
            return ReconcileOutcome {
                id: id.to_string(),
                action: if was { "stopped" } else { "disabled" },
                error: None,
            };
        }
        if !spec.source_dir.join(MANIFEST_FILE).is_file() {
            self.stop_locked(id, false).await;
            self.mark_error(id, "source_manifest_missing");
            return ReconcileOutcome {
                id: id.to_string(),
                action: "error",
                error: Some("source_manifest_missing".to_string()),
            };
        }
        if spec.manifest.lifecycle == PluginLifecycle::Oneshot {
            self.stop_locked(id, false).await;
            if let Ok(mut guard) = self.slots.lock() {
                let slot = guard.entry(id.to_string()).or_default();
                slot.state = ProcessState::Ready;
                slot.pid = None;
                slot.last_error = None;
                slot.manual_stop = false;
                slot.applied_digest = Some(spec.manifest_digest);
                slot.applied_config_revision = Some(spec.config_revision);
            }
            return ReconcileOutcome {
                id: id.to_string(),
                action: "ready",
                error: None,
            };
        }

        // Daemon lifecycle reconciliation.
        let (is_active, same_spec, manual_stop) = self
            .slots
            .lock()
            .ok()
            .and_then(|guard| {
                guard.get(id).map(|slot| {
                    let same = slot.applied_digest.as_deref()
                        == Some(spec.manifest_digest.as_str())
                        && slot.applied_config_revision == Some(spec.config_revision);
                    (slot.state.is_active(), same, slot.manual_stop)
                })
            })
            .unwrap_or((false, false, false));

        if is_active {
            if !force_restart && same_spec {
                return ReconcileOutcome {
                    id: id.to_string(),
                    action: "unchanged",
                    error: None,
                };
            }
            self.stop_locked(id, false).await;
            return match self.spawn_locked(spec, 0).await {
                Ok(()) => ReconcileOutcome {
                    id: id.to_string(),
                    action: "restarted",
                    error: None,
                },
                Err(err) => ReconcileOutcome {
                    id: id.to_string(),
                    action: "failed",
                    error: Some(err),
                },
            };
        }

        let should_start =
            explicit_start || force_restart || (spec.manifest.autostart && !manual_stop);
        if !should_start {
            return ReconcileOutcome {
                id: id.to_string(),
                action: "stopped",
                error: None,
            };
        }
        self.stop_locked(id, false).await;
        match self.spawn_locked(spec, 0).await {
            Ok(()) => ReconcileOutcome {
                id: id.to_string(),
                action: "started",
                error: None,
            },
            Err(err) => ReconcileOutcome {
                id: id.to_string(),
                action: "failed",
                error: Some(err),
            },
        }
    }

    /// Gracefully stops every managed plugin process and waits for OS reap.
    pub async fn shutdown(self: &Arc<Self>) {
        self.shutting_down.store(true, Ordering::Release);
        let ids: Vec<String> = self
            .slots
            .lock()
            .map(|guard| guard.keys().cloned().collect())
            .unwrap_or_default();
        let futs = ids.into_iter().map(|id| {
            let sup = Arc::clone(self);
            async move {
                let op = sup.op_lock(&id);
                let _guard = op.lock().await;
                sup.stop_locked(&id, false).await;
            }
        });
        join_all(futs).await;
    }

    fn spawn_locked<'a>(
        self: &'a Arc<Self>,
        spec: LaunchSpec,
        attempt: u32,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send + 'a>> {
        Box::pin(async move {
            let id = spec.id.clone();
            if let Err(err) = settings_file::ensure_private_dir(&spec.data_dir) {
                let msg = format!("data_dir_error: {}", err.kind_without_durability());
                self.mark_failed(&id, msg.clone(), attempt);
                return Err(msg);
            }

            let is_workspace = spec.manifest.kind == "workspace";
            let rpc_kind = match spec.manifest.kind.as_str() {
                "workspace" => Some(RpcKind::Workspace),
                "tool" => Some(RpcKind::Tool),
                _ => None,
            };
            let my_gen = {
                let mut guard = self
                    .slots
                    .lock()
                    .map_err(|_| "supervisor_lock_poisoned".to_string())?;
                let slot = guard.entry(id.clone()).or_default();
                slot.cancel.cancel();
                slot.fail_all_pending("plugin restarting");
                slot.generation = slot.generation.saturating_add(1);
                slot.state = ProcessState::Starting;
                slot.pid = None;
                slot.restart_attempt = attempt;
                slot.started_at = Some(now_rfc3339());
                slot.stopped_at = None;
                slot.last_exit_code = None;
                slot.last_error = None;
                slot.applied_digest = Some(spec.manifest_digest.clone());
                slot.applied_config_revision = Some(spec.config_revision);
                slot.ready_signaled = false;
                slot.stop_requested = false;
                slot.manual_stop = false;
                slot.shutdown_timeout_ms = spec.manifest.shutdown_timeout_ms;
                slot.rpc_kind = rpc_kind;
                slot.stdin = None;
                slot.workspace_handshake = None;
                slot.cancel = CancellationToken::new();
                slot.kill = CancellationToken::new();
                slot.exited = CancellationToken::new();
                slot.generation
            };

            let program = resolve_plugin_program(&spec.source_dir, &spec.manifest.command);
            let mut cmd = Command::new(program);
            cmd.args(&spec.manifest.args)
                .current_dir(&spec.source_dir)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true)
                .env_clear();
            crate::platform::configure_no_window_tokio(&mut cmd);
            crate::platform::inherit_windows_baseline_env_tokio(&mut cmd);
            for key in &spec.manifest.env_allowlist {
                if key.eq_ignore_ascii_case("PA_DESKTOP_BROWSER_TOKEN") {
                    continue;
                }
                if let Some(value) = std::env::var_os(key) {
                    cmd.env(key, value);
                }
            }
            cmd.env("PA_PLUGIN_ID", &spec.id)
                .env("PA_PLUGIN_GENERATION", my_gen.to_string())
                .env("PA_PLUGIN_DATA_DIR", &spec.data_dir)
                .env("PA_PLUGIN_MANIFEST_DIGEST", &spec.manifest_digest);

            #[cfg(unix)]
            {
                // SAFETY: `setpgid(0, 0)` is async-signal-safe per POSIX.1-2008 and places
                // the plugin child into its own process group so stop/shutdown cleanly reaps
                // any descendant subprocesses without affecting the Core process group.
                unsafe {
                    cmd.pre_exec(|| {
                        nix::unistd::setpgid(
                            nix::unistd::Pid::from_raw(0),
                            nix::unistd::Pid::from_raw(0),
                        )
                        .map_err(std::io::Error::from)
                    });
                }
            }

            let mut child = match cmd.spawn() {
                Ok(child) => child,
                Err(err) => {
                    let msg = format!("spawn_failed: {:?}", err.kind());
                    self.mark_failed_for_gen(&id, my_gen, msg.clone(), attempt);
                    return Err(msg);
                }
            };

            let pid = child.id();
            #[cfg(windows)]
            let child_job = crate::platform::WindowsJob::attach_tokio_child(
                &child,
                &format!("plugin '{}'", spec.id),
            );
            let mut stdin = child.stdin.take();
            let stdout = child.stdout.take();
            let stderr = child.stderr.take();

            // Deliver private bootstrap envelope over stdin without logging config/secrets.
            if let Some(mut pipe) = stdin.take() {
                let bootstrap = json!({
                    "v": 1,
                    "type": "plugin.bootstrap",
                    "id": spec.id,
                    "generation": my_gen,
                    "manifest_digest": spec.manifest_digest,
                    "config_revision": spec.config_revision,
                    "data_dir": spec.data_dir.to_string_lossy(),
                    "config": spec.config_values,
                });
                #[cfg(windows)]
                let bootstrap = {
                    let mut envelope = bootstrap;
                    if spec.id == crate::plugin_registry::PRESET_BROWSER_ID
                        && self.registry.browser_enabled()
                        && let Ok(token) = std::env::var("PA_DESKTOP_BROWSER_TOKEN")
                    {
                        envelope["desktop_browser"] = token.into();
                    }
                    envelope
                };
                if let Ok(mut line) = serde_json::to_vec(&bootstrap) {
                    line.push(b'\n');
                    let write_res = timeout(BOOTSTRAP_WRITE_TIMEOUT, async {
                        pipe.write_all(&line).await?;
                        pipe.flush().await
                    })
                    .await;
                    // Zeroize serialized bootstrap buffer carrying potential plugin secrets.
                    line.fill(0);
                    std::hint::black_box(&line);
                    if matches!(write_res, Ok(Ok(()))) {
                        stdin = Some(pipe);
                    }
                }
            }

            let (cancel, kill, exited) = {
                let mut guard = self
                    .slots
                    .lock()
                    .map_err(|_| "supervisor_lock_poisoned".to_string())?;
                let slot = guard.entry(id.clone()).or_default();
                slot.pid = pid;
                slot.stdin = stdin.map(|pipe| Arc::new(AsyncMutex::new(pipe)));
                if !is_workspace && spec.manifest.startup_grace_ms == 0 {
                    slot.state = ProcessState::Running;
                    slot.restart_attempt = 0;
                }
                (slot.cancel.clone(), slot.kill.clone(), slot.exited.clone())
            };

            if let Some(out) = stdout {
                let sup = Arc::clone(self);
                let pid_id = id.clone();
                tokio::spawn(async move {
                    sup.drain_stream(out, "stdout", &pid_id, my_gen, true, rpc_kind.is_some())
                        .await;
                });
            }
            if let Some(err_stream) = stderr {
                let sup = Arc::clone(self);
                let pid_id = id.clone();
                tokio::spawn(async move {
                    sup.drain_stream(err_stream, "stderr", &pid_id, my_gen, false, false)
                        .await;
                });
            }

            if !is_workspace && spec.manifest.startup_grace_ms > 0 {
                let sup = Arc::clone(self);
                let grace_id = id.clone();
                let grace_cancel = cancel.clone();
                let grace_ms = spec.manifest.startup_grace_ms;
                tokio::spawn(async move {
                    tokio::select! {
                        _ = grace_cancel.cancelled() => {}
                        _ = sleep(Duration::from_millis(grace_ms)) => {
                            if let Ok(mut guard) = sup.slots.lock()
                                && let Some(slot) = guard.get_mut(&grace_id)
                                && slot.generation == my_gen
                                && slot.state == ProcessState::Starting
                            {
                                slot.state = ProcessState::Running;
                                slot.restart_attempt = 0;
                            }
                        }
                    }
                });
            }

            // Process exit watcher with monotonic generation fencing and capped backoff.
            let sup = Arc::clone(self);
            let watcher_id = id.clone();
            let watcher_kill = kill.clone();
            let watcher_exited = exited.clone();
            let policy = spec.manifest.restart_policy;
            let max_attempts = spec.manifest.max_restart_attempts;
            tokio::spawn(async move {
                let status = tokio::select! {
                    res = child.wait() => res,
                    _ = watcher_kill.cancelled() => {
                        #[cfg(windows)]
                        if let Some(ref job) = child_job {
                            job.terminate(1);
                        }
                        let _ = child.start_kill();
                        child.wait().await
                    }
                };
                // A tool process may own a local browser that outlives its
                // crashed parent. Reap the isolated group before a restart.
                #[cfg(unix)]
                if rpc_kind == Some(RpcKind::Tool)
                    && let Some(pgid) = pid.and_then(|p| i32::try_from(p).ok())
                    && pgid > 1
                {
                    let _ = nix::sys::signal::killpg(
                        nix::unistd::Pid::from_raw(pgid),
                        nix::sys::signal::Signal::SIGKILL,
                    );
                }
                #[cfg(windows)]
                drop(child_job);
                watcher_exited.cancel();

                let (exit_code, exit_desc, clean_exit) = match status {
                    Ok(st) => {
                        let code = st.code();
                        #[cfg(unix)]
                        let sig = {
                            use std::os::unix::process::ExitStatusExt;
                            st.signal()
                        };
                        #[cfg(not(unix))]
                        let sig: Option<i32> = None;
                        if st.success() {
                            (code, None, true)
                        } else if let Some(c) = code {
                            (Some(c), Some(format!("exited_with_code({c})")), false)
                        } else if let Some(s) = sig {
                            (None, Some(format!("terminated_by_signal({s})")), false)
                        } else {
                            (None, Some("exited_abnormally".to_string()), false)
                        }
                    }
                    Err(err) => (None, Some(format!("wait_error: {:?}", err.kind())), false),
                };

                let schedule_backoff = {
                    let Ok(mut guard) = sup.slots.lock() else {
                        return;
                    };
                    let Some(slot) = guard.get_mut(&watcher_id) else {
                        return;
                    };
                    if slot.generation != my_gen {
                        return;
                    }
                    slot.pid = None;
                    slot.stdin = None;
                    slot.workspace_handshake = None;
                    slot.fail_all_pending("plugin process exited");
                    slot.stopped_at = Some(now_rfc3339());
                    slot.last_exit_code = exit_code;
                    slot.cancel.cancel();

                    if slot.stop_requested || sup.shutting_down.load(Ordering::Acquire) {
                        if slot.state != ProcessState::Failed {
                            slot.state = ProcessState::Stopped;
                        }
                        None
                    } else {
                        let wants_restart = match policy {
                            RestartPolicy::Never => false,
                            RestartPolicy::OnFailure => !clean_exit,
                            RestartPolicy::Always => true,
                        };
                        if wants_restart && slot.restart_attempt < max_attempts {
                            let next_attempt = slot.restart_attempt.saturating_add(1);
                            slot.restart_attempt = next_attempt;
                            slot.state = ProcessState::Backoff;
                            slot.last_error = exit_desc;
                            slot.cancel = CancellationToken::new();
                            let delay_ms = BACKOFF_BASE_MS
                                .saturating_mul(
                                    1u64.checked_shl(next_attempt.saturating_sub(1))
                                        .unwrap_or(u64::MAX),
                                )
                                .min(BACKOFF_MAX_MS);
                            Some((next_attempt, delay_ms, slot.cancel.clone()))
                        } else if clean_exit {
                            slot.state = ProcessState::Stopped;
                            slot.last_error = None;
                            None
                        } else {
                            slot.state = ProcessState::Failed;
                            slot.last_error = exit_desc;
                            None
                        }
                    }
                };

                if let Some((next_attempt, delay_ms, backoff_cancel)) = schedule_backoff {
                    tokio::select! {
                        _ = backoff_cancel.cancelled() => {}
                        _ = sleep(Duration::from_millis(delay_ms)) => {
                            sup.respawn_after_backoff(&watcher_id, my_gen, next_attempt).await;
                        }
                    }
                }
            });

            if is_workspace {
                let declared = spec
                    .manifest
                    .provides
                    .workspace
                    .as_ref()
                    .ok_or_else(|| "missing provides.workspace declaration".to_string())?;
                let handshake_result = self
                    .perform_workspace_handshake(&id, my_gen, &declared.id)
                    .await;
                match handshake_result {
                    Ok(hs) => {
                        if let Ok(mut guard) = self.slots.lock()
                            && let Some(slot) = guard.get_mut(&id)
                            && slot.generation == my_gen
                            && slot.state == ProcessState::Starting
                        {
                            slot.workspace_handshake = Some(hs);
                            slot.ready_signaled = true;
                            slot.state = ProcessState::Running;
                            slot.restart_attempt = 0;
                        }
                    }
                    Err(reason) => {
                        let msg = format!("workspace_handshake_failed: {reason}");
                        if let Ok(mut guard) = self.slots.lock()
                            && let Some(slot) = guard.get_mut(&id)
                            && slot.generation == my_gen
                        {
                            slot.stop_requested = true;
                            slot.manual_stop = true;
                            slot.cancel.cancel();
                            slot.stdin = None;
                            slot.workspace_handshake = None;
                            slot.fail_all_pending(&msg);
                            slot.state = ProcessState::Failed;
                            slot.restart_attempt = attempt;
                            slot.last_error = Some(msg.clone());
                            slot.stopped_at = Some(now_rfc3339());
                        }
                        #[cfg(unix)]
                        if let Some(raw_pid) = pid
                            && let Ok(pgid) = i32::try_from(raw_pid)
                            && pgid > 0
                        {
                            let _ = nix::sys::signal::killpg(
                                nix::unistd::Pid::from_raw(pgid),
                                nix::sys::signal::Signal::SIGKILL,
                            );
                        }
                        kill.cancel();
                        let _ = timeout(KILL_REAP_TIMEOUT, exited.cancelled()).await;
                        return Err(msg);
                    }
                }
            }

            Ok(())
        })
    }

    async fn respawn_after_backoff(self: &Arc<Self>, id: &str, expected_gen: u64, attempt: u32) {
        if self.shutting_down.load(Ordering::Acquire) {
            return;
        }
        let op = self.op_lock(id);
        let _guard = op.lock().await;
        let still_waiting = self
            .slots
            .lock()
            .ok()
            .and_then(|g| {
                g.get(id).map(|s| {
                    s.generation == expected_gen
                        && s.state == ProcessState::Backoff
                        && !s.stop_requested
                })
            })
            .unwrap_or(false);
        if !still_waiting {
            return;
        }
        match self.read_launch_spec(id).await {
            Ok(Some(spec))
                if spec.enabled
                    && spec.manifest.lifecycle == PluginLifecycle::Daemon
                    && spec.source_dir.join(MANIFEST_FILE).is_file() =>
            {
                let _ = self.spawn_locked(spec, attempt).await;
            }
            _ => {
                if let Ok(mut guard) = self.slots.lock()
                    && let Some(slot) = guard.get_mut(id)
                    && slot.generation == expected_gen
                {
                    slot.state = ProcessState::Stopped;
                }
            }
        }
    }

    /// Stops any live child or pending backoff timer for `id` (caller MUST hold `op_lock(id)`).
    async fn stop_locked(&self, id: &str, manual: bool) -> bool {
        let info = {
            let Ok(mut guard) = self.slots.lock() else {
                return false;
            };
            let Some(slot) = guard.get_mut(id) else {
                return false;
            };
            let had_activity = matches!(
                slot.state,
                ProcessState::Starting
                    | ProcessState::Running
                    | ProcessState::Backoff
                    | ProcessState::Stopping
            );
            slot.stop_requested = true;
            if manual {
                slot.manual_stop = true;
            }
            // Cancel grace or backoff timer immediately.
            slot.cancel.cancel();
            // Drop stdin first so cooperative stdio plugins exit cleanly on EOF.
            let _ = slot.stdin.take();
            slot.workspace_handshake = None;
            slot.fail_all_pending("plugin stopping");
            if slot.exited.is_cancelled() {
                slot.pid = None;
                if matches!(slot.state, ProcessState::Backoff | ProcessState::Stopping) {
                    slot.state = ProcessState::Stopped;
                }
                return had_activity;
            }
            slot.state = ProcessState::Stopping;
            (
                had_activity,
                slot.pid,
                slot.shutdown_timeout_ms,
                slot.kill.clone(),
                slot.exited.clone(),
            )
        };

        #[cfg_attr(not(unix), allow(unused_variables))]
        let (had_activity, pid, shutdown_timeout_ms, kill_token, exited) = info;

        #[cfg(unix)]
        if !exited.is_cancelled()
            && let Some(raw_pid) = pid
            && let Ok(pgid) = i32::try_from(raw_pid)
            && pgid > 0
        {
            let _ = nix::sys::signal::killpg(
                nix::unistd::Pid::from_raw(pgid),
                nix::sys::signal::Signal::SIGTERM,
            );
        }

        if timeout(
            Duration::from_millis(shutdown_timeout_ms),
            exited.cancelled(),
        )
        .await
        .is_err()
        {
            #[cfg(unix)]
            if !exited.is_cancelled()
                && let Some(raw_pid) = pid
                && let Ok(pgid) = i32::try_from(raw_pid)
                && pgid > 0
            {
                let _ = nix::sys::signal::killpg(
                    nix::unistd::Pid::from_raw(pgid),
                    nix::sys::signal::Signal::SIGKILL,
                );
            }
            kill_token.cancel();
            let _ = timeout(KILL_REAP_TIMEOUT, exited.cancelled()).await;
        }

        if let Ok(mut guard) = self.slots.lock()
            && let Some(slot) = guard.get_mut(id)
        {
            slot.pid = None;
            slot.stdin = None;
            slot.state = ProcessState::Stopped;
            slot.stopped_at = Some(now_rfc3339());
        }
        had_activity
    }

    async fn perform_workspace_handshake(
        &self,
        plugin_id: &str,
        my_gen: u64,
        expected_backend_id: &str,
    ) -> Result<HandshakeResult, String> {
        let params = json!(HandshakeParams {
            protocol: workspace_proto::protocol_version(),
            core_version: pa_plugin_protocol::APP_VERSION.to_string(),
        });
        let raw = self
            .call_daemon_rpc_inner(
                plugin_id,
                Some(my_gen),
                workspace_proto::METHOD_HANDSHAKE,
                params,
                WORKSPACE_HANDSHAKE_TIMEOUT,
                None,
            )
            .await
            .map_err(|err| err.message)?;
        let handshake: HandshakeResult =
            serde_json::from_value(raw).map_err(|_| "invalid_handshake_response".to_string())?;
        handshake
            .validate(expected_backend_id)
            .map_err(str::to_string)?;
        Ok(handshake)
    }

    async fn drain_stream<R: AsyncRead + Unpin>(
        &self,
        mut stream: R,
        label: &'static str,
        id: &str,
        my_gen: u64,
        detect_ready: bool,
        rpc_capable: bool,
    ) {
        let cap = if rpc_capable {
            MAX_FRAME_BYTES
        } else {
            MAX_LINE_BYTES
        };
        let mut chunk = [0u8; 4096];
        let mut pending = Vec::new();
        let mut truncated = false;
        while let Ok(n) = stream.read(&mut chunk).await {
            if n == 0 {
                break;
            }
            for &byte in &chunk[..n] {
                if byte == b'\n' {
                    self.record_line(
                        id,
                        my_gen,
                        label,
                        &pending,
                        truncated,
                        detect_ready,
                        rpc_capable,
                    );
                    pending.clear();
                    truncated = false;
                } else if byte == b'\r' {
                    continue;
                } else if pending.len() < cap {
                    pending.push(byte);
                } else {
                    truncated = true;
                }
            }
        }
        if !pending.is_empty() {
            self.record_line(
                id,
                my_gen,
                label,
                &pending,
                truncated,
                detect_ready,
                rpc_capable,
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn record_line(
        &self,
        id: &str,
        my_gen: u64,
        stream: &'static str,
        raw: &[u8],
        truncated: bool,
        detect_ready: bool,
        rpc_capable: bool,
    ) {
        if rpc_capable
            && !truncated
            && let Some((req_id, reply)) = parse_rpc_response(raw)
        {
            if let Ok(mut guard) = self.slots.lock()
                && let Some(slot) = guard.get_mut(id)
                && slot.generation == my_gen
                && let Some(tx) = slot.pending_rpc.remove(&req_id)
            {
                let _ = tx.send(reply);
            }
            return;
        }
        let log_slice = if raw.len() > MAX_LINE_BYTES {
            &raw[..MAX_LINE_BYTES]
        } else {
            raw
        };
        let log_truncated = truncated || raw.len() > MAX_LINE_BYTES;
        let text = sanitize_line(log_slice);
        let ready = detect_ready && !log_truncated && is_ready_signal(&text);
        if let Ok(mut guard) = self.slots.lock()
            && let Some(slot) = guard.get_mut(id)
        {
            slot.logs.push(stream, text, log_truncated);
            if ready && slot.generation == my_gen && slot.state == ProcessState::Starting {
                slot.ready_signaled = true;
                if slot.rpc_kind != Some(RpcKind::Workspace) {
                    slot.state = ProcessState::Running;
                    slot.restart_attempt = 0;
                }
            }
        }
    }

    fn mark_error(&self, id: &str, code: &str) {
        if let Ok(mut guard) = self.slots.lock() {
            let slot = guard.entry(id.to_string()).or_default();
            slot.state = ProcessState::Error;
            slot.pid = None;
            slot.last_error = Some(code.to_string());
        }
    }

    fn mark_failed(&self, id: &str, message: String, attempt: u32) {
        if let Ok(mut guard) = self.slots.lock() {
            let slot = guard.entry(id.to_string()).or_default();
            slot.state = ProcessState::Failed;
            slot.pid = None;
            slot.restart_attempt = attempt;
            slot.last_error = Some(message);
            slot.stopped_at = Some(now_rfc3339());
            slot.exited.cancel();
        }
    }

    fn mark_failed_for_gen(&self, id: &str, my_gen: u64, message: String, attempt: u32) {
        if let Ok(mut guard) = self.slots.lock()
            && let Some(slot) = guard.get_mut(id)
            && slot.generation == my_gen
        {
            slot.state = ProcessState::Failed;
            slot.pid = None;
            slot.restart_attempt = attempt;
            slot.last_error = Some(message);
            slot.stopped_at = Some(now_rfc3339());
            slot.exited.cancel();
        }
    }

    fn op_lock(&self, id: &str) -> Arc<AsyncMutex<()>> {
        match self.op_locks.lock() {
            Ok(mut guard) => guard
                .entry(id.to_string())
                .or_insert_with(|| Arc::new(AsyncMutex::new(())))
                .clone(),
            Err(_) => Arc::new(AsyncMutex::new(())),
        }
    }

    async fn read_launch_spec(&self, id: &str) -> Result<Option<LaunchSpec>, RpcError> {
        let reg = Arc::clone(&self.registry);
        let key = id.to_string();
        tokio::task::spawn_blocking(move || reg.launch_spec(&key))
            .await
            .map_err(|_| storage_error("plugin_registry_task_failed"))?
    }

    async fn read_plugin_view(
        &self,
        id: &str,
        snapshot: RuntimeSnapshot,
    ) -> Result<Value, RpcError> {
        let reg = Arc::clone(&self.registry);
        let key = id.to_string();
        tokio::task::spawn_blocking(move || reg.plugin_view(&key, &snapshot))
            .await
            .map_err(|_| storage_error("plugin_registry_task_failed"))??
            .ok_or_else(|| not_found_error(id))
    }
}

/// True when `command` is an absolute, rooted, or drive-prefixed path that must
/// be passed to the OS unchanged rather than resolved against a directory.
fn plugin_command_is_explicit_path(command: &str) -> bool {
    let path = Path::new(command);
    path.is_absolute()
        || path.has_root()
        || matches!(
            path.components().next(),
            Some(std::path::Component::Prefix(_))
        )
}

/// True when `command` contains a path separator but is not absolute, rooted,
/// or drive-prefixed. On Windows `CreateProcessW` resolves relative executable
/// paths against the caller's current directory rather than the plugin
/// `source_dir`, so these commands must be anchored to the plugin directory
/// before spawning.
pub(crate) fn plugin_command_is_relative_path(command: &str) -> bool {
    (command.contains('/') || command.contains('\\')) && !plugin_command_is_explicit_path(command)
}

pub(crate) fn resolve_plugin_program(source_dir: &Path, command: &str) -> std::path::PathBuf {
    #[cfg(windows)]
    let with_exe = |base: &Path, name: &str| -> Option<std::path::PathBuf> {
        let exact = base.join(name);
        if exact.is_file() {
            return Some(exact);
        }
        if Path::new(name).extension().is_none() {
            let exe = base.join(format!("{name}.exe"));
            if exe.is_file() {
                return Some(exe);
            }
        }
        None
    };
    #[cfg(not(windows))]
    let with_exe = |base: &Path, name: &str| -> Option<std::path::PathBuf> {
        let exact = base.join(name);
        exact.is_file().then_some(exact)
    };

    if plugin_command_is_relative_path(command) {
        if let Some(found) = with_exe(source_dir, command) {
            return found;
        }
        return source_dir.join(command);
    }
    if !plugin_command_is_explicit_path(command)
        && !command.contains('/')
        && !command.contains('\\')
    {
        if let Some(local_candidate) = with_exe(source_dir, command) {
            return local_candidate;
        }
        if let Ok(exe) = std::env::current_exe()
            && let Some(parent) = exe.parent()
        {
            if let Some(sibling) = with_exe(parent, command) {
                return sibling;
            }
            // Integration/unit test binaries under target/<profile>/deps or build/...
            // sit one or more levels beneath the built workspace binary directory.
            for ancestor in parent.ancestors().skip(1).take(4) {
                if let Some(candidate) = with_exe(ancestor, command) {
                    return candidate;
                }
            }
        }
        #[cfg(windows)]
        if command == "python3"
            && let Some(found) = crate::tools::discovery::discover_candidates(
                std::env::var_os("PATH").as_deref(),
                &["python3"],
                true,
            )
            .into_iter()
            .next()
        {
            return found.program;
        }
    }
    std::path::PathBuf::from(command)
}

fn parse_rpc_response(raw: &[u8]) -> Option<(u64, Result<Value, RpcError>)> {
    let text = std::str::from_utf8(raw).ok()?.trim();
    if !text.starts_with('{') {
        return None;
    }
    let val: Value = serde_json::from_str(text).ok()?;
    let obj = val.as_object()?;
    if obj.get("jsonrpc").and_then(Value::as_str) != Some("2.0") || obj.contains_key("method") {
        return None;
    }
    let req_id = obj.get("id").and_then(Value::as_u64)?;
    if let Some(error) = obj.get("error") {
        let rpc_err = serde_json::from_value::<RpcError>(error.clone())
            .unwrap_or_else(|_| RpcError::new(-32603, "malformed plugin RPC error"));
        return Some((req_id, Err(rpc_err)));
    }
    if let Some(result) = obj.get("result") {
        return Some((req_id, Ok(result.clone())));
    }
    None
}

fn sanitize_line(raw: &[u8]) -> String {
    String::from_utf8_lossy(raw)
        .chars()
        .map(|ch| {
            if ch.is_control() && ch != '\t' {
                ' '
            } else {
                ch
            }
        })
        .collect()
}

fn is_ready_signal(line: &str) -> bool {
    let trimmed = line.trim();
    if !trimmed.starts_with('{') {
        return false;
    }
    let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
        return false;
    };
    val.get("type").and_then(Value::as_str) == Some("plugin.ready")
        || (val.get("jsonrpc").and_then(Value::as_str) == Some("2.0")
            && val.get("method").and_then(Value::as_str) == Some("plugin.ready"))
}

fn extract_target_id(method: &str, result: &Value) -> Option<String> {
    match method {
        "plugin.uninstall" => result
            .get("removed_id")
            .and_then(Value::as_str)
            .map(str::to_string),
        "plugin.config.set" => result.get("id").and_then(Value::as_str).map(str::to_string),
        _ => result
            .get("plugin")
            .and_then(|p| p.get("id"))
            .and_then(Value::as_str)
            .map(str::to_string),
    }
}

fn now_rfc3339() -> String {
    Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

fn parse_params<T: for<'de> Deserialize<'de>>(params: Value) -> Result<T, RpcError> {
    if !params.is_object() {
        return Err(RpcError::invalid_params("params must be an object"));
    }
    serde_json::from_value(params).map_err(|err| RpcError::invalid_params(err.to_string()))
}

fn not_found_error(id: &str) -> RpcError {
    RpcError::new(wire::CONFLICT, format!("plugin '{id}' is not installed"))
        .with_data(json!({"code": "plugin_not_found", "id": id}))
}

fn ingress_host_error(id: &str) -> RpcError {
    RpcError::new(
        wire::CONFLICT,
        format!("built-in plugin '{id}' is managed by the ingress host; use plugin.restart"),
    )
    .with_data(json!({"code": "plugin_managed_by_ingress_host", "id": id}))
}

fn storage_error(code: &'static str) -> RpcError {
    RpcError::new(wire::STORAGE_ERROR, "plugin supervisor error").with_data(json!({"code": code}))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct IdParams {
    id: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReloadParams {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    force: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LogsParams {
    id: String,
    #[serde(default)]
    tail: Option<usize>,
}

async fn read_capped<R: AsyncRead + Unpin>(
    mut reader: R,
    cap: usize,
) -> std::io::Result<(Vec<u8>, bool)> {
    let mut out = Vec::new();
    let mut buf = [0u8; 4096];
    let mut truncated = false;
    loop {
        let n = reader.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        let remaining = cap.saturating_sub(out.len());
        if remaining > 0 {
            let take = remaining.min(n);
            out.extend_from_slice(&buf[..take]);
        }
        if n > remaining {
            truncated = true;
            break;
        }
    }
    Ok((out, truncated))
}

#[cfg_attr(not(unix), allow(unused_variables))]
async fn kill_tool_child(child: &mut tokio::process::Child, pid: Option<u32>) {
    #[cfg(unix)]
    if let Some(raw_pid) = pid
        && let Ok(pgid) = i32::try_from(raw_pid)
        && pgid > 1
    {
        let _ = nix::sys::signal::killpg(
            nix::unistd::Pid::from_raw(pgid),
            nix::sys::signal::Signal::SIGKILL,
        );
    }
    let _ = child.start_kill();
    let _ = timeout(KILL_REAP_TIMEOUT, child.wait()).await;
}

#[cfg(test)]
#[path = "../tests/unit/plugin_supervisor.rs"]
mod tests;

#[cfg(test)]
mod resolve_plugin_program_tests {
    use super::{plugin_command_is_relative_path, resolve_plugin_program};
    use std::fs;
    use std::path::Path;

    #[test]
    fn relative_commands_with_separators_anchor_to_plugin_source_dir() {
        let root = tempfile::tempdir().unwrap();
        let source_dir = root.path().join("plugin");
        fs::create_dir_all(&source_dir).unwrap();
        for command in ["./x", "../x", ".\\x", "..\\x", "bin\\x", "bin/x"] {
            let target = source_dir.join(command);
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(&target, b"fixture").unwrap();
            assert!(
                plugin_command_is_relative_path(command),
                "expected relative path classification for {command:?}"
            );
            let resolved = resolve_plugin_program(&source_dir, command);
            assert_eq!(
                resolved,
                source_dir.join(command),
                "command {command:?} must resolve beneath the plugin source directory"
            );
            assert!(resolved.is_file(), "fixture for {command:?} must exist");
        }
        let missing = resolve_plugin_program(&source_dir, "bin/missing");
        assert_eq!(missing, source_dir.join("bin/missing"));
        assert!(!missing.is_file());
    }

    #[test]
    fn absolute_and_rooted_commands_are_preserved() {
        assert!(!plugin_command_is_relative_path("/usr/bin/tool"));
        assert_eq!(
            resolve_plugin_program(Path::new("unused-source"), "/usr/bin/tool"),
            Path::new("/usr/bin/tool")
        );
        #[cfg(windows)]
        {
            for command in [
                "C:\\tools\\tool.exe",
                "C:/tools/tool.exe",
                "C:tool.exe",
                "\\rooted\\tool.exe",
                "\\\\server\\share\\tool.exe",
            ] {
                assert!(
                    !plugin_command_is_relative_path(command),
                    "expected non-relative classification for {command:?}"
                );
                assert_eq!(
                    resolve_plugin_program(Path::new("unused-source"), command),
                    Path::new(command)
                );
            }
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_relative_command_adds_exe_extension_in_source_dir() {
        let root = tempfile::tempdir().unwrap();
        let source_dir = root.path().join("plugin");
        fs::create_dir_all(source_dir.join("bin")).unwrap();
        fs::write(source_dir.join("bin").join("tool.exe"), b"fixture").unwrap();
        for command in ["bin\\tool", "bin/tool", ".\\bin\\tool"] {
            assert_eq!(
                resolve_plugin_program(&source_dir, command),
                source_dir.join(format!("{command}.exe"))
            );
        }
    }
}
