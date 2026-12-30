//! Minimal MCP client manager: lifecycle, tool discovery cache, and RPC views.
pub mod settings;
pub mod transport;

pub use settings::{
    DEFAULT_MCP_TIMEOUT_MS, MAX_MCP_SERVERS, MAX_MCP_TIMEOUT_MS, MIN_MCP_TIMEOUT_MS,
    McpServerConfig, McpServerSaveInput, McpSettings, McpSettingsSource, McpSettingsStore,
    McpTransportKind, validate_server_id,
};
pub use transport::{
    MAX_MCP_TOOL_OUTPUT_BYTES, McpCallImage, McpCallResult, McpClient, McpInitializeInfo,
    McpToolInfo, McpTransportError,
};

use crate::wire::RpcError;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};
use tokio_util::sync::CancellationToken;

pub const MCP_CAPABILITIES: &[&str] = &[
    "mcp.settings.get",
    "mcp.settings.save",
    "mcp.settings.reset",
    "mcp.server.refresh",
];

pub const WORKBENCH_MCP_CAPABILITIES: &[&str] = &[
    "workbench.mcp.settings.get",
    "workbench.mcp.settings.save",
    "workbench.mcp.settings.reset",
    "workbench.mcp.server.refresh",
];

const MAX_WIRE_TOOL_NAME_LEN: usize = 64;

#[derive(Clone, Debug)]
pub struct McpExposedTool {
    pub server_id: String,
    pub tool_name: String,
    pub wire_name: String,
    pub description: String,
    pub input_schema: Value,
    pub read_only: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum McpServerStatus {
    Disabled,
    Disconnected,
    Connecting,
    Ready,
    Error,
}

impl McpServerStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Disabled => "disabled",
            Self::Disconnected => "disconnected",
            Self::Connecting => "connecting",
            Self::Ready => "ready",
            Self::Error => "error",
        }
    }
}

struct ServerRuntime {
    status: McpServerStatus,
    last_error: Option<String>,
    protocol_version: Option<String>,
    server_name: Option<String>,
    server_version: Option<String>,
    tools: Vec<McpExposedTool>,
    client: Option<Arc<McpClient>>,
}

impl ServerRuntime {
    fn new(enabled: bool) -> Self {
        Self {
            status: if enabled {
                McpServerStatus::Disconnected
            } else {
                McpServerStatus::Disabled
            },
            last_error: None,
            protocol_version: None,
            server_name: None,
            server_version: None,
            tools: Vec::new(),
            client: None,
        }
    }
}

pub struct McpManager {
    pub(crate) network: crate::network::NetworkProxy,
    worker_started: std::sync::Once,
    settings: Mutex<McpSettingsStore>,
    write_lock: tokio::sync::Mutex<()>,
    runtime: tokio::sync::RwLock<HashMap<String, ServerRuntime>>,
    connect_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    connect_cancels: Mutex<HashMap<String, CancellationToken>>,
    tool_cache: RwLock<Vec<McpExposedTool>>,
    stop: CancellationToken,
}

impl McpManager {
    pub fn new(data_dir: PathBuf, base: McpSettings) -> Arc<Self> {
        Self::with_network(data_dir, base, Default::default())
    }

    pub(crate) fn with_network(
        data_dir: PathBuf,
        base: McpSettings,
        network: crate::network::NetworkProxy,
    ) -> Arc<Self> {
        let store = McpSettingsStore::load(data_dir, base);
        let mut initial = HashMap::new();
        for (id, cfg) in &store.effective().servers {
            initial.insert(id.clone(), ServerRuntime::new(cfg.enabled));
        }
        Arc::new(Self {
            network,
            worker_started: std::sync::Once::new(),
            settings: Mutex::new(store),
            write_lock: tokio::sync::Mutex::new(()),
            runtime: tokio::sync::RwLock::new(initial),
            connect_locks: Mutex::new(HashMap::new()),
            connect_cancels: Mutex::new(HashMap::new()),
            tool_cache: RwLock::new(Vec::new()),
            stop: CancellationToken::new(),
        })
    }

    fn cancel_in_flight_connect(&self, server_id: &str) {
        if let Ok(mut map) = self.connect_cancels.lock()
            && let Some(tok) = map.remove(server_id)
        {
            tok.cancel();
        }
    }

