#![forbid(unsafe_code)]
//! Preset SSH workspace backend plugin library (`pa-workspace-ssh`).

pub mod bootstrap;
pub mod known_hosts;
pub mod ssh_client;

use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use pa_plugin_protocol::{
    NOT_READY, RpcError, failure, success, validate_request,
    workspace::{
        ActiveRemoteSession, CapabilitiesResult, HandshakeParams, HandshakeResult,
        METHOD_CAPABILITIES, METHOD_FS_GLOB, METHOD_FS_INSTRUCTIONS, METHOD_FS_LIST,
        METHOD_FS_MKDIR, METHOD_FS_READ, METHOD_FS_READ_TEXT, METHOD_FS_REMOVE, METHOD_FS_RENAME,
        METHOD_FS_SEARCH, METHOD_FS_STAT, METHOD_FS_WRITE, METHOD_GIT_DIFF, METHOD_GIT_QUERY_DIFF,
        METHOD_GIT_REVIEW, METHOD_GIT_STATUS, METHOD_GIT_WRITE, METHOD_HANDSHAKE,
        METHOD_JOB_CANCEL, METHOD_JOB_READ, METHOD_JOB_START, METHOD_PROC_CANCEL, METHOD_PROC_EXEC,
        METHOD_PROC_PREPARE, METHOD_SHELL_CLOSE, METHOD_SHELL_INPUT, METHOD_SHELL_OPEN,
        METHOD_SHELL_OUTPUT, METHOD_SHELL_RESIZE, METHOD_SSH_BROWSE, METHOD_SSH_CLOSE,
        METHOD_SSH_INSTALL_HELPER, METHOD_SSH_OPEN, METHOD_SSH_PROBE, METHOD_SSH_STATUS,
        RemoteEffect, RemoteWorkspaceState, SshAuthRef, SshBrowseParams, SshCloseParams,
        SshCloseResult, SshInstallHelperParams, SshOpenParams, SshOpenResult, SshProbeParams,
        SshStatusParams, SshStatusResult, SshTarget, VALID_WORKSPACE_CAPABILITIES,
        WORKSPACE_PROTOCOL_MAJOR, WorkspaceCallEnvelope, protocol_version,
    },
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::Mutex as AsyncMutex;

use crate::{
    bootstrap::{BrowseExecError, OpenedHelperSession},
    known_hosts::KnownHostsStore,
    ssh_client::SshConnection,
};

pub const BACKEND_ID: &str = "ssh";
const HELPER_FS_TIMEOUT: Duration = Duration::from_secs(30);
const BROWSE_CONN_TTL: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct SessionKey {
    connection_id: String,
    remote_root: String,
}

fn normalize_root_key(root: &str) -> String {
    let trimmed = root.trim_end_matches('/');
    if trimmed.is_empty() {
        "/".to_string()
    } else {
        trimmed.to_string()
    }
}

struct CachedBrowseConn {
    fingerprint: [u8; 32],
    last_used: Instant,
    conn: SshConnection,
}

fn browse_target_fingerprint(target: &SshTarget, auth_secret: Option<&str>) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(target.host.to_ascii_lowercase().as_bytes());
    hasher.update([0]);
    hasher.update(target.port.to_le_bytes());
    hasher.update(target.username.as_bytes());
    hasher.update([0]);
    match &target.auth {
        SshAuthRef::KeyFile {
            path,
            passphrase_env,
        } => {
            hasher.update(b"key_file\0");
            hasher.update(path.as_bytes());
            hasher.update([0]);
            match passphrase_env {
                Some(env_name) => {
                    hasher.update([1]);
                    hasher.update(env_name.as_bytes());
                }
                None => hasher.update([0]),
            }
        }
        SshAuthRef::PasswordEnv { env } => {
            hasher.update(b"password_env\0");
            hasher.update(env.as_bytes());
        }
    }
    hasher.update([0]);
    match auth_secret {
        Some(secret) => {
            hasher.update([1]);
            hasher.update(secret.as_bytes());
        }
        None => hasher.update([0]),
    }
    hasher.finalize().into()
}

