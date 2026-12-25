#![forbid(unsafe_code)]
//! `russh 0.66.1` SSH client wrapper, bootstrap exec capture, and long-lived
//! helper stdio JSON-RPC channel.
//!
//! Security boundaries:
//! - Strict host-key verification via [`KnownHostsStore`] during KEX.
//! - Credential references (`KeyFile`, `PasswordEnv`) are read locally at
//!   connect time and zeroized; secrets are never logged or returned.
//! - SSH agent forwarding is never requested.

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

use pa_plugin_protocol::{
    MAX_FRAME_BYTES, NOT_READY, RpcError, request as rpc_request,
    workspace::{BrowserBridgeFailure, HELPER_METHOD_PING, HostKeyInfo, SshAuthRef, SshTarget},
};
use russh::{
    ChannelMsg, ChannelReadHalf, ChannelWriteHalf, Disconnect,
    client::{self, Handle, Msg},
    keys::{HashAlg, PrivateKeyWithHashAlg, PublicKeyOrCertificate, load_secret_key},
};
use serde_json::Value;
use tokio::{
    sync::{Mutex as AsyncMutex, oneshot},
    task::JoinHandle,
    time::timeout,
};
use zeroize::Zeroizing;

use crate::known_hosts::{HostKeyFailure, KnownHostsStore};

const DEFAULT_TIMEOUT_MS: u64 = 15_000;
const MIN_TIMEOUT_MS: u64 = 1_000;
const MAX_TIMEOUT_MS: u64 = 120_000;

#[derive(Debug)]
pub enum SshError {
    HostKeyUntrusted(HostKeyInfo),
    HostKeyMismatch(HostKeyInfo),
    AuthFailed(String),
    ConnectFailed(String),
    ChannelFailed(String),
    Timeout(String),
}

impl SshError {
    pub fn message(&self) -> String {
        match self {
            Self::HostKeyUntrusted(info) => {
                format!(
                    "untrusted host key for {} ({})",
                    info.host_id, info.sha256_fingerprint
                )
            }
            Self::HostKeyMismatch(info) => {
                format!("host key mismatch for {}", info.host_id)
            }
            Self::AuthFailed(msg)
            | Self::ConnectFailed(msg)
            | Self::ChannelFailed(msg)
            | Self::Timeout(msg) => msg.clone(),
        }
    }
}

struct StrictClientHandler {
    host_id: String,
    trusted_fingerprint: Option<String>,
    known_hosts: Arc<KnownHostsStore>,
    key_failure: Arc<Mutex<Option<HostKeyFailure>>>,
}

impl client::Handler for StrictClientHandler {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        server_public_key: &PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        let key = server_public_key.public_key();
        let algorithm = key.algorithm().as_str().to_string();
        let fingerprint = key.fingerprint(HashAlg::Sha256).to_string();
        match self.known_hosts.verify_or_trust(
            &self.host_id,
            &algorithm,
            &fingerprint,
            self.trusted_fingerprint.as_deref(),
        ) {
            Ok(_) => Ok(true),
            Err(failure) => {
                if let Ok(mut guard) = self.key_failure.lock() {
                    *guard = Some(failure);
                }
                Ok(false)
            }
        }
    }
}

pub struct ExecOutput {
    pub exit_code: Option<u32>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

pub struct SshConnection {
    handle: Handle<StrictClientHandler>,
    default_timeout: Duration,
}

impl SshConnection {
    pub async fn connect(
        target: &SshTarget,
        known_hosts: Arc<KnownHostsStore>,
        trusted_fingerprint: Option<String>,
        auth_secret: Option<&str>,
    ) -> Result<Self, SshError> {
        let op_timeout = Duration::from_millis(
            target
                .timeout_ms
                .unwrap_or(DEFAULT_TIMEOUT_MS)
                .clamp(MIN_TIMEOUT_MS, MAX_TIMEOUT_MS),
        );
        let key_failure: Arc<Mutex<Option<HostKeyFailure>>> = Arc::new(Mutex::new(None));
        let handler = StrictClientHandler {
            host_id: target.host_key_id(),
            trusted_fingerprint,
            known_hosts,
            key_failure: Arc::clone(&key_failure),
        };
        let config = Arc::new(client::Config {
            inactivity_timeout: Some(Duration::from_secs(60)),
            keepalive_interval: Some(Duration::from_secs(15)),
            ..client::Config::default()
        });
        let addr = (target.host.as_str(), target.port);
        let mut handle = match timeout(op_timeout, client::connect(config, addr, handler)).await {
            Ok(Ok(handle)) => handle,
            Ok(Err(err)) => {
                if let Some(failure) = key_failure.lock().ok().and_then(|mut g| g.take()) {
                    return Err(match failure {
                        HostKeyFailure::Untrusted(info) => SshError::HostKeyUntrusted(info),
                        HostKeyFailure::Mismatch(info) => SshError::HostKeyMismatch(info),
                        HostKeyFailure::Storage(msg) => SshError::ConnectFailed(msg),
                    });
                }
                return Err(SshError::ConnectFailed(format!(
                    "SSH connection failed: {err}"
                )));
            }
            Err(_) => {
                return Err(SshError::Timeout(format!(
                    "SSH connection to {} timed out",
                    target.host_key_id()
                )));
            }
        };

        if let Err(err) = authenticate(&mut handle, target, auth_secret, op_timeout).await {
            let _ = handle.disconnect(Disconnect::ByApplication, "", "en").await;
            return Err(err);
        }

        Ok(Self {
            handle,
            default_timeout: op_timeout,
        })
    }