    fn begin_connect_token(&self, server_id: &str) -> CancellationToken {
        let token = self.stop.child_token();
        if let Ok(mut map) = self.connect_cancels.lock()
            && let Some(prev) = map.insert(server_id.to_owned(), token.clone())
        {
            prev.cancel();
        }
        token
    }

    pub(crate) fn start_worker_connections(self: &Arc<Self>) {
        self.worker_started
            .call_once(|| self.spawn_connect_all_enabled());
    }

    pub fn spawn_connect_all_enabled(self: &Arc<Self>) {
        let ids: Vec<String> = self
            .settings
            .lock()
            .ok()
            .map(|store| {
                store
                    .effective()
                    .servers
                    .iter()
                    .filter(|(_, cfg)| cfg.enabled)
                    .map(|(id, _)| id.clone())
                    .collect()
            })
            .unwrap_or_default();
        for id in ids {
            let mgr = Arc::clone(self);
            tokio::spawn(async move {
                let _ = mgr.reconnect_saved(&id).await;
            });
        }
    }

    pub fn enabled_tools(&self) -> Vec<McpExposedTool> {
        self.tool_cache
            .read()
            .map(|guard| guard.clone())
            .unwrap_or_default()
    }

    pub fn find_tool(&self, wire_name: &str) -> Option<McpExposedTool> {
        self.tool_cache
            .read()
            .ok()
            .and_then(|guard| guard.iter().find(|t| t.wire_name == wire_name).cloned())
    }

    pub async fn settings_get(&self) -> Value {
        let (source, revision, warning, servers_cfg) = {
            let store = match self.settings.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            (
                store.source().as_str(),
                store.revision(),
                store.warning().map(str::to_owned),
                store.effective().servers.clone(),
            )
        };
        let rt = self.runtime.read().await;
        let servers: Vec<Value> = servers_cfg
            .iter()
            .map(|(id, cfg)| render_server_entry(id, cfg, rt.get(id)))
            .collect();
        json!({
            "source": source,
            "revision": revision,
            "warning": warning,
            "servers": servers,
            "limits": {
                "max_servers": MAX_MCP_SERVERS,
                "max_display_name_chars": settings::MAX_DISPLAY_NAME_CHARS,
                "default_timeout_ms": DEFAULT_MCP_TIMEOUT_MS,
                "min_timeout_ms": MIN_MCP_TIMEOUT_MS,
                "max_timeout_ms": MAX_MCP_TIMEOUT_MS,
            }
        })
    }

    pub async fn settings_save(
        self: &Arc<Self>,
        expected_revision: u64,
        inputs: Vec<McpServerSaveInput>,
    ) -> Result<Value, RpcError> {
        let _write_guard = self.write_lock.lock().await;
        let force_reconnect: HashSet<String> = inputs
            .iter()
            .filter(|item| {
                item.bearer_token
                    .as_deref()
                    .is_some_and(|s| !s.trim().is_empty())
                    || item.clear_bearer_token.unwrap_or(false)
            })
            .map(|item| item.id.trim().to_owned())
            .collect();
        let (prev_servers, next_servers) = {
            let mut store = self
                .settings
                .lock()
                .map_err(|_| RpcError::new(-32000, "mcp settings lock poisoned"))?;
            let prev = store.effective().servers.clone();
            store.save(expected_revision, inputs)?;
            (prev, store.effective().servers.clone())
        };
        self.reconcile_servers(&prev_servers, &next_servers, &force_reconnect)
            .await;
        Ok(self.settings_get().await)
    }

    pub async fn settings_reset(
        self: &Arc<Self>,
        expected_revision: u64,
    ) -> Result<Value, RpcError> {
        let _write_guard = self.write_lock.lock().await;
        let (prev_servers, next_servers) = {
            let mut store = self
                .settings
                .lock()
                .map_err(|_| RpcError::new(-32000, "mcp settings lock poisoned"))?;
            let prev = store.effective().servers.clone();
            store.reset(expected_revision)?;
            (prev, store.effective().servers.clone())
        };
        let empty = HashSet::new();
        self.reconcile_servers(&prev_servers, &next_servers, &empty)
            .await;
        Ok(self.settings_get().await)
    }