pub struct PluginRuntime {
    known_hosts: AsyncMutex<Option<Arc<KnownHostsStore>>>,
    sessions: AsyncMutex<HashMap<SessionKey, Arc<OpenedHelperSession>>>,
    browse_conn: AsyncMutex<Option<CachedBrowseConn>>,
    shutting_down: AtomicBool,
}

impl Default for PluginRuntime {
    fn default() -> Self {
        Self::new(None)
    }
}

impl PluginRuntime {
    pub fn new(data_dir: Option<PathBuf>) -> Self {
        let store = data_dir.map(|dir| Arc::new(KnownHostsStore::new(&dir)));
        Self {
            known_hosts: AsyncMutex::new(store),
            sessions: AsyncMutex::new(HashMap::new()),
            browse_conn: AsyncMutex::new(None),
            shutting_down: AtomicBool::new(false),
        }
    }

    async fn store(&self) -> Result<Arc<KnownHostsStore>, RpcError> {
        let mut guard = self.known_hosts.lock().await;
        if let Some(store) = guard.as_ref() {
            return Ok(Arc::clone(store));
        }
        let dir = std::env::var_os("PA_PLUGIN_DATA_DIR")
            .map(PathBuf::from)
            .ok_or_else(|| {
                RpcError::new(
                    NOT_READY,
                    "SSH plugin data_dir is not initialized (missing plugin.bootstrap)",
                )
            })?;
        let store = Arc::new(KnownHostsStore::new(&dir));
        *guard = Some(Arc::clone(&store));
        Ok(store)
    }

    pub async fn shutdown(&self) {
        self.shutting_down.store(true, Ordering::Release);
        let cached = self.browse_conn.lock().await.take();
        if let Some(cached) = cached {
            cached.conn.disconnect().await;
        }
        let drained: Vec<Arc<OpenedHelperSession>> = {
            let mut guard = self.sessions.lock().await;
            guard.drain().map(|(_, session)| session).collect()
        };
        for session in drained {
            session.channel.close().await;
        }
    }

    async fn store_browse_conn(&self, fingerprint: [u8; 32], conn: SshConnection) {
        if self.shutting_down.load(Ordering::Acquire) {
            conn.disconnect().await;
            return;
        }
        let displaced = {
            let mut guard = self.browse_conn.lock().await;
            if self.shutting_down.load(Ordering::Acquire) {
                Some(conn)
            } else {
                guard
                    .replace(CachedBrowseConn {
                        fingerprint,
                        last_used: Instant::now(),
                        conn,
                    })
                    .map(|old| old.conn)
            }
        };
        if let Some(old) = displaced {
            old.disconnect().await;
        }
    }