    pub fn default_timeout(&self) -> Duration {
        self.default_timeout
    }

    /// Runs a bounded bootstrap command (e.g. `uname`, `sha256sum`, or atomic helper upload).
    /// Never used as a fallback for workspace file or model command execution.
    pub async fn exec_capture(
        &self,
        command: &str,
        stdin_bytes: Option<&[u8]>,
        max_output_bytes: usize,
        op_timeout: Duration,
    ) -> Result<ExecOutput, SshError> {
        timeout(op_timeout, async {
            let mut channel =
                self.handle.channel_open_session().await.map_err(|err| {
                    SshError::ChannelFailed(format!("channel open failed: {err}"))
                })?;
            channel
                .exec(true, command)
                .await
                .map_err(|err| SshError::ChannelFailed(format!("exec request failed: {err}")))?;

            if let Some(payload) = stdin_bytes {
                // Stream upload in bounded chunks to respect SSH channel windowing.
                for chunk in payload.chunks(32 * 1024) {
                    channel.data(chunk).await.map_err(|err| {
                        SshError::ChannelFailed(format!("stdin upload failed: {err}"))
                    })?;
                }
                channel
                    .eof()
                    .await
                    .map_err(|err| SshError::ChannelFailed(format!("stdin eof failed: {err}")))?;
            }

            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            let mut exit_code = None;
            while let Some(msg) = channel.wait().await {
                match msg {
                    ChannelMsg::Data { data } => {
                        let room = max_output_bytes.saturating_sub(stdout.len());
                        if room > 0 {
                            stdout.extend_from_slice(&data[..data.len().min(room)]);
                        }
                    }
                    ChannelMsg::ExtendedData { data, ext: 1 } => {
                        let room = max_output_bytes.saturating_sub(stderr.len());
                        if room > 0 {
                            stderr.extend_from_slice(&data[..data.len().min(room)]);
                        }
                    }
                    ChannelMsg::ExitStatus { exit_status } => {
                        exit_code = Some(exit_status);
                    }
                    ChannelMsg::Close => break,
                    _ => {}
                }
            }
            Ok(ExecOutput {
                exit_code,
                stdout,
                stderr,
            })
        })
        .await
        .map_err(|_| SshError::Timeout("bootstrap SSH exec timed out".into()))?
    }

