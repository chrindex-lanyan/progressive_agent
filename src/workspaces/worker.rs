use super::{
    Bridge, ClientReference, CoreEvent, EVENT_LIMIT, FrameError, Host, Lifecycle, OutputFrame,
    QUEUE_LIMIT, Record, Registry, RpcError, Uuid, Value, dispatch_timeout, json, offline, wire,
};
use crate::workbench_worker::{WorkerReloadSettings, WorkspaceForward, credential_frame};
use serde::Deserialize;
use std::{
    collections::{HashMap, VecDeque},
    path::PathBuf,
    process::Stdio,
    sync::{Arc, Mutex, atomic::AtomicU64},
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::Command,
    sync::{broadcast, mpsc, oneshot},
};
use tokio_util::sync::CancellationToken;

const START_TIMEOUT: Duration = Duration::from_secs(20);
const SSH_START_TIMEOUT: Duration = Duration::from_secs(45);
const STOP_TIMEOUT: Duration = Duration::from_secs(6);
const CLIENT_TIMEOUT: Duration = Duration::from_secs(5);
const RELOAD_TIMEOUT: Duration = Duration::from_secs(10);

pub(super) struct Worker {
    pub instance_id: Uuid,
    pub bridge: Arc<Bridge>,
    pub reaped: CancellationToken,
    pub registration_slots: Arc<super::Semaphore>,
    registry: Arc<Registry>,
    route_id: Uuid,
    webui_port: Arc<std::sync::atomic::AtomicU16>,
    pub(super) core_id: Uuid,
    connections: tokio::sync::Mutex<HashMap<Uuid, Arc<WorkerClient>>>,
    subscribed: Mutex<HashMap<Uuid, broadcast::Sender<Value>>>,
    connection_state: Mutex<ConnectionState>,
    max_clients: usize,
}
#[derive(Debug, Clone, Copy)]
struct ConnectionState {
    state: &'static str,
    op_epoch: u64,
    in_flight: bool,
}
impl ConnectionState {
    fn new(initial: &'static str) -> Self {
        Self {
            state: initial,
            op_epoch: 1,
            in_flight: false,
        }
    }
    fn set(&mut self, state: &'static str) -> u64 {
        self.state = state;
        self.in_flight = false;
        self.op_epoch = self.op_epoch.wrapping_add(1);
        self.op_epoch
    }
    fn begin_connecting(&mut self) -> u64 {
        self.state = "connecting";
        self.in_flight = true;
        self.op_epoch = self.op_epoch.wrapping_add(1);
        self.op_epoch
    }
    fn try_begin_connecting(&mut self) -> Option<u64> {
        if self.state != "disconnected" || self.in_flight {
            return None;
        }
        Some(self.begin_connecting())
    }
    fn finish_connecting(&mut self, expected_epoch: u64, state: &'static str) {
        if self.op_epoch == expected_epoch {
            self.state = state;
            self.in_flight = false;
            self.op_epoch = self.op_epoch.wrapping_add(1);
        }
    }
    fn observe(&mut self, state: &'static str) {
        // Passive workspace.get observations must not overwrite an explicit
        // in-flight reconnect or bump op_epoch and discard its finish_connecting.
        if !self.in_flight {
            self.state = state;
        }
    }
}
pub(super) struct WorkerClient {
    reference: Uuid,
    pub events: broadcast::Sender<Value>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Ready {
    workspace_id: Uuid,
    workspace_path: PathBuf,
    device: u64,
    inode: u64,
    max_clients: usize,
}
#[derive(Deserialize)]
struct ObservedWorkspace {
    workspace_id: Uuid,
    workspace_dir: PathBuf,
    lifecycle: String,
    revision: u64,
    #[serde(default)]
    connection_state: Option<String>,
}
fn normalize_connection_state(raw: &str) -> Option<&'static str> {
    match raw {
        "connecting" => Some("connecting"),
        "connected" => Some("connected"),
        "disconnected" => Some("disconnected"),
        _ => None,
    }
}
fn invalid_ready() -> RpcError {
    RpcError::new(-32099, "workspace worker failed startup validation")
}