    async fn handle_browse(&self, params: SshBrowseParams) -> Result<Value, RpcError> {
        if self.shutting_down.load(Ordering::Acquire) {
            return Err(RpcError::new(NOT_READY, "SSH plugin is shutting down"));
        }
        let directory = bootstrap::validate_browse_params(&params)?.map(str::to_owned);
        let store = self.store().await?;
        let fingerprint = browse_target_fingerprint(&params.target, params.auth_secret.as_deref());
        let timeout = Duration::from_millis(
            params
                .target
                .timeout_ms
                .unwrap_or(15_000)
                .clamp(1_000, 120_000),
        );

        // Lock `browse_conn` only briefly to swap out a cached connection; never
        // hold the mutex across network connect/disconnect/exec I/O.
        let (reuse, stale) = {
            let mut guard = self.browse_conn.lock().await;
            match guard.take() {
                Some(entry)
                    if entry.fingerprint == fingerprint
                        && entry.last_used.elapsed() < BROWSE_CONN_TTL =>
                {
                    (Some(entry.conn), None)
                }
                Some(stale) => (None, Some(stale.conn)),
                None => (None, None),
            }
        };
        if let Some(stale) = stale {
            stale.disconnect().await;
        }

        if let Some(conn) = reuse {
            match bootstrap::browse_on_connection(&conn, directory.as_deref(), timeout).await {
                Ok(result) => {
                    self.store_browse_conn(fingerprint, conn).await;
                    return Ok(json!(result));
                }
                Err(BrowseExecError::Rpc(err)) if err.code == -32602 => {
                    self.store_browse_conn(fingerprint, conn).await;
                    return Err(err);
                }
                Err(BrowseExecError::Rpc(err)) => {
                    conn.disconnect().await;
                    return Err(err);
                }
                Err(BrowseExecError::Transport(_)) => {
                    conn.disconnect().await;
                }
            }
        }

        if self.shutting_down.load(Ordering::Acquire) {
            return Err(RpcError::new(NOT_READY, "SSH plugin is shutting down"));
        }

        let conn = SshConnection::connect(
            &params.target,
            store,
            params.trust_host_key_sha256,
            params.auth_secret.as_deref(),
        )
        .await
        .map_err(bootstrap::map_ssh_error_rpc)?;

        match bootstrap::browse_on_connection(&conn, directory.as_deref(), timeout).await {
            Ok(result) => {
                self.store_browse_conn(fingerprint, conn).await;
                Ok(json!(result))
            }
            Err(BrowseExecError::Rpc(err)) if err.code == -32602 => {
                self.store_browse_conn(fingerprint, conn).await;
                Err(err)
            }
            Err(BrowseExecError::Rpc(err)) => {
                conn.disconnect().await;
                Err(err)
            }
            Err(BrowseExecError::Transport(err)) => {
                conn.disconnect().await;
                Err(bootstrap::map_ssh_error_rpc(err))
            }
        }
    }

    pub async fn handle_frame(&self, line: &str) -> Option<Value> {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return None;
        }
        let value: Value = match serde_json::from_str(trimmed) {
            Ok(value) => value,
            Err(_) => {
                return Some(failure(
                    Value::Null,
                    RpcError::new(-32700, "invalid JSON frame"),
                ));
            }
        };

        // Private supervisor bootstrap envelope: capture data_dir without touching
        // SSH credentials or opening any network connections.
        if value.get("type").and_then(Value::as_str) == Some("plugin.bootstrap") {
            if let Some(dir) = value.get("data_dir").and_then(Value::as_str)
                && !dir.is_empty()
            {
                let mut guard = self.known_hosts.lock().await;
                *guard = Some(Arc::new(KnownHostsStore::new(&PathBuf::from(dir))));
            }
            let proto = protocol_version();
            return Some(json!({
                "type": "plugin.ready",
                "id": BACKEND_ID,
                "protocol": { "major": proto.major, "minor": proto.minor },
            }));
        }

        let id = value.get("id").cloned().unwrap_or(Value::Null);
        if let Err(err) = validate_request(&value) {
            return Some(failure(id, err));
        }
        value.get("id")?;

        let method = value
            .get("method")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let params = value.get("params").cloned().unwrap_or_else(|| json!({}));