    /// Launches `pa-helper` over a dedicated SSH exec channel (stdio framing).
    pub async fn launch_helper(
        self,
        helper_remote_path: &str,
        workspace_root: &str,
    ) -> Result<HelperChannel, SshError> {
        let cmd = format!(
            "exec {} --workspace-root {}",
            shell_quote(helper_remote_path),
            shell_quote(workspace_root)
        );
        let channel_res = timeout(self.default_timeout, async {
            let channel = self.handle.channel_open_session().await.map_err(|err| {
                SshError::ChannelFailed(format!("helper channel open failed: {err}"))
            })?;
            channel
                .exec(true, cmd)
                .await
                .map_err(|err| SshError::ChannelFailed(format!("helper launch failed: {err}")))?;
            Ok::<_, SshError>(channel)
        })
        .await
        .map_err(|_| SshError::Timeout("helper launch timed out".into()))
        .and_then(|inner| inner);

        let channel = match channel_res {
            Ok(channel) => channel,
            Err(err) => {
                self.disconnect().await;
                return Err(err);
            }
        };

        let connection = Arc::new(self);
        let (read_half, write_half) = channel.split();
        let dead = Arc::new(AtomicBool::new(false));
        let pending: PendingMap = Arc::new(Mutex::new(HashMap::new()));
        let write_half = Arc::new(AsyncMutex::new(write_half));
        let next_id = Arc::new(AtomicU64::new(1));
        let reader_task = Arc::new(Mutex::new(Some(tokio::spawn(run_helper_reader(
            read_half,
            Arc::clone(&dead),
            Arc::clone(&pending),
            Arc::clone(&write_half),
            Arc::clone(&connection),
        )))));
        // Periodic lightweight heartbeat so remote pa-helper's host-liveness
        // watchdog keeps live sessions up while promptly cleaning up orphaned
        // remote helpers if the host disappears.
        let ping_conn = Arc::clone(&connection);
        let ping_dead = Arc::clone(&dead);
        let ping_writer = Arc::clone(&write_half);
        let ping_next_id = Arc::clone(&next_id);
        let ping_pending = Arc::clone(&pending);
        let ping_reader = Arc::clone(&reader_task);
        let heartbeat_task = tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(60));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            interval.tick().await; // skip immediate tick
            let mut consecutive_timeouts = 0u32;
            let tear_down = |reason: &str| {
                ping_dead.store(true, Ordering::Release);
                fail_all_pending(&ping_pending, reason);
                if let Ok(mut task) = ping_reader.lock()
                    && let Some(handle) = task.take()
                {
                    handle.abort();
                }
            };
            loop {
                interval.tick().await;
                if ping_dead.load(Ordering::Acquire) {
                    break;
                }
                let req_id = ping_next_id.fetch_add(1, Ordering::Relaxed);
                let frame = rpc_request(req_id, HELPER_METHOD_PING, serde_json::json!({}));
                let Ok(mut encoded) = serde_json::to_vec(&frame) else {
                    continue;
                };
                encoded.push(b'\n');
                let (tx, rx) = oneshot::channel();
                if let Ok(mut map) = ping_pending.lock() {
                    map.insert(req_id, tx);
                }
                let wrote = timeout(Duration::from_secs(10), async {
                    let writer = ping_writer.lock().await;
                    writer.data(encoded.as_slice()).await
                })
                .await;
                if !matches!(wrote, Ok(Ok(()))) {
                    if let Ok(mut map) = ping_pending.lock() {
                        map.remove(&req_id);
                    }
                    tear_down("SSH heartbeat write failed");
                    teardown_transport(&ping_writer, &ping_conn).await;
                    break;
                }
                match timeout(Duration::from_secs(15), rx).await {
                    Ok(Ok(Ok(_))) => {
                        consecutive_timeouts = 0;
                    }
                    Ok(Ok(Err(_))) | Ok(Err(_)) => {
                        if let Ok(mut map) = ping_pending.lock() {
                            map.remove(&req_id);
                        }
                        if !ping_dead.load(Ordering::Acquire) {
                            tear_down("SSH heartbeat channel error");
                            teardown_transport(&ping_writer, &ping_conn).await;
                        }
                        break;
                    }
                    Err(_) => {
                        if let Ok(mut map) = ping_pending.lock() {
                            map.remove(&req_id);
                        }
                        if ping_dead.load(Ordering::Acquire) {
                            break;
                        }
                        consecutive_timeouts = consecutive_timeouts.saturating_add(1);
                        if consecutive_timeouts >= 2 {
                            tear_down("SSH heartbeat timed out");
                            teardown_transport(&ping_writer, &ping_conn).await;
                            break;
                        }
                    }
                }
            }
        });
        Ok(HelperChannel {
            browser: tokio::sync::OnceCell::new(),
            connection,
            dead,
            write_half,
            next_id,
            pending,
            reader_task,
            heartbeat_task: Mutex::new(Some(heartbeat_task)),
        })
    }

    pub async fn disconnect(&self) {
        let _ = self
            .handle
            .disconnect(Disconnect::ByApplication, "", "en")
            .await;
    }
}

type PendingMap = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value, RpcError>>>>>;

/// Long-lived JSON-RPC 2.0 channel attached to one remote `pa-helper` process.
///
/// Uses a dedicated background reader task demuxing responses by JSON-RPC `id`
/// so concurrent requests (e.g. `proc.cancel`, `job.read`, `fs.*`) never block
/// behind a long-running `proc.exec`. Any framing/EOF error or RPC timeout fails
/// closed, marks the channel dead, and wakes all pending callers immediately.
pub struct HelperChannel {
    browser: tokio::sync::OnceCell<BrowserListener>,
    connection: Arc<SshConnection>,
    dead: Arc<AtomicBool>,
    write_half: Arc<AsyncMutex<ChannelWriteHalf<Msg>>>,
    next_id: Arc<AtomicU64>,
    pending: PendingMap,
    reader_task: Arc<Mutex<Option<JoinHandle<()>>>>,
    heartbeat_task: Mutex<Option<JoinHandle<()>>>,
}

