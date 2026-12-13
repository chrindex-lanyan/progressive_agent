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
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use pa_plugin_protocol::{
    MAX_FRAME_BYTES, NOT_READY, RpcError, request as rpc_request,
    workspace::{HostKeyInfo, SshAuthRef, SshTarget},
};
use russh::{
    ChannelMsg, ChannelReadHalf, ChannelWriteHalf, Disconnect,
    client::{self, Handle, Msg},
    keys::{HashAlg, PrivateKeyWithHashAlg, PublicKeyOrCertificate, load_secret_key},
};
use serde_json::Value;
use tokio::{sync::Mutex as AsyncMutex, time::timeout};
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

        if let Err(err) = authenticate(&mut handle, target, op_timeout).await {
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

        let (read_half, write_half) = channel.split();
        Ok(HelperChannel {
            connection: self,
            dead: AtomicBool::new(false),
            io: AsyncMutex::new(HelperIo {
                read_half,
                write_half,
                buffer: Vec::with_capacity(4096),
                next_id: 1,
                poisoned: false,
            }),
        })
    }

    pub async fn disconnect(&self) {
        let _ = self
            .handle
            .disconnect(Disconnect::ByApplication, "", "en")
            .await;
    }
}

struct HelperIo {
    read_half: ChannelReadHalf,
    write_half: ChannelWriteHalf<Msg>,
    buffer: Vec<u8>,
    next_id: u64,
    poisoned: bool,
}

/// Long-lived JSON-RPC 2.0 channel attached to one remote `pa-helper` process.
pub struct HelperChannel {
    connection: SshConnection,
    dead: AtomicBool,
    io: AsyncMutex<HelperIo>,
}

impl HelperChannel {
    pub fn is_dead(&self) -> bool {
        self.dead.load(Ordering::Acquire)
    }

    /// Sends one bounded JSON-RPC 2.0 request to `pa-helper`.
    ///
    /// Stream framing invariant: `io.poisoned` is armed before any bytes are sent
    /// and cleared only after the matching JSON-RPC response line has been read
    /// and parsed. Any timeout cancellation, channel close, oversized frame, or
    /// protocol desync leaves the channel permanently dead so subsequent calls
    /// can never read stale responses out of order.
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
        let outcome = timeout(rpc_timeout, async {
            let mut io = self.io.lock().await;
            if io.poisoned || self.is_dead() {
                return Err(RpcError::new(
                    NOT_READY,
                    "pa-helper channel is closed or desynchronized",
                ));
            }
            let req_id = io.next_id;
            io.next_id = io.next_id.wrapping_add(1).max(1);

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

            // Arm poison flag before touching the stream so cancellation (timeout)
            // or partial I/O permanently fails closed instead of desyncing future IDs.
            io.poisoned = true;
            io.write_half
                .data(encoded.as_slice())
                .await
                .map_err(|err| RpcError::new(NOT_READY, format!("helper write failed: {err}")))?;

            let line = read_helper_line(&mut io).await?;
            let value: Value = serde_json::from_slice(&line)
                .map_err(|_| RpcError::new(NOT_READY, "invalid JSON response from pa-helper"))?;
            let obj = value
                .as_object()
                .ok_or_else(|| RpcError::new(NOT_READY, "non-object response from pa-helper"))?;
            if obj.get("id").and_then(Value::as_u64) != Some(req_id) {
                return Err(RpcError::new(
                    NOT_READY,
                    "mismatched JSON-RPC response id from pa-helper",
                ));
            }
            // Frame boundary verified for this req_id: stream remains synchronized.
            io.poisoned = false;
            if let Some(error) = obj.get("error") {
                let err = serde_json::from_value::<RpcError>(error.clone())
                    .unwrap_or_else(|_| RpcError::new(NOT_READY, "malformed error from pa-helper"));
                return Err(err);
            }
            obj.get("result")
                .cloned()
                .ok_or_else(|| RpcError::new(NOT_READY, "missing result from pa-helper"))
        })
        .await;