pub(super) async fn read_frame(
    reader: &mut (impl AsyncBufReadExt + Unpin),
) -> Result<Option<Vec<u8>>, FrameError> {
    let mut result = Vec::new();
    loop {
        let available = reader.fill_buf().await.map_err(|_| FrameError::Io)?;
        if available.is_empty() {
            return if result.is_empty() {
                Ok(None)
            } else {
                Err(FrameError::Truncated)
            };
        }
        let newline = available.iter().position(|b| *b == b'\n');
        let count = newline.unwrap_or(available.len());
        if result.len().saturating_add(count) > wire::MAX_FRAME_BYTES {
            return Err(FrameError::TooLarge);
        }
        result.extend_from_slice(&available[..count]);
        reader.consume(count + usize::from(newline.is_some()));
        if newline.is_some() {
            if result.last() == Some(&b'\r') {
                result.pop();
            }
            return Ok(Some(result));
        }
    }
}

impl Worker {
    pub async fn start(host: &Host, record: Record) -> Result<Arc<Self>, RpcError> {
        if host.stop.is_cancelled() {
            return Err(offline());
        }
        let registry = host.registry.clone();
        registry.verify(&record)?;
        let worker_dir = registry
            .worker_dir(record.id)
            .map_err(|_| invalid_ready())?;
        let mut command = Command::new(&host.core);
        // Workers load the TOML again. Pass both startup budgets even when
        // they came from that file so a later edit cannot split workspaces.
        let storage = host.settings.active_storage;
        command.env(
            crate::config::JOURNAL_CACHE_ENV,
            storage.journal_cache_max_bytes.to_string(),
        );
        command.env(
            crate::config::JOURNAL_MAP_ENV,
            storage.journal_map_max_bytes.to_string(),
        );
        if let Some(config) = &host.config {
            command.arg("--config").arg(config);
            if !record.default {
                command.current_dir(&registry.data);
            }
        }
        command
            .arg("--worker-provider-data")
            .arg(&host.host_settings_dir)
            .arg("--worker-harness-data")
            .arg(&host.host_settings_dir);
        let preface = if host.credential_reservations.is_empty() {
            None
        } else {
            command.arg("--worker-credential-reservation-preface");
            Some(
                credential_frame::encode(&host.credential_reservations)
                    .map_err(|_| invalid_ready())?,
            )
        };
        let is_ssh = record.ssh.is_some();
        let ssh_preface = if let Some(ssh) = &record.ssh {
            command.arg("--worker-ssh-target-preface");
            Some(credential_frame::encode_ssh_target(ssh).map_err(|_| invalid_ready())?)
        } else {
            None
        };
        if record.default {
            command.arg("--worker-default-store");
            for path in registry.protected_in_default(&record.path) {
                if !host
                    .credential_reservations
                    .iter()
                    .any(|(original, registered)| path == original || path == registered)
                {
                    command.arg("--worker-protect-path").arg(path);
                }
            }
        }
        command
            .arg("--workbench-worker")
            .arg(&worker_dir)
            .arg("--worker-workspace")
            .arg(&record.path)
            .arg("--worker-protect")
            .arg(&registry.data)
            .arg("--worker-global-settings-dir")
            .arg(&registry.data)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(unix)]
        command.process_group(0);
        crate::platform::configure_no_window_tokio(&mut command);
        if let Some(id) = record.core_id {
            command.arg("--worker-workspace-id").arg(id.to_string());
        }
        // Desktop uses PA_SHUTDOWN_ON_STDIN_EOF for the top-level Core host
        // process; workspace workers own stdin for framed JSON-RPC control.
        command.env_remove("PA_SHUTDOWN_ON_STDIN_EOF");
        for name in &host.remove_env {
            command.env_remove(name);
        }
        let mut child = command.spawn().map_err(|_| invalid_ready())?;
        #[cfg(windows)]
        let worker_job =
            crate::platform::WindowsJob::attach_tokio_child(&child, "workspace worker");
        let mut writer = child.stdin.take().ok_or_else(invalid_ready)?;
        let _pid = child.id().ok_or_else(invalid_ready)?;
        let mut reader = BufReader::new(child.stdout.take().ok_or_else(invalid_ready)?);
        let stderr_tail = child.stderr.take().map(|mut stderr| {
            let (tx, rx) = oneshot::channel::<String>();
            tokio::spawn(async move {
                let mut captured: VecDeque<u8> = VecDeque::with_capacity(1024);
                let mut chunk = [0u8; 256];
                while let Ok(n) = stderr.read(&mut chunk).await {
                    if n == 0 {
                        break;
                    }
                    for &byte in &chunk[..n] {
                        if captured.len() == 1024 {
                            captured.pop_front();
                        }
                        captured.push_back(byte);
                    }
                }
                let bytes: Vec<u8> = captured.into_iter().collect();
                let text = String::from_utf8_lossy(&bytes)
                    .chars()
                    .map(|ch| if ch.is_control() { ' ' } else { ch })
                    .collect::<String>();
                let _ = tx.send(text.trim().to_owned());
            });
            rx
        });
        let (output, mut frames) = mpsc::channel::<OutputFrame>(QUEUE_LIMIT);
        let stop = host.stop.child_token();
        let reaped = CancellationToken::new();
        let bridge = Arc::new(Bridge {
            output,
            pending: Mutex::new(HashMap::new()),
            counter: AtomicU64::new(1),
            stop: stop.clone(),
        });
        let writer_stop = stop.clone();
        let writer_task = tokio::spawn(async move {
            loop {
                let frame = tokio::select! { biased; _=writer_stop.cancelled()=>break, frame=frames.recv()=>frame };
                let Some(frame) = frame else { break };
                let result = tokio::select! { biased;
                    _=writer_stop.cancelled()=>Err(()),
                    result=async {writer.write_all(&frame.bytes).await?; writer.flush().await}=>result.map_err(|_|()),
                };
                let failed = result.is_err();
                let _ = frame.flushed.send(result);
                if failed {
                    break;
                }
            }
            // Drop stdin to give Core EOF rather than abrupt termination.
            drop(writer);
            writer_stop.cancel();
        });
        let monitor_bridge = bridge.clone();
        let monitor_reaped = reaped.clone();
        tokio::spawn(async move {
            #[cfg(windows)]
            let worker_job = worker_job;
            tokio::select! {
                _=stop.cancelled()=> {
                    if tokio::time::timeout(STOP_TIMEOUT,child.wait()).await.is_err() {
                        #[cfg(windows)]
                        if let Some(job) = &worker_job {
                            job.terminate(1);
                        }
                        let _=child.kill().await;
                    }
                }
                _=child.wait()=>{}
            }
            #[cfg(windows)]
            drop(worker_job);
            monitor_bridge.disconnect();
            let _ = writer_task.await;
            monitor_reaped.cancel();
        });
        let startup_guard = bridge.stop.clone().drop_guard();
        let startup = async {
            for bytes in [preface, ssh_preface].into_iter().flatten() {
                let (flushed, receipt) = oneshot::channel();
                bridge
                    .output
                    .send(OutputFrame { bytes, flushed })
                    .await
                    .map_err(|_| invalid_ready())?;
                receipt
                    .await
                    .map_err(|_| invalid_ready())?
                    .map_err(|_| invalid_ready())?;
            }
            read_frame(&mut reader)
                .await
                .map_err(|_| invalid_ready())?
                .ok_or_else(invalid_ready)
        };
        let checked = async {
            let first = tokio::select! { biased;
                _=bridge.stop.cancelled()=>return Err(invalid_ready()),
                frame=tokio::time::timeout(if is_ssh { SSH_START_TIMEOUT } else { START_TIMEOUT }, startup)=>frame
            }
            .map_err(|_| invalid_ready())??;
            let frame: Value = super::strict_json::parse(&first).map_err(|_| invalid_ready())?;
            if wire::validate_request(&frame).is_err()
                || frame.get("id").is_some()
                || frame.get("result").is_some()
                || frame.get("error").is_some()
                || frame["method"] != "workbench.ready"
            {
                return Err(invalid_ready());
            }
            let ready: Ready =
                serde_json::from_value(frame["params"].clone()).map_err(|_| invalid_ready())?;
            if !crate::platform::paths_equal(&ready.workspace_path, &record.path)
                || ready.device != record.identity.device
                || ready.inode != record.identity.inode
                || ready.max_clients == 0
                || ready.workspace_id.is_nil()
                || record.core_id.is_some_and(|id| id != ready.workspace_id)
            {
                return Err(invalid_ready());
            }
            registry.verify(&record)?;
            registry.bind(record.id, ready.workspace_id)?;
            Ok(ready)
        }
        .await;
        let ready = match checked {
            Ok(ready) => ready,
            Err(error) => {
                bridge.disconnect();
                // Prevent a retry from opening the same Datadir before this child releases it.
                reaped.cancelled().await;
                if let Some(rx) = stderr_tail
                    && let Ok(Ok(detail)) =
                        tokio::time::timeout(Duration::from_millis(200), rx).await
                    && !detail.is_empty()
                {
                    eprintln!(
                        "progressive-agent: workbench worker {} failed to start: {}",
                        record.id, detail
                    );
                }
                return Err(error);
            }
        };
        let _ = startup_guard.disarm();
        let worker = Arc::new(Self {
            instance_id: Uuid::new_v4(),
            bridge,
            reaped,
            registration_slots: Arc::new(super::Semaphore::new(32)),
            registry,
            route_id: record.id,
            webui_port: host.ingress.webui_port.clone(),
            core_id: ready.workspace_id,
            connections: tokio::sync::Mutex::new(HashMap::new()),
            subscribed: Mutex::new(HashMap::new()),
            connection_state: Mutex::new(ConnectionState::new(if is_ssh {
                "connecting"
            } else {
                "connected"
            })),
            max_clients: ready.max_clients,
        });
        let input_worker = worker.clone();
        tokio::spawn(async move {
            loop {
                let frame = tokio::select! { biased;
                    _=input_worker.bridge.stop.cancelled()=>break,
                    frame=read_frame(&mut reader)=>frame,
                };
                let Ok(Some(frame)) = frame else { break };
                let Ok(value) = super::strict_json::parse(&frame) else {
                    break;
                };
                if value.get("method").is_none()
                    || value.get("result").is_some()
                    || value.get("error").is_some()
                {
                    if input_worker.bridge.response(&value).is_err() {
                        break;
                    }
                    continue;
                }
                if wire::validate_request(&value).is_err()
                    || value.get("id").is_some()
                    || value["method"] != "workbench.event"
                {
                    break;
                }
                let Ok(event) = serde_json::from_value::<CoreEvent>(value["params"].clone()) else {
                    break;
                };
                if event.event["method"] == "workspace.changed"
                    && input_worker
                        .observe(&event.event["params"]["workspace"])
                        .is_err()
                {
                    break;
                }
                let routes = input_worker.subscribed.lock().unwrap();
                if let Some(route) = routes.get(&event.client_ref) {
                    let _ = route.send(event.event);
                }
            }
            input_worker.bridge.disconnect();
        });
        Ok(worker)
    }
    pub async fn connect(
        &self,
        client_id: Uuid,
        closed: &CancellationToken,
    ) -> Result<Arc<WorkerClient>, RpcError> {
        let mut conns = self.connections.lock().await;
        if closed.is_cancelled() || self.bridge.stop.is_cancelled() {
            return Err(offline());
        }
        if let Some(client) = conns.get(&client_id) {
            return Ok(client.clone());
        }
        if conns.len() >= self.max_clients {
            return Err(RpcError::new(wire::CAPACITY_FULL, "client capacity full"));
        }
        let result = self
            .bridge
            .request_with_timeout("workbench.client.open", json!({}), CLIENT_TIMEOUT)
            .await;
        let reference = match result {
            Ok(result) => match serde_json::from_value::<ClientReference>(result) {
                Ok(reference) if !reference.client_ref.is_nil() => reference.client_ref,
                _ => {
                    self.bridge.disconnect();
                    return Err(offline());
                }
            },
            Err(error) => {
                if matches!(error.code, super::BRIDGE_TIMEOUT | super::BRIDGE_OFFLINE) {
                    self.bridge.disconnect();
                }
                return Err(error);
            }
        };
        {
            let mut routes = self.subscribed.lock().unwrap();
            if routes.contains_key(&reference) {
                self.bridge.disconnect();
                return Err(offline());
            }
            let (events, _) = broadcast::channel(EVENT_LIMIT);
            let client = Arc::new(WorkerClient { reference, events });
            routes.insert(reference, client.events.clone());
            conns.insert(client_id, client.clone());
            if !closed.is_cancelled() {
                return Ok(client);
            }
        }
        self.close_locked(&mut conns, client_id).await;
        Err(offline())
    }
    async fn close_locked(&self, conns: &mut HashMap<Uuid, Arc<WorkerClient>>, client_id: Uuid) {
        if let Some(client) = conns.remove(&client_id) {
            self.subscribed.lock().unwrap().remove(&client.reference);
            if !self.bridge.stop.is_cancelled()
                && !self
                    .bridge
                    .request_with_timeout(
                        "workbench.client.close",
                        json!(ClientReference {
                            client_ref: client.reference
                        }),
                        CLIENT_TIMEOUT,
                    )
                    .await
                    .is_ok_and(|r| r == json!({}))
            {
                self.bridge.disconnect();
            }
        }
    }
    pub async fn close(&self, client_id: Uuid) {
        let mut conns = self.connections.lock().await;
        self.close_locked(&mut conns, client_id).await;
    }
    pub async fn forward(
        &self,
        client: &WorkerClient,
        request: Value,
        team_enabled_by_default: bool,
        blackboard_enabled_by_default: bool,
    ) -> Result<Value, RpcError> {
        let record = self.registry.get(self.route_id)?;
        if let Err(error) = self.registry.verify(&record) {
            self.bridge.disconnect();
            return Err(error);
        }
        let timeout = dispatch_timeout(&request);
        let result = self
            .bridge
            .request_with_timeout(
                "workbench.forward",
                json!(WorkspaceForward {
                    webui_port: self.webui_port.load(std::sync::atomic::Ordering::Relaxed),
                    workspace_id: Some(self.route_id),
                    client_ref: client.reference,
                    request,
                    team_enabled_by_default,
                    blackboard_enabled_by_default,
                }),
                timeout,
            )
            .await?;
        if !result.is_object() && !result.is_array() && !result.is_null() {
            self.bridge.disconnect();
            return Err(offline());
        }
        Ok(result)
    }
    pub async fn reload_settings(
        &self,
        provider: bool,
        harness: bool,
        mcp: bool,
        mcp_refresh_server: Option<String>,
        web_read_proxy: Option<crate::network::ProxyRoutes>,
    ) -> Result<(), RpcError> {
        if self.bridge.stop.is_cancelled() {
            return if self.reaped.is_cancelled() {
                Ok(())
            } else {
                Err(offline())
            };
        }
        let result = self
            .bridge
            .request_with_timeout(
                "workbench.worker.reload_settings",
                json!(WorkerReloadSettings {
                    provider,
                    harness,
                    mcp,
                    mcp_refresh_server,
                    web_read_proxy,
                }),
                RELOAD_TIMEOUT,
            )
            .await;
        match result {
            Ok(reply) if reply == json!({}) => Ok(()),
            Ok(_) => {
                if !self.bridge.stop.is_cancelled() {
                    self.bridge.disconnect();
                }
                Err(offline())
            }
            Err(error) => {
                if !self.bridge.stop.is_cancelled() {
                    self.bridge.disconnect();
                }
                Err(error)
            }
        }
    }
    pub async fn ssh_status(&self, params: Value) -> Result<Option<Value>, RpcError> {
        if self.bridge.stop.is_cancelled() {
            return Ok(None);
        }
        let reply = self
            .bridge
            .request_with_timeout(
                "workbench.worker.ssh_status",
                params,
                Duration::from_secs(15),
            )
            .await?;
        Ok((!reply.is_null()).then_some(reply))
    }
    pub async fn ssh_close(&self, params: Value) -> Result<Option<Value>, RpcError> {
        if self.bridge.stop.is_cancelled() {
            return Ok(None);
        }
        let reply = self
            .bridge
            .request_with_timeout(
                "workbench.worker.ssh_close",
                params,
                Duration::from_secs(30),
            )
            .await?;
        Ok((!reply.is_null()).then_some(reply))
    }
    pub async fn ssh_reconnect(
        &self,
        connection_id: &str,
        remote_root: &str,
        trust_host_key_sha256: Option<String>,
        helper_binary_path: Option<String>,
    ) -> Result<Value, RpcError> {
        if self.bridge.stop.is_cancelled() {
            return Ok(json!({ "reconnected": false }));
        }
        self.bridge
            .request_with_timeout(
                "workbench.worker.ssh_reconnect",
                json!({
                    "connection_id": connection_id,
                    "remote_root": remote_root,
                    "trust_host_key_sha256": trust_host_key_sha256,
                    "helper_binary_path": helper_binary_path,
                }),
                Duration::from_secs(40),
            )
            .await
    }
    pub fn connection_state(&self) -> &'static str {
        self.connection_state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .state
    }
    pub fn set_connection_state(&self, state: &'static str) -> u64 {
        self.connection_state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .set(state)
    }
    pub fn begin_connecting(&self) -> u64 {
        self.connection_state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .begin_connecting()
    }
    pub fn try_begin_connecting(&self) -> Option<u64> {
        self.connection_state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .try_begin_connecting()
    }
    pub fn finish_connecting(&self, expected_epoch: u64, state: &'static str) {
        self.connection_state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .finish_connecting(expected_epoch, state);
    }
    pub fn observe(&self, workspace: &Value) -> Result<(), RpcError> {
        let value: ObservedWorkspace =
            serde_json::from_value(workspace.clone()).map_err(|_| offline())?;
        let row = self.registry.get(self.route_id)?;
        if value.workspace_id != self.core_id
            || !crate::platform::paths_equal(&value.workspace_dir, &row.path)
        {
            self.bridge.disconnect();
            return Err(offline());
        }
        if let Some(state) = value
            .connection_state
            .as_deref()
            .and_then(normalize_connection_state)
        {
            self.connection_state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .observe(state);
        }
        let archived = match value.lifecycle.as_str() {
            "active" => false,
            "archived" => true,
            _ => return Err(offline()),
        };
        self.registry.observe(
            self.route_id,
            self.core_id,
            Lifecycle {
                revision: value.revision,
                archived,
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::ConnectionState;

    #[test]
    fn passive_observe_does_not_invalidate_in_flight_reconnect_finish() {
        let mut cs = ConnectionState::new("disconnected");
        let epoch = cs.try_begin_connecting().expect("should begin connecting");
        assert_eq!(cs.state, "connecting");
        assert!(cs.try_begin_connecting().is_none());

        // Polling workspace.get during an in-flight reconnect must neither clobber
        // "connecting" nor bump op_epoch and drop finish_connecting.
        cs.observe("disconnected");
        assert_eq!(cs.state, "connecting");
        cs.observe("connecting");
        assert_eq!(cs.state, "connecting");

        cs.finish_connecting(epoch, "connected");
        assert_eq!(cs.state, "connected");

        // Once settled, passive observations update state normally.
        cs.observe("disconnected");
        assert_eq!(cs.state, "disconnected");
    }

    #[test]
    fn explicit_close_or_newer_reconnect_supersedes_old_finish() {
        let mut cs = ConnectionState::new("disconnected");
        let old_epoch = cs.try_begin_connecting().unwrap();
        // Explicit ssh_close cancels the older reconnect outcome.
        cs.set("disconnected");
        cs.finish_connecting(old_epoch, "connected");
        assert_eq!(cs.state, "disconnected");

        let e1 = cs.begin_connecting();
        let e2 = cs.begin_connecting();
        cs.finish_connecting(e1, "disconnected");
        assert_eq!(cs.state, "connecting");
        cs.finish_connecting(e2, "connected");
        assert_eq!(cs.state, "connected");
    }
}