impl HelperChannel {
    pub async fn browser_bridge(
        &self,
    ) -> Result<pa_plugin_protocol::workspace::BrowserBridge, RpcError> {
        let listener = self
            .browser
            .get_or_try_init(|| BrowserListener::start(self.connection.clone()))
            .await?;
        Ok(listener.route)
    }

    pub fn is_dead(&self) -> bool {
        self.dead.load(Ordering::Acquire)
    }

    pub async fn call(
        &self,
        method: &str,
        params: Value,
        rpc_timeout: Duration,
    ) -> Result<Value, RpcError> {
        if self.is_dead() {
            return Err(RpcError::new(
                NOT_READY,
                "pa-helper channel is closed or disconnected",
            ));
        }

        let req_id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let frame = rpc_request(req_id, method, params);
        let mut encoded = serde_json::to_vec(&frame)
            .map_err(|_| RpcError::new(-32603, "failed to encode helper RPC request"))?;
        encoded.push(b'\n');
        if encoded.len() > MAX_FRAME_BYTES {
            return Err(RpcError::new(
                pa_plugin_protocol::RESPONSE_TOO_LARGE,
                "helper RPC request exceeds frame limit",
            ));
        }

        let (tx, rx) = oneshot::channel();
        {
            let mut map = self
                .pending
                .lock()
                .map_err(|_| RpcError::new(NOT_READY, "helper pending map poisoned"))?;
            if self.is_dead() {
                return Err(RpcError::new(
                    NOT_READY,
                    "pa-helper channel is closed or disconnected",
                ));
            }
            map.insert(req_id, tx);
        }

        // Write under write_half lock only (short critical section) so other RPCs
        // such as `proc.cancel` can proceed while we wait on `rx`.
        let write_res = timeout(Duration::from_secs(5), async {
            let writer = self.write_half.lock().await;
            writer.data(encoded.as_slice()).await
        })
        .await;

        match write_res {
            Ok(Ok(())) => {}
            Ok(Err(err)) => {
                self.remove_pending(req_id);
                self.close().await;
                return Err(RpcError::new(
                    NOT_READY,
                    format!("helper write failed: {err}"),
                ));
            }
            Err(_) => {
                self.remove_pending(req_id);
                self.close().await;
                return Err(RpcError::new(
                    NOT_READY,
                    format!("helper write for '{method}' timed out"),
                ));
            }
        }

        match timeout(rpc_timeout, rx).await {
            Ok(Ok(reply)) => reply,
            Ok(Err(_)) => Err(
                RpcError::new(NOT_READY, "pa-helper channel closed").with_data(serde_json::json!({
                    "code": "remote_disconnected",
                    "state": "disconnected",
                })),
            ),
            Err(_) => {
                // Keep the multiplexed SSH helper channel alive on single-RPC
                // read timeouts so running background jobs and emergency PTYs
                // are not torn down; framing integrity is preserved by req_id.
                self.remove_pending(req_id);
                Err(
                    RpcError::new(NOT_READY, format!("helper RPC '{method}' timed out"))
                        .with_data(serde_json::json!({ "code": "timeout" })),
                )
            }
        }
    }

    fn remove_pending(&self, req_id: u64) {
        if let Ok(mut map) = self.pending.lock() {
            map.remove(&req_id);
        }
    }

    pub async fn close(&self) {
        if let Some(listener) = self.browser.get() {
            listener.task.abort();
        }
        self.dead.store(true, Ordering::Release);
        fail_all_pending(&self.pending, "pa-helper channel closed");
        if let Ok(mut task) = self.heartbeat_task.lock()
            && let Some(handle) = task.take()
        {
            handle.abort();
        }
        if let Ok(mut task) = self.reader_task.lock()
            && let Some(handle) = task.take()
        {
            handle.abort();
        }
        teardown_transport(&self.write_half, &self.connection).await;
    }
}

// The SSH transport belongs to the workspace. Only a browser instance holding
// this workspace's private ticket can request a remote loopback stream.
struct BrowserListener {
    route: pa_plugin_protocol::workspace::BrowserBridge,
    task: JoinHandle<()>,
}