    pub async fn reload_from_disk(
        self: &Arc<Self>,
        refresh_server_id: Option<&str>,
    ) -> Result<(), RpcError> {
        let _write_guard = self.write_lock.lock().await;
        let (prev_servers, next_servers) = {
            let mut store = self
                .settings
                .lock()
                .map_err(|_| RpcError::new(-32000, "mcp settings lock poisoned"))?;
            let prev = store.effective().servers.clone();
            store.reload_from_disk();
            (prev, store.effective().servers.clone())
        };
        let mut force_reconnect: HashSet<String> = {
            let rt = self.runtime.read().await;
            next_servers
                .iter()
                .filter(|(id, cfg)| {
                    cfg.enabled
                        && rt.get(*id).is_none_or(|s| {
                            matches!(
                                s.status,
                                McpServerStatus::Disconnected | McpServerStatus::Error
                            )
                        })
                })
                .map(|(id, _)| id.clone())
                .collect()
        };
        if let Some(id) = refresh_server_id.map(str::trim).filter(|s| !s.is_empty())
            && next_servers.get(id).is_some_and(|cfg| cfg.enabled)
        {
            force_reconnect.insert(id.to_owned());
        }
        self.reconcile_servers(&prev_servers, &next_servers, &force_reconnect)
            .await;
        Ok(())
    }