        match self.dispatch(method, params).await {
            Ok(result) => Some(success(id, result)),
            Err(err) => Some(failure(id, err)),
        }
    }

    async fn dispatch(&self, method: &str, params: Value) -> Result<Value, RpcError> {
        match method {
            METHOD_HANDSHAKE => {
                let parsed: HandshakeParams = serde_json::from_value(params)
                    .map_err(|_| RpcError::invalid_params("invalid workspace.handshake params"))?;
                if parsed.protocol.major != WORKSPACE_PROTOCOL_MAJOR {
                    return Err(RpcError::new(
                        NOT_READY,
                        format!(
                            "unsupported workspace protocol major {}; expected {}",
                            parsed.protocol.major, WORKSPACE_PROTOCOL_MAJOR
                        ),
                    )
                    .with_data(json!({"code": "unsupported_workspace_protocol"})));
                }
                let result = HandshakeResult {
                    protocol: protocol_version(),
                    backend_id: BACKEND_ID.to_string(),
                    plugin_version: pa_plugin_protocol::APP_VERSION.to_string(),
                    capabilities: declared_capabilities(),
                };
                Ok(json!(result))
            }
            METHOD_CAPABILITIES => {
                let active_count = {
                    let mut guard = self.sessions.lock().await;
                    guard.retain(|_, s| !s.channel.is_dead());
                    guard.len()
                };
                let result = CapabilitiesResult {
                    backend_id: BACKEND_ID.to_string(),
                    capabilities: declared_capabilities(),
                    ready: true,
                    detail: Some(format!(
                        "ssh transport and helper bootstrap ready ({active_count} active session(s))"
                    )),
                };
                Ok(json!(result))
            }
            METHOD_SSH_PROBE => {
                let parsed: SshProbeParams = serde_json::from_value(params)
                    .map_err(|_| RpcError::invalid_params("invalid ssh.probe params"))?;
                let store = self.store().await?;
                let out = bootstrap::probe(parsed, store)
                    .await
                    .map_err(RpcError::invalid_params)?;
                Ok(json!(out))
            }
            METHOD_SSH_BROWSE => {
                let parsed: SshBrowseParams = serde_json::from_value(params)
                    .map_err(|_| RpcError::invalid_params("invalid ssh.browse params"))?;
                self.handle_browse(parsed).await
            }
            METHOD_SSH_INSTALL_HELPER => {
                let parsed: SshInstallHelperParams = serde_json::from_value(params)
                    .map_err(|_| RpcError::invalid_params("invalid ssh.install_helper params"))?;
                let store = self.store().await?;
                let out = bootstrap::install_helper(parsed, store).await?;
                Ok(json!(out))
            }
            METHOD_SSH_OPEN => {
                let parsed: SshOpenParams = serde_json::from_value(params)
                    .map_err(|_| RpcError::invalid_params("invalid ssh.open params"))?;
                let store = self.store().await?;
                let key = SessionKey {
                    connection_id: parsed.target.connection_id.clone(),
                    remote_root: normalize_root_key(&parsed.target.remote_root),
                };
                match bootstrap::open_helper_session(parsed, store)
                    .await
                    .map_err(RpcError::invalid_params)?
                {
                    Ok(opened) => {
                        let reply = SshOpenResult {
                            state: RemoteWorkspaceState::Ready,
                            connection_id: opened.connection_id.clone(),
                            canonical_root: Some(opened.handshake.canonical_root.clone()),
                            helper_version: Some(opened.handshake.helper_version.clone()),
                            os: Some(opened.handshake.os.clone()),
                            arch: Some(opened.handshake.arch.clone()),
                            bwrap_available: opened.handshake.bwrap_available,
                            capabilities: opened.handshake.capabilities.clone(),
                            host_key: None,
                            detail: (!opened.handshake.bwrap_available).then(|| {
                                match opened.bwrap_error.as_deref() {
                                    Some(err) if !err.is_empty() => format!(
                                        "remote bubblewrap (bwrap) unavailable ({err}); command execution disabled (file tools still work)"
                                    ),
                                    _ => "remote bubblewrap (bwrap) unavailable; command execution disabled (file tools still work)".to_string(),
                                }
                            }),
                        };
                        let previous = self.sessions.lock().await.insert(key, Arc::new(opened));
                        if let Some(old) = previous {
                            old.channel.close().await;
                        }
                        Ok(json!(reply))
                    }
                    Err(non_ready) => Ok(json!(non_ready)),
                }
            }
            METHOD_SSH_CLOSE => {
                let parsed: SshCloseParams = serde_json::from_value(params)
                    .map_err(|_| RpcError::invalid_params("invalid ssh.close params"))?;
                let removed: Vec<Arc<OpenedHelperSession>> = {
                    let mut guard = self.sessions.lock().await;
                    let keys: Vec<SessionKey> = guard
                        .keys()
                        .filter(|k| {
                            k.connection_id == parsed.connection_id
                                && parsed
                                    .remote_root
                                    .as_deref()
                                    .is_none_or(|root| k.remote_root == normalize_root_key(root))
                        })
                        .cloned()
                        .collect();
                    keys.into_iter().filter_map(|k| guard.remove(&k)).collect()
                };
                let closed = removed.len();
                for session in removed {
                    session.channel.close().await;
                }
                Ok(json!(SshCloseResult { closed }))
            }
            METHOD_SSH_STATUS => {
                let parsed: SshStatusParams = serde_json::from_value(params)
                    .map_err(|_| RpcError::invalid_params("invalid ssh.status params"))?;
                let mut guard = self.sessions.lock().await;
                guard.retain(|_, s| !s.channel.is_dead());
                let mut sessions = Vec::new();
                for session in guard.values() {
                    if parsed
                        .connection_id
                        .as_deref()
                        .is_some_and(|cid| cid != session.connection_id)
                    {
                        continue;
                    }
                    sessions.push(ActiveRemoteSession {
                        connection_id: session.connection_id.clone(),
                        remote_root: session.remote_root.clone(),
                        canonical_root: session.handshake.canonical_root.clone(),
                        state: RemoteWorkspaceState::Ready,
                        helper_version: session.handshake.helper_version.clone(),
                        os: session.handshake.os.clone(),
                        arch: session.handshake.arch.clone(),
                        bwrap_available: session.handshake.bwrap_available,
                        capabilities: session.handshake.capabilities.clone(),
                    });
                }
                Ok(json!(SshStatusResult { sessions }))
            }
            pa_plugin_protocol::workspace::METHOD_SSH_BROWSER_BRIDGE => {
                self.forward_helper_rpc(method, params, HELPER_FS_TIMEOUT, false)
                    .await
            }
            METHOD_FS_LIST
            | METHOD_FS_STAT
            | METHOD_FS_READ
            | METHOD_FS_READ_TEXT
            | METHOD_FS_INSTRUCTIONS
            | METHOD_FS_GLOB
            | METHOD_FS_SEARCH
            | METHOD_GIT_STATUS
            | METHOD_GIT_DIFF
            | METHOD_GIT_QUERY_DIFF
            | METHOD_GIT_REVIEW => {
                self.forward_helper_rpc(method, params, HELPER_FS_TIMEOUT, false)
                    .await
            }
            METHOD_FS_WRITE | METHOD_FS_MKDIR | METHOD_FS_REMOVE | METHOD_FS_RENAME
            | METHOD_GIT_WRITE => {
                self.forward_helper_rpc(method, params, HELPER_FS_TIMEOUT, true)
                    .await
            }
            METHOD_PROC_EXEC => {
                let rpc_timeout = proc_exec_rpc_timeout(&params);
                self.forward_helper_rpc(method, params, rpc_timeout, true)
                    .await
            }
            METHOD_PROC_PREPARE | METHOD_PROC_CANCEL | METHOD_JOB_READ => {
                self.forward_helper_rpc(method, params, HELPER_FS_TIMEOUT, false)
                    .await
            }
            METHOD_JOB_START | METHOD_JOB_CANCEL => {
                self.forward_helper_rpc(method, params, HELPER_FS_TIMEOUT, true)
                    .await
            }
            METHOD_SHELL_OPEN | METHOD_SHELL_INPUT => {
                self.forward_helper_rpc(method, params, HELPER_FS_TIMEOUT, true)
                    .await
            }
            METHOD_SHELL_OUTPUT | METHOD_SHELL_RESIZE | METHOD_SHELL_CLOSE => {
                self.forward_helper_rpc(method, params, HELPER_FS_TIMEOUT, false)
                    .await
            }
            _ => Err(RpcError::new(-32601, format!("method not found: {method}"))),
        }
    }

    async fn forward_helper_rpc(
        &self,
        method: &str,
        raw_params: Value,
        rpc_timeout: Duration,
        mutating: bool,
    ) -> Result<Value, RpcError> {
        let env: WorkspaceCallEnvelope<Value> =
            serde_json::from_value(raw_params).map_err(|_| {
                RpcError::invalid_params(format!("invalid {method} workspace envelope"))
            })?;
        let key = SessionKey {
            connection_id: env.connection_id.clone(),
            remote_root: normalize_root_key(&env.remote_root),
        };
        let session = {
            let mut guard = self.sessions.lock().await;
            match guard.get(&key) {
                Some(s) if !s.channel.is_dead() => Arc::clone(s),
                Some(_) => {
                    guard.remove(&key);
                    return Err(RpcError::new(
                        NOT_READY,
                        format!("remote session '{}' is disconnected", env.connection_id),
                    )
                    .with_data(json!({
                        "code": "remote_disconnected",
                        "state": RemoteWorkspaceState::Disconnected,
                        "effect": RemoteEffect::None,
                        "method": method,
                    })));
                }
                None => {
                    return Err(RpcError::new(
                        NOT_READY,
                        format!("remote session '{}' is not open", env.connection_id),
                    )
                    .with_data(json!({
                        "code": "remote_session_not_open",
                        "state": RemoteWorkspaceState::Disconnected,
                        "effect": RemoteEffect::None,
                        "method": method,
                    })));
                }
            }
        };

        if method == pa_plugin_protocol::workspace::METHOD_SSH_BROWSER_BRIDGE {
            return session
                .channel
                .browser_bridge()
                .await
                .map(|route| json!(route));
        }
        match session.channel.call(method, env.params, rpc_timeout).await {
            Ok(result) => Ok(result),
            Err(err) => {
                if session.channel.is_dead() {
                    let mut guard = self.sessions.lock().await;
                    if guard
                        .get(&key)
                        .is_some_and(|cur| Arc::ptr_eq(cur, &session))
                    {
                        guard.remove(&key);
                    }
                    drop(guard);
                    // Never auto-retry: interrupted mutations must surface effect="unknown".
                    if mutating {
                        return Err(RpcError::new(
                            NOT_READY,
                            format!(
                                "remote connection interrupted during '{method}'; remote state is unknown"
                            ),
                        )
                        .with_data(json!({
                            "code": "remote_effect_unknown",
                            "state": RemoteWorkspaceState::Disconnected,
                            "effect": RemoteEffect::Unknown,
                            "method": method,
                        })));
                    }
                    return Err(RpcError::new(
                        NOT_READY,
                        format!(
                            "remote connection interrupted during '{method}': {}",
                            err.message
                        ),
                    )
                    .with_data(json!({
                        "code": "remote_disconnected",
                        "state": RemoteWorkspaceState::Disconnected,
                        "effect": RemoteEffect::None,
                        "method": method,
                    })));
                }
                Err(err)
            }
        }
    }
}

fn proc_exec_rpc_timeout(raw_params: &Value) -> Duration {
    let requested_ms = raw_params
        .get("params")
        .and_then(|p| p.get("timeout_ms"))
        .and_then(Value::as_u64)
        .unwrap_or(30_000)
        .clamp(100, 300_000);
    // Give the remote helper a 10s grace window beyond command timeout_ms so
    // bwrap timeout returns cleanly instead of triggering a transport timeout.
    Duration::from_millis(requested_ms.saturating_add(10_000))
}

fn declared_capabilities() -> Vec<String> {
    VALID_WORKSPACE_CAPABILITIES
        .iter()
        .map(|cap| (*cap).to_string())
        .collect()
}