impl Drop for BrowserListener {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn bridge_failure(error: russh::Error) -> BrowserBridgeFailure {
    use russh::{ChannelOpenFailure, Error};
    match error {
        Error::ChannelOpenFailure(ChannelOpenFailure::AdministrativelyProhibited) => {
            BrowserBridgeFailure::Denied
        }
        Error::ChannelOpenFailure(ChannelOpenFailure::ConnectFailed) => {
            BrowserBridgeFailure::Unreachable
        }
        // russh lost the channel-confirmation sender or the session receiver.
        Error::Disconnect | Error::SendError => BrowserBridgeFailure::Disconnected,
        _ => BrowserBridgeFailure::Unavailable,
    }
}

impl BrowserListener {
    async fn start(connection: Arc<SshConnection>) -> Result<Self, RpcError> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt, copy_bidirectional};
        let unavailable = |_| RpcError::new(NOT_READY, "browser_forward_unavailable");
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .map_err(unavailable)?;
        let route = pa_plugin_protocol::workspace::BrowserBridge {
            port: listener.local_addr().map_err(unavailable)?.port(),
            ticket: uuid::Uuid::new_v4(),
        };
        let task = tokio::spawn(async move {
            let mut streams = tokio::task::JoinSet::new();
            while let Ok((mut socket, peer)) = listener.accept().await {
                while streams.try_join_next().is_some() {}
                let connection = connection.clone();
                streams.spawn(async move {
                    let connect = async {
                        let mut ticket = [0; 16];
                        socket.read_exact(&mut ticket).await.ok()?;
                        if ticket != *route.ticket.as_bytes() {
                            return None;
                        }
                        let host = match socket.read_u8().await.ok()? {
                            4 => "127.0.0.1",
                            6 => "::1",
                            _ => return None,
                        };
                        let port = socket.read_u16().await.ok()?;
                        Some(
                            connection
                                .handle
                                .channel_open_direct_tcpip(
                                    host,
                                    u32::from(port),
                                    "127.0.0.1",
                                    u32::from(peer.port()),
                                )
                                .await,
                        )
                    };
                    let Ok(Some(result)) = timeout(Duration::from_secs(6), connect).await else {
                        return;
                    };
                    let channel = match result {
                        Ok(channel) => channel,
                        Err(error) => {
                            let _ = socket.write_u8(bridge_failure(error) as u8).await;
                            return;
                        }
                    };
                    if socket.write_u8(0).await.is_ok() {
                        let _ = copy_bidirectional(&mut socket, &mut channel.into_stream()).await;
                    }
                });
            }
        });
        Ok(Self { route, task })
    }
}

async fn teardown_transport(
    write_half: &Arc<AsyncMutex<ChannelWriteHalf<Msg>>>,
    connection: &Arc<SshConnection>,
) {
    let _ = timeout(Duration::from_secs(2), async {
        let writer = write_half.lock().await;
        let _ = writer.eof().await;
        let _ = writer.close().await;
    })
    .await;
    let _ = timeout(Duration::from_secs(2), connection.disconnect()).await;
}

impl Drop for HelperChannel {
    fn drop(&mut self) {
        self.dead.store(true, Ordering::Release);
        fail_all_pending(&self.pending, "pa-helper channel dropped");
        if let Ok(mut task) = self.heartbeat_task.lock()
            && let Some(handle) = task.take()
        {
            handle.abort();
        }
        if let Ok(mut task) = self.reader_task.lock()
            && let Some(handle) = task.take()
        {
            handle.abort();
        }
    }
}

fn fail_all_pending(pending: &PendingMap, reason: &str) {
    if let Ok(mut map) = pending.lock() {
        for (_, tx) in map.drain() {
            let _ = tx.send(Err(RpcError::new(NOT_READY, reason.to_string())));
        }
    }
}

fn dispatch_helper_line(line: &[u8], pending: &PendingMap) -> Result<(), &'static str> {
    let trimmed_end = line
        .iter()
        .rposition(|&b| b != b'\r' && b != b'\n')
        .map_or(0, |idx| idx + 1);
    let clean = &line[..trimmed_end];
    if clean.is_empty() {
        return Ok(());
    }
    let value: Value =
        serde_json::from_slice(clean).map_err(|_| "invalid JSON response from pa-helper")?;
    let obj = value
        .as_object()
        .ok_or("non-object response from pa-helper")?;
    let req_id = obj
        .get("id")
        .and_then(Value::as_u64)
        .ok_or("missing numeric response id from pa-helper")?;
    let reply = if let Some(error) = obj.get("error") {
        let err = serde_json::from_value::<RpcError>(error.clone())
            .unwrap_or_else(|_| RpcError::new(NOT_READY, "malformed error from pa-helper"));
        Err(err)
    } else if let Some(result) = obj.get("result") {
        Ok(result.clone())
    } else {
        Err(RpcError::new(NOT_READY, "missing result from pa-helper"))
    };
    if let Ok(mut map) = pending.lock()
        && let Some(tx) = map.remove(&req_id)
    {
        let _ = tx.send(reply);
    }
    Ok(())
}