    /// Reconnect and refresh tools for a saved server (`server_id`), OR probe an
    /// unsaved draft server (`draft`) without persisting it.
    pub async fn refresh_or_probe(
        self: &Arc<Self>,
        server_id: Option<&str>,
        draft: Option<McpServerSaveInput>,
    ) -> Result<Value, RpcError> {
        if let Some(input) = draft {
            let (id, cfg, inline_secret) = {
                let store = self
                    .settings
                    .lock()
                    .map_err(|_| RpcError::new(-32000, "mcp settings lock poisoned"))?;
                store.build_draft_config(&input)?
            };
            let cancel = self.stop.child_token();
            return match McpClient::connect_via(&cfg, inline_secret, cancel, &self.network).await {
                Ok((client, init, raw_tools)) => {
                    client.close().await;
                    let tools = build_exposed_tools(&id, raw_tools);
                    Ok(json!({
                        "ok": true,
                        "id": id,
                        "status": McpServerStatus::Ready.as_str(),
                        "protocol_version": init.protocol_version,
                        "server_name": init.server_name,
                        "server_version": init.server_version,
                        "tool_count": tools.len(),
                        "tools": tools.iter().map(render_tool_summary).collect::<Vec<_>>(),
                    }))
                }
                Err(err) => Ok(json!({
                    "ok": false,
                    "id": id,
                    "status": McpServerStatus::Error.as_str(),
                    "last_error": err.to_string(),
                    "tool_count": 0,
                    "tools": [],
                })),
            };
        }

        let id = server_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| RpcError::invalid_params("server_id or draft is required"))?;
        let cfg = {
            let store = self
                .settings
                .lock()
                .map_err(|_| RpcError::new(-32000, "mcp settings lock poisoned"))?;
            store
                .effective()
                .servers
                .get(id)
                .cloned()
                .ok_or_else(|| RpcError::new(-32004, format!("mcp server '{id}' not found")))?
        };
        if !cfg.enabled {
            self.disconnect_server(id, McpServerStatus::Disabled, None)
                .await;
        } else {
            self.cancel_in_flight_connect(id);
            let _ = self.reconnect_saved(id).await;
        }
        let rt = self.runtime.read().await;
        let entry = render_server_entry(id, &cfg, rt.get(id));
        Ok(json!({
            "ok": rt.get(id).is_some_and(|s| s.status == McpServerStatus::Ready),
            "server": entry,
        }))
    }

    pub async fn call_tool(
        self: &Arc<Self>,
        wire_name: &str,
        arguments: Value,
        cancel: CancellationToken,
    ) -> Result<McpCallResult, McpTransportError> {
        let meta = self
            .find_tool(wire_name)
            .ok_or_else(|| McpTransportError::Closed(format!("tool '{wire_name}' unavailable")))?;
        let client = self.get_or_connect_client(&meta.server_id).await?;
        let res = client.call_tool(&meta.tool_name, arguments, cancel).await;
        if let Err(McpTransportError::Closed(ref msg)) = res {
            self.disconnect_if_same_client(
                &meta.server_id,
                &client,
                McpServerStatus::Error,
                Some(msg.clone()),
            )
            .await;
        }
        res
    }

    pub async fn shutdown(&self) {
        self.stop.cancel();
        let clients: Vec<Arc<McpClient>> = {
            let mut rt = self.runtime.write().await;
            rt.values_mut()
                .filter_map(|state| {
                    state.status = McpServerStatus::Disconnected;
                    state.tools.clear();
                    state.client.take()
                })
                .collect()
        };
        self.rebuild_tool_cache().await;
        futures_util::future::join_all(clients.into_iter().map(|c| async move { c.close().await }))
            .await;
    }

    async fn get_or_connect_client(
        self: &Arc<Self>,
        server_id: &str,
    ) -> Result<Arc<McpClient>, McpTransportError> {
        if let Some(client) = self
            .runtime
            .read()
            .await
            .get(server_id)
            .and_then(|s| s.client.clone())
        {
            return Ok(client);
        }
        self.reconnect_saved_inner(server_id, true).await?;
        self.runtime
            .read()
            .await
            .get(server_id)
            .and_then(|s| s.client.clone())
            .ok_or_else(|| McpTransportError::Closed(format!("mcp server '{server_id}' not ready")))
    }

    async fn reconcile_servers(
        self: &Arc<Self>,
        prev: &BTreeMap<String, McpServerConfig>,
        next: &BTreeMap<String, McpServerConfig>,
        force_reconnect: &HashSet<String>,
    ) {
        // Disconnect removed or disabled or changed servers.
        let mut to_close: Vec<Arc<McpClient>> = Vec::new();
        let mut to_cancel: Vec<String> = Vec::new();
        let mut removed_ids: Vec<String> = Vec::new();
        let mut to_connect = Vec::new();
        {
            let mut rt = self.runtime.write().await;
            rt.retain(|id, state| {
                if !next.contains_key(id) {
                    to_cancel.push(id.clone());
                    removed_ids.push(id.clone());
                    if let Some(c) = state.client.take() {
                        to_close.push(c);
                    }
                    return false;
                }
                true
            });
            for (id, next_cfg) in next {
                let changed = force_reconnect.contains(id)
                    || prev
                        .get(id)
                        .is_none_or(|old| !old.same_connection(next_cfg));
                let state = rt
                    .entry(id.clone())
                    .or_insert_with(|| ServerRuntime::new(next_cfg.enabled));
                if !next_cfg.enabled {
                    to_cancel.push(id.clone());
                    if let Some(c) = state.client.take() {
                        to_close.push(c);
                    }
                    state.status = McpServerStatus::Disabled;
                    state.last_error = None;
                    state.tools.clear();
                } else if changed {
                    to_connect.push(id.clone());
                    to_cancel.push(id.clone());
                    if let Some(c) = state.client.take() {
                        to_close.push(c);
                    }
                    state.status = McpServerStatus::Disconnected;
                    state.last_error = None;
                    state.tools.clear();
                }
            }
        }
        for id in &to_cancel {
            self.cancel_in_flight_connect(id);
        }
        if !removed_ids.is_empty()
            && let Ok(mut locks) = self.connect_locks.lock()
        {
            for id in &removed_ids {
                locks.remove(id);
            }
        }
        futures_util::future::join_all(
            to_close
                .into_iter()
                .map(|client| async move { client.close().await }),
        )
        .await;
        self.rebuild_tool_cache().await;

        // Reconnect newly enabled or changed servers in background tasks, waiting briefly
        // so fast local/DevBox servers immediately return Ready + tools without blocking Save
        // on unreachable endpoints.
        if to_connect.is_empty() {
            return;
        }
        let handles: Vec<_> = to_connect
            .into_iter()
            .map(|id| {
                let mgr = Arc::clone(self);
                tokio::spawn(async move {
                    let _ = mgr.reconnect_saved(&id).await;
                })
            })
            .collect();
        let _ = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            futures_util::future::join_all(handles),
        )
        .await;
    }

    async fn reconnect_saved(self: &Arc<Self>, server_id: &str) -> Result<(), McpTransportError> {
        self.reconnect_saved_inner(server_id, false).await
    }

    fn is_connect_current(
        &self,
        server_id: &str,
        expected_cfg: &McpServerConfig,
        cancel: &CancellationToken,
    ) -> bool {
        !self.stop.is_cancelled()
            && !cancel.is_cancelled()
            && self
                .settings
                .lock()
                .ok()
                .and_then(|store| store.effective().servers.get(server_id).cloned())
                .is_some_and(|cur| cur.enabled && cur.same_connection(expected_cfg))
    }

    async fn reconnect_saved_inner(
        self: &Arc<Self>,
        server_id: &str,
        reuse_if_ready: bool,
    ) -> Result<(), McpTransportError> {
        let lock = self.server_connect_lock(server_id);
        let _guard = lock.lock().await;

        if self.stop.is_cancelled() {
            return Err(McpTransportError::Cancelled);
        }
        if reuse_if_ready
            && self
                .runtime
                .read()
                .await
                .get(server_id)
                .is_some_and(|s| s.client.is_some() && s.status == McpServerStatus::Ready)
        {
            return Ok(());
        }

        // Register per-server cancellation token BEFORE reading settings so any concurrent
        // reconcile_servers/disconnect_server immediately cancels this attempt.
        let cancel = self.begin_connect_token(server_id);

        let cfg = {
            let store = match self.settings.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            store.effective().servers.get(server_id).cloned()
        };
        let Some(cfg) = cfg else {
            return Err(McpTransportError::Closed(format!(
                "mcp server '{server_id}' removed"
            )));
        };
        if !cfg.enabled {
            self.disconnect_server(server_id, McpServerStatus::Disabled, None)
                .await;
            return Err(McpTransportError::Closed(format!(
                "mcp server '{server_id}' disabled"
            )));
        }

        let old_client = {
            let mut rt = self.runtime.write().await;
            if !self.is_connect_current(server_id, &cfg, &cancel) {
                return Err(McpTransportError::Cancelled);
            }
            let state = rt
                .entry(server_id.to_owned())
                .or_insert_with(|| ServerRuntime::new(true));
            state.status = McpServerStatus::Connecting;
            state.last_error = None;
            state.client.take()
        };
        if let Some(old) = old_client {
            old.close().await;
        }

        let connect_res = McpClient::connect_via(&cfg, None, cancel.clone(), &self.network).await;

        match connect_res {
            Ok((client, init, raw_tools)) => {
                let tools = build_exposed_tools(server_id, raw_tools);
                let stale_client = {
                    let mut rt = self.runtime.write().await;
                    if !self.is_connect_current(server_id, &cfg, &cancel) {
                        Some(client)
                    } else {
                        let state = rt
                            .entry(server_id.to_owned())
                            .or_insert_with(|| ServerRuntime::new(true));
                        state.status = McpServerStatus::Ready;
                        state.last_error = None;
                        state.protocol_version = Some(init.protocol_version);
                        state.server_name = init.server_name;
                        state.server_version = init.server_version;
                        state.tools = tools;
                        state.client = Some(Arc::new(client));
                        None
                    }
                };
                if let Some(stale) = stale_client {
                    stale.close().await;
                    return Err(McpTransportError::Cancelled);
                }
                self.rebuild_tool_cache().await;
                Ok(())
            }
            Err(err) => {
                let updated = {
                    let mut rt = self.runtime.write().await;
                    if !self.is_connect_current(server_id, &cfg, &cancel) {
                        false
                    } else {
                        let state = rt
                            .entry(server_id.to_owned())
                            .or_insert_with(|| ServerRuntime::new(true));
                        state.status = McpServerStatus::Error;
                        state.last_error = Some(err.to_string());
                        state.tools.clear();
                        state.client = None;
                        true
                    }
                };
                if !updated {
                    return Err(McpTransportError::Cancelled);
                }
                self.rebuild_tool_cache().await;
                Err(err)
            }
        }
    }

    async fn disconnect_server(
        &self,
        server_id: &str,
        status: McpServerStatus,
        last_error: Option<String>,
    ) {
        self.cancel_in_flight_connect(server_id);
        let old = {
            let mut rt = self.runtime.write().await;
            if let Some(state) = rt.get_mut(server_id) {
                state.status = status;
                state.last_error = last_error;
                state.tools.clear();
                state.client.take()
            } else {
                None
            }
        };
        if let Some(client) = old {
            client.close().await;
        }
        self.rebuild_tool_cache().await;
    }

    async fn disconnect_if_same_client(
        &self,
        server_id: &str,
        expected: &Arc<McpClient>,
        status: McpServerStatus,
        last_error: Option<String>,
    ) {
        let old = {
            let mut rt = self.runtime.write().await;
            match rt.get_mut(server_id) {
                Some(state)
                    if state
                        .client
                        .as_ref()
                        .is_some_and(|cur| Arc::ptr_eq(cur, expected)) =>
                {
                    state.status = status;
                    state.last_error = last_error;
                    state.tools.clear();
                    state.client.take()
                }
                _ => None,
            }
        };
        if let Some(client) = old {
            client.close().await;
            self.rebuild_tool_cache().await;
        }
    }

    async fn rebuild_tool_cache(&self) {
        let rt = self.runtime.read().await;
        let mut all: Vec<McpExposedTool> = Vec::new();
        let mut ids: Vec<&String> = rt.keys().collect();
        ids.sort();
        for id in ids {
            if let Some(state) = rt.get(id)
                && state.status == McpServerStatus::Ready
            {
                all.extend(state.tools.iter().cloned());
            }
        }
        if let Ok(mut cache) = self.tool_cache.write() {
            *cache = all;
        }
    }

    fn server_connect_lock(&self, server_id: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut map = match self.connect_locks.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        Arc::clone(
            map.entry(server_id.to_owned())
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))),
        )
    }
}