        match outcome {
            Ok(Ok(val)) => Ok(val),
            Ok(Err(err)) => {
                // Only mark channel dead if the stream is poisoned (transport/framing failure),
                // NOT when pa-helper returned a clean application-level RPC error.
                if let Ok(io) = self.io.try_lock()
                    && io.poisoned
                {
                    self.dead.store(true, Ordering::Release);
                    drop(io);
                    self.close().await;
                }
                Err(err)
            }
            Err(_) => {
                self.dead.store(true, Ordering::Release);
                self.close().await;
                Err(RpcError::new(
                    NOT_READY,
                    format!("helper RPC '{method}' timed out"),
                ))
            }
        }
    }

    pub async fn close(&self) {
        self.dead.store(true, Ordering::Release);
        if let Ok(mut io) = timeout(Duration::from_secs(2), self.io.lock()).await {
            io.poisoned = true;
            let _ = io.write_half.eof().await;
            let _ = io.write_half.close().await;
        }
        self.connection.disconnect().await;
    }
}

async fn read_helper_line(io: &mut HelperIo) -> Result<Vec<u8>, RpcError> {
    loop {
        if let Some(pos) = io.buffer.iter().position(|&b| b == b'\n') {
            let mut line: Vec<u8> = io.buffer.drain(..=pos).collect();
            while matches!(line.last(), Some(b'\n' | b'\r')) {
                line.pop();
            }
            return Ok(line);
        }
        match io.read_half.wait().await {
            Some(ChannelMsg::Data { data }) => {
                if io.buffer.len().saturating_add(data.len()) > MAX_FRAME_BYTES {
                    return Err(RpcError::new(
                        pa_plugin_protocol::RESPONSE_TOO_LARGE,
                        "pa-helper response exceeds maximum frame size",
                    ));
                }
                io.buffer.extend_from_slice(&data);
            }
            Some(ChannelMsg::ExtendedData { .. }) => {
                // Ignore helper stderr on the RPC frame stream.
            }
            Some(ChannelMsg::ExitStatus { exit_status }) => {
                return Err(RpcError::new(
                    NOT_READY,
                    format!("pa-helper exited unexpectedly (code {exit_status})"),
                ));
            }
            Some(ChannelMsg::Eof | ChannelMsg::Close) | None => {
                return Err(RpcError::new(NOT_READY, "pa-helper channel closed"));
            }
            _ => {}
        }
    }
}

async fn authenticate(
    handle: &mut Handle<StrictClientHandler>,
    target: &SshTarget,
    op_timeout: Duration,
) -> Result<(), SshError> {
    match &target.auth {
        SshAuthRef::KeyFile {
            path,
            passphrase_env,
        } => {
            let passphrase: Option<Zeroizing<String>> = match passphrase_env {
                Some(env_name) => {
                    let val = std::env::var(env_name).map_err(|_| {
                        SshError::AuthFailed(format!(
                            "passphrase environment variable '{env_name}' is not set"
                        ))
                    })?;
                    Some(Zeroizing::new(val))
                }
                None => None,
            };
            let key_pair = load_secret_key(path, passphrase.as_deref().map(String::as_str))
                .map_err(|_| {
                    SshError::AuthFailed("failed to load or decrypt SSH private key file".into())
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
            let password = Zeroizing::new(std::env::var(env).map_err(|_| {
                SshError::AuthFailed(format!("password environment variable '{env}' is not set"))
            })?);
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
    fn shell_quote_escapes_single_quotes_and_metacharacters() {
        assert_eq!(shell_quote("/srv/app"), "'/srv/app'");
        assert_eq!(
            shell_quote("/tmp/a'b$(rm -rf /)"),
            "'/tmp/a'\"'\"'b$(rm -rf /)'"
        );
    }
}