/// Feeds an arbitrary SSH data chunk into `buffer`, enforcing `MAX_FRAME_BYTES`
/// strictly per newline-delimited frame (never falsely tripping when two valid
/// pipelined responses coalesce inside one SSH chunk).
fn feed_helper_chunk(
    buffer: &mut Vec<u8>,
    mut slice: &[u8],
    pending: &PendingMap,
) -> Result<(), &'static str> {
    while let Some(nl) = slice.iter().position(|&b| b == b'\n') {
        let segment = &slice[..nl];
        if buffer.len().saturating_add(segment.len()) > MAX_FRAME_BYTES {
            return Err("pa-helper response exceeds maximum frame size");
        }
        buffer.extend_from_slice(segment);
        dispatch_helper_line(buffer, pending)?;
        buffer.clear();
        slice = &slice[nl + 1..];
    }
    if buffer.len().saturating_add(slice.len()) > MAX_FRAME_BYTES {
        return Err("pa-helper response exceeds maximum frame size");
    }
    buffer.extend_from_slice(slice);
    Ok(())
}

async fn run_helper_reader(
    mut read_half: ChannelReadHalf,
    dead: Arc<AtomicBool>,
    pending: PendingMap,
    write_half: Arc<AsyncMutex<ChannelWriteHalf<Msg>>>,
    connection: Arc<SshConnection>,
) {
    let mut buffer: Vec<u8> = Vec::with_capacity(4096);
    let failure_reason: String = loop {
        match read_half.wait().await {
            Some(ChannelMsg::Data { data }) => {
                if let Err(reason) = feed_helper_chunk(&mut buffer, &data, &pending) {
                    break reason.to_string();
                }
            }
            Some(ChannelMsg::ExtendedData { .. }) => {
                // Ignore helper stderr on the RPC frame stream.
            }
            Some(ChannelMsg::ExitStatus { exit_status }) => {
                break format!("pa-helper exited unexpectedly (code {exit_status})");
            }
            Some(ChannelMsg::Eof | ChannelMsg::Close) | None => {
                break "pa-helper channel closed".to_string();
            }
            _ => {}
        }
    };

    dead.store(true, Ordering::Release);
    fail_all_pending(&pending, &failure_reason);
    teardown_transport(&write_half, &connection).await;
}

fn expand_key_path_with(
    raw: &str,
    mut env_var: impl FnMut(&str) -> Option<std::ffi::OsString>,
) -> std::path::PathBuf {
    #[cfg(windows)]
    if raw.len() >= 14
        && raw.as_bytes()[..13].eq_ignore_ascii_case(b"%userprofile%")
        && matches!(raw.as_bytes()[13], b'\\' | b'/')
        && let Some(home) = env_var("USERPROFILE").filter(|h| !h.is_empty())
    {
        return std::path::PathBuf::from(home).join(&raw[14..]);
    }
    if let Some(rest) = raw.strip_prefix("~/").or_else(|| raw.strip_prefix("~\\")) {
        #[cfg(windows)]
        let home = env_var("USERPROFILE")
            .filter(|h| !h.is_empty())
            .or_else(|| env_var("HOME").filter(|h| !h.is_empty()));
        #[cfg(not(windows))]
        let home = env_var("HOME").filter(|h| !h.is_empty());
        if let Some(home) = home {
            return std::path::PathBuf::from(home).join(rest);
        }
    }
    std::path::PathBuf::from(raw)
}

fn expand_key_path(raw: &str) -> std::path::PathBuf {
    expand_key_path_with(raw, |key| std::env::var_os(key))
}