pub fn make_wire_tool_name(server_id: &str, tool_name: &str) -> String {
    let prefix = format!("mcp__{server_id}__");
    let sanitized: String = tool_name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let candidate = if sanitized.is_empty() {
        format!("{prefix}tool")
    } else {
        format!("{prefix}{sanitized}")
    };
    if candidate.len() <= MAX_WIRE_TOOL_NAME_LEN && sanitized == tool_name {
        return candidate;
    }
    let digest = Sha256::digest(tool_name.as_bytes());
    let hash = format!(
        "{:02x}{:02x}{:02x}{:02x}",
        digest[0], digest[1], digest[2], digest[3]
    );
    let suffix = format!("_{hash}");
    let avail = MAX_WIRE_TOOL_NAME_LEN.saturating_sub(prefix.len() + suffix.len());
    let clipped: String = sanitized.chars().take(avail).collect();
    format!("{prefix}{clipped}{suffix}")
}

fn build_exposed_tools(server_id: &str, raw_tools: Vec<McpToolInfo>) -> Vec<McpExposedTool> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::with_capacity(raw_tools.len());
    for tool in raw_tools {
        let mut wire_name = make_wire_tool_name(server_id, &tool.name);
        if !seen.insert(wire_name.clone()) {
            let digest = Sha256::digest(format!("{}:{}", tool.name, out.len()).as_bytes());
            let hash = format!(
                "{:02x}{:02x}{:02x}{:02x}",
                digest[0], digest[1], digest[2], digest[3]
            );
            let prefix = format!("mcp__{server_id}__");
            let avail = MAX_WIRE_TOOL_NAME_LEN.saturating_sub(prefix.len() + 9);
            let clipped: String = tool
                .name
                .chars()
                .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
                .take(avail)
                .collect();
            wire_name = format!("{prefix}{clipped}_{hash}");
            seen.insert(wire_name.clone());
        }
        out.push(McpExposedTool {
            server_id: server_id.to_owned(),
            tool_name: tool.name,
            wire_name,
            description: tool.description,
            input_schema: tool.input_schema,
            read_only: tool.read_only,
        });
    }
    out
}

