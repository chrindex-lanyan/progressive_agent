#![forbid(unsafe_code)]
//! Preset SSH workspace backend plugin library (`pa-workspace-ssh`).

pub mod bootstrap;
pub mod known_hosts;
pub mod ssh_client;

use std::{collections::HashMap, path::PathBuf, sync::Arc};

use pa_plugin_protocol::{
    NOT_READY, RpcError, failure, success, validate_request,
    workspace::{
        ActiveRemoteSession, CapabilitiesResult, HandshakeParams, HandshakeResult,
        METHOD_CAPABILITIES, METHOD_HANDSHAKE, METHOD_SSH_CLOSE, METHOD_SSH_INSTALL_HELPER,
        METHOD_SSH_OPEN, METHOD_SSH_PROBE, METHOD_SSH_STATUS, RemoteWorkspaceState, SshCloseParams,
        SshCloseResult, SshInstallHelperParams, SshOpenParams, SshOpenResult, SshProbeParams,
        SshStatusParams, SshStatusResult, VALID_WORKSPACE_CAPABILITIES, WORKSPACE_PROTOCOL_MAJOR,
        protocol_version,
    },
};
use serde_json::{Value, json};
use tokio::sync::Mutex as AsyncMutex;

use crate::{bootstrap::OpenedHelperSession, known_hosts::KnownHostsStore};

pub const BACKEND_ID: &str = "ssh";

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct SessionKey {
    connection_id: String,
    remote_root: String,
}

pub struct PluginRuntime {
    known_hosts: AsyncMutex<Option<Arc<KnownHostsStore>>>,
    sessions: AsyncMutex<HashMap<SessionKey, Arc<OpenedHelperSession>>>,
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
        let drained: Vec<Arc<OpenedHelperSession>> = {
            let mut guard = self.sessions.lock().await;
            guard.drain().map(|(_, session)| session).collect()
        };
        for session in drained {
            session.channel.close().await;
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
                    plugin_version: env!("CARGO_PKG_VERSION").to_string(),
                    capabilities: declared_capabilities(),
                };
                Ok(json!(result))
            }
            METHOD_CAPABILITIES => {
                let active_count = self.sessions.lock().await.len();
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
            METHOD_SSH_INSTALL_HELPER => {
                let parsed: SshInstallHelperParams = serde_json::from_value(params)
                    .map_err(|_| RpcError::invalid_params("invalid ssh.install_helper params"))?;
                let store = self.store().await?;
                let out = bootstrap::install_helper(parsed, store)
                    .await
                    .map_err(|msg| {
                        if msg == "helper_install_confirmation_required" {
                            RpcError::new(
                                pa_plugin_protocol::CONFLICT,
                                "user confirmation is required to install or upgrade pa-helper",
                            )
                            .with_data(json!({"code": msg}))
                        } else {
                            RpcError::new(NOT_READY, msg)
                        }
                    })?;
                Ok(json!(out))
            }
            METHOD_SSH_OPEN => {
                let parsed: SshOpenParams = serde_json::from_value(params)
                    .map_err(|_| RpcError::invalid_params("invalid ssh.open params"))?;
                let store = self.store().await?;
                let key = SessionKey {
                    connection_id: parsed.target.connection_id.clone(),
                    remote_root: parsed.target.remote_root.clone(),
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
                            detail: None,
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
                                    .is_none_or(|root| k.remote_root == root)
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
                let guard = self.sessions.lock().await;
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
            _ => Err(RpcError::new(-32601, format!("method not found: {method}"))),
        }
    }
}

fn declared_capabilities() -> Vec<String> {
    VALID_WORKSPACE_CAPABILITIES
        .iter()
        .map(|cap| (*cap).to_string())
        .collect()
}