async fn authenticate(
    handle: &mut Handle<StrictClientHandler>,
    target: &SshTarget,
    auth_secret: Option<&str>,
    op_timeout: Duration,
) -> Result<(), SshError> {
    match &target.auth {
        SshAuthRef::KeyFile {
            path,
            passphrase_env,
        } => {
            let passphrase: Option<Zeroizing<String>> = match passphrase_env {
                Some(env_name) => {
                    let val = match auth_secret {
                        Some(secret) => secret.to_string(),
                        None => std::env::var(env_name).map_err(|_| {
                            SshError::AuthFailed(format!(
                                "passphrase environment variable '{env_name}' is not set"
                            ))
                        })?,
                    };
                    Some(Zeroizing::new(val))
                }
                None => None,
            };
            let resolved_key_path = expand_key_path(path);
            match std::fs::metadata(&resolved_key_path) {
                Ok(meta) if meta.is_file() => {}
                Ok(_) => {
                    return Err(SshError::AuthFailed(
                        "SSH private key path is not a regular file".into(),
                    ));
                }
                Err(io_err) => {
                    let msg = match io_err.kind() {
                        std::io::ErrorKind::NotFound => "SSH private key file not found",
                        std::io::ErrorKind::PermissionDenied => {
                            "SSH private key file permission denied"
                        }
                        _ => "SSH private key file could not be accessed",
                    };
                    return Err(SshError::AuthFailed(msg.into()));
                }
            }
            let key_pair = load_secret_key(
                &resolved_key_path,
                passphrase.as_deref().map(String::as_str),
            )
            .map_err(|_| {
                let msg = if passphrase.is_none() {
                    "failed to load SSH private key (encrypted key may require passphrase_env, or key format is unsupported)"
                } else {
                    "failed to decrypt SSH private key (wrong passphrase or unsupported key format)"
                };
                SshError::AuthFailed(msg.into())
            })?;
            let hash_alg = timeout(op_timeout, handle.best_supported_rsa_hash())
                .await
                .map_err(|_| SshError::Timeout("SSH auth negotiation timed out".into()))?
                .ok()
                .flatten()
                .flatten();
            let auth_res = timeout(
                op_timeout,
                handle.authenticate_publickey(
                    target.username.clone(),
                    PrivateKeyWithHashAlg::new(Arc::new(key_pair), hash_alg),
                ),
            )
            .await
            .map_err(|_| SshError::Timeout("SSH public-key authentication timed out".into()))?
            .map_err(|err| SshError::AuthFailed(format!("SSH public-key auth error: {err}")))?;
            if !auth_res.success() {
                return Err(SshError::AuthFailed(
                    "SSH public-key authentication rejected".into(),
                ));
            }
            Ok(())
        }
        SshAuthRef::PasswordEnv { env } => {
            let password = Zeroizing::new(match auth_secret {
                Some(secret) => secret.to_string(),
                None => std::env::var(env).map_err(|_| {
                    SshError::AuthFailed(format!(
                        "password environment variable '{env}' is not set"
                    ))
                })?,
            });
            let auth_res = timeout(
                op_timeout,
                handle.authenticate_password(target.username.clone(), password.as_str()),
            )
            .await
            .map_err(|_| SshError::Timeout("SSH password authentication timed out".into()))?
            .map_err(|err| SshError::AuthFailed(format!("SSH password auth error: {err}")))?;
            if !auth_res.success() {
                return Err(SshError::AuthFailed(
                    "SSH password authentication rejected".into(),
                ));
            }
            Ok(())
        }
    }
}