fn render_tool_summary(tool: &McpExposedTool) -> Value {
    json!({
        "name": tool.tool_name,
        "wire_name": tool.wire_name,
        "description": tool.description,
        "read_only": tool.read_only,
    })
}

fn render_server_entry(id: &str, cfg: &McpServerConfig, rt: Option<&ServerRuntime>) -> Value {
    let mut obj = cfg.to_public_json(id);
    let status = rt.map_or_else(
        || {
            if cfg.enabled {
                McpServerStatus::Disconnected
            } else {
                McpServerStatus::Disabled
            }
        },
        |s| s.status,
    );
    if let Some(map) = obj.as_object_mut() {
        map.insert("status".into(), json!(status.as_str()));
        map.insert(
            "last_error".into(),
            json!(rt.and_then(|s| s.last_error.clone())),
        );
        map.insert(
            "protocol_version".into(),
            json!(rt.and_then(|s| s.protocol_version.clone())),
        );
        map.insert(
            "server_name".into(),
            json!(rt.and_then(|s| s.server_name.clone())),
        );
        map.insert(
            "server_version".into(),
            json!(rt.and_then(|s| s.server_version.clone())),
        );
        let tools: Vec<Value> = rt
            .map(|s| s.tools.iter().map(render_tool_summary).collect())
            .unwrap_or_default();
        map.insert("tool_count".into(), json!(tools.len()));
        map.insert("tools".into(), json!(tools));
    }
    obj
}