/// Strict POSIX single-quote escaping so bootstrap commands never suffer shell injection.
pub fn shell_quote(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 2);
    out.push('\'');
    for ch in input.chars() {
        if ch == '\'' {
            out.push_str("'\"'\"'");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bridge_reports_only_confirmed_ssh_failure_reasons() {
        use russh::{ChannelOpenFailure, Error};
        for (error, expected) in [
            (
                Error::ChannelOpenFailure(ChannelOpenFailure::AdministrativelyProhibited),
                "browser_forward_denied",
            ),
            (
                Error::ChannelOpenFailure(ChannelOpenFailure::ConnectFailed),
                "browser_remote_unreachable",
            ),
            (
                Error::ChannelOpenFailure(ChannelOpenFailure::ResourceShortage),
                "browser_forward_unavailable",
            ),
            (
                Error::ChannelOpenFailure(ChannelOpenFailure::UnknownChannelType),
                "browser_forward_unavailable",
            ),
            (Error::Disconnect, "browser_ssh_disconnected"),
            (Error::SendError, "browser_ssh_disconnected"),
        ] {
            let status = bridge_failure(error) as u8;
            assert_ne!(status, 0);
            assert_eq!(BrowserBridgeFailure::from_status(status).code(), expected);
        }
    }

    #[test]
    fn shell_quote_escapes_single_quotes_and_metacharacters() {
        assert_eq!(shell_quote("/srv/app"), "'/srv/app'");
        assert_eq!(
            shell_quote("/tmp/a'b$(rm -rf /)"),
            "'/tmp/a'\"'\"'b$(rm -rf /)'"
        );
    }

    #[test]
    fn expand_key_path_expands_tilde_from_platform_home() {
        let env_from = |pairs: &[(&str, &str)]| {
            let map: HashMap<String, std::ffi::OsString> = pairs
                .iter()
                .map(|(k, v)| ((*k).to_string(), std::ffi::OsString::from(v)))
                .collect();
            move |key: &str| map.get(key).cloned()
        };

        assert_eq!(
            expand_key_path_with("/abs/id_ed25519", env_from(&[])),
            std::path::PathBuf::from("/abs/id_ed25519")
        );
        assert_eq!(
            expand_key_path_with("relative/id_ed25519", env_from(&[])),
            std::path::PathBuf::from("relative/id_ed25519")
        );
        assert_eq!(
            expand_key_path_with("~/id_ed25519", env_from(&[])),
            std::path::PathBuf::from("~/id_ed25519")
        );
        assert_eq!(
            expand_key_path_with("~\\id_ed25519", env_from(&[])),
            std::path::PathBuf::from("~\\id_ed25519")
        );

        #[cfg(windows)]
        {
            let expected = std::path::PathBuf::from(r"C:\Users\tester").join("id_ed25519");
            assert_eq!(
                expand_key_path_with(
                    "~/id_ed25519",
                    env_from(&[("USERPROFILE", r"C:\Users\tester"), ("HOME", "/home/other")])
                ),
                expected
            );
            assert_eq!(
                expand_key_path_with(
                    "~\\id_ed25519",
                    env_from(&[("USERPROFILE", ""), ("HOME", r"C:\home\tester")])
                ),
                std::path::PathBuf::from(r"C:\home\tester").join("id_ed25519")
            );
            assert_eq!(
                expand_key_path_with(
                    r"%UserProfile%\.ssh\id_ed25519",
                    env_from(&[("USERPROFILE", r"C:\Users\tester")])
                ),
                std::path::PathBuf::from(r"C:\Users\tester").join(r".ssh\id_ed25519")
            );
            // Multi-byte UTF-8 characters spanning byte index 13 must never panic.
            for non_ascii in [
                r"C:\Users\René\.ssh\id_ed25519",
                r"C:\Users\li张\.ssh\id_ed25519",
            ] {
                assert_eq!(
                    expand_key_path_with(
                        non_ascii,
                        env_from(&[("USERPROFILE", r"C:\Users\tester")])
                    ),
                    std::path::PathBuf::from(non_ascii)
                );
            }
        }
        #[cfg(not(windows))]
        {
            let expected = std::path::PathBuf::from("/home/tester").join("id_ed25519");
            assert_eq!(
                expand_key_path_with("~/id_ed25519", env_from(&[("HOME", "/home/tester")])),
                expected
            );
            assert_eq!(
                expand_key_path_with("~\\id_ed25519", env_from(&[("HOME", "/home/tester")])),
                expected
            );
        }
    }

    #[test]
    fn feed_helper_chunk_handles_coalesced_frames_whose_sum_exceeds_single_frame_limit() {
        let pending: PendingMap = Arc::new(Mutex::new(HashMap::new()));
        let (tx1, mut rx1) = oneshot::channel();
        let (tx2, mut rx2) = oneshot::channel();
        pending.lock().unwrap().insert(1, tx1);
        pending.lock().unwrap().insert(2, tx2);

        let payload = "a".repeat(600 * 1024);
        let f1 = format!("{{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":\"{payload}\"}}\n");
        let f2 = format!("{{\"jsonrpc\":\"2.0\",\"id\":2,\"result\":\"{payload}\"}}\n");
        let mut combined = Vec::with_capacity(f1.len() + f2.len());
        combined.extend_from_slice(f1.as_bytes());
        combined.extend_from_slice(f2.as_bytes());
        assert!(combined.len() > MAX_FRAME_BYTES);

        let mut buf = Vec::new();
        assert!(feed_helper_chunk(&mut buf, &combined, &pending).is_ok());
        assert!(buf.is_empty());
        assert_eq!(
            rx1.try_recv().unwrap().unwrap().as_str().unwrap().len(),
            600 * 1024
        );
        assert_eq!(
            rx2.try_recv().unwrap().unwrap().as_str().unwrap().len(),
            600 * 1024
        );
    }
}
