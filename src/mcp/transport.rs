//! Minimal MCP JSON-RPC 2.0 client over `stdio` and `http` (Streamable HTTP
//! with transparent fallback to legacy HTTP+SSE).
//!
//! Uses only existing workspace crates (`tokio`, `reqwest`, `futures-util`,
//! `serde_json`) and enforces strict byte, page, and timeout bounds.
use super::settings::{McpServerConfig, McpTransportKind};
use crate::network::{NetworkProxy, RoutedHttp};
use futures_util::StreamExt;
use reqwest::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use thiserror::Error;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use url::Url;

const PROTOCOL_VERSION: &str = "2025-03-26";
const MAX_LINE_BYTES: usize = 8 * 1024 * 1024;
const MAX_HTTP_BODY_BYTES: usize = 8 * 1024 * 1024;
const MAX_STDERR_TAIL_BYTES: usize = 4 * 1024;
const MAX_TOOLS_PAGES: usize = 16;
const MAX_TOOLS_PER_SERVER: usize = 256;
pub const MAX_MCP_TOOL_OUTPUT_BYTES: usize = 64 * 1024;

#[derive(Debug, Error)]
pub enum McpTransportError {
    #[error("invalid MCP server configuration: {0}")]
    InvalidConfig(String),
    #[error("failed to start MCP process: {0}")]
    SpawnFailed(String),
    #[error("MCP I/O error: {0}")]
    Io(String),
    #[error("MCP HTTP error{}: {message}", status.map(|s| format!(" ({s})")).unwrap_or_default())]
    Http {
        status: Option<u16>,
        message: String,
    },
    #[error("MCP protocol error: {0}")]
    Protocol(String),
    #[error("MCP server error ({code}): {message}")]
    Rpc { code: i64, message: String },
    #[error("MCP request timed out")]
    Timeout,
    #[error("MCP request cancelled")]
    Cancelled,
    #[error("MCP connection closed: {0}")]
    Closed(String),
}

#[derive(Clone, Debug)]
pub struct McpToolInfo {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
    pub read_only: bool,
}

#[derive(Clone, Debug)]
pub struct McpInitializeInfo {
    pub protocol_version: String,
    pub server_name: Option<String>,
    pub server_version: Option<String>,
}

#[derive(Clone, Debug)]
pub struct McpCallImage {
    pub media_type: &'static str,
    pub bytes: Vec<u8>,
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Debug)]
pub struct McpCallResult {
    pub content_text: String,
    pub is_error: bool,
    pub truncated: bool,
    pub content_items: usize,
    pub images: Vec<McpCallImage>,
}

type PendingMap = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value, McpTransportError>>>>>;

pub struct McpClient {
    transport: Transport,
    next_id: AtomicU64,
    default_timeout: Duration,
}

enum Transport {
    Stdio(StdioTransport),
    Http(HttpTransport),
}

struct PendingGuard {
    map: PendingMap,
    id: u64,
}

impl Drop for PendingGuard {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.map.lock() {
            guard.remove(&self.id);
        }
    }
}

struct AbortOnDrop(Option<JoinHandle<()>>);

impl AbortOnDrop {
    fn new(handle: JoinHandle<()>) -> Self {
        Self(Some(handle))
    }

    fn disarm(mut self) -> JoinHandle<()> {
        // Only called once while `self.0` is guaranteed `Some`.
        if let Some(handle) = self.0.take() {
            handle
        } else {
            tokio::spawn(async {})
        }
    }
}

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            handle.abort();
        }
    }
}

struct StdioTransport {
    stdin: Arc<tokio::sync::Mutex<ChildStdin>>,
    pending: PendingMap,
    closed: Arc<AtomicBool>,
    stderr_tail: Arc<Mutex<String>>,
    child: tokio::sync::Mutex<Option<Child>>,
    #[cfg(windows)]
    _job: Option<crate::platform::WindowsJob>,
    stdout_task: JoinHandle<()>,
    stderr_task: JoinHandle<()>,
}

impl Drop for StdioTransport {
    fn drop(&mut self) {
        self.stdout_task.abort();
        self.stderr_task.abort();
    }
}

struct LegacySseState {
    post_url: Url,
    pending: PendingMap,
    closed: Arc<AtomicBool>,
    task: JoinHandle<()>,
}

impl Drop for LegacySseState {
    fn drop(&mut self) {
        self.task.abort();
        let empty = Arc::new(Mutex::new(String::new()));
        mark_closed_and_fail_pending(&self.closed, &self.pending, "client shutdown", &empty);
    }
}

struct HttpTransport {
    client: Arc<RoutedHttp>,
    url: Url,
    base_headers: HeaderMap,
    session_id: tokio::sync::Mutex<Option<String>>,
    protocol_version: tokio::sync::Mutex<String>,
    legacy_sse: tokio::sync::Mutex<Option<LegacySseState>>,
}

impl McpClient {
    pub async fn connect(
        config: &McpServerConfig,
        inline_bearer_override: Option<String>,
        cancel: CancellationToken,
    ) -> Result<(Self, McpInitializeInfo, Vec<McpToolInfo>), McpTransportError> {
        Self::connect_via(
            config,
            inline_bearer_override,
            cancel,
            &NetworkProxy::default(),
        )
        .await
    }

    pub(super) async fn connect_via(
        config: &McpServerConfig,
        inline_bearer_override: Option<String>,
        cancel: CancellationToken,
        network: &NetworkProxy,
    ) -> Result<(Self, McpInitializeInfo, Vec<McpToolInfo>), McpTransportError> {
        let timeout = config.effective_timeout();
        let transport = match config.resolved_transport() {
            McpTransportKind::Stdio => Transport::Stdio(StdioTransport::spawn(config)?),
            McpTransportKind::Http => {
                Transport::Http(HttpTransport::new(config, inline_bearer_override, network)?)
            }
        };
        let client = Self {
            transport,
            next_id: AtomicU64::new(1),
            default_timeout: timeout,
        };
        let init = match client.initialize(timeout, cancel.clone()).await {
            Ok(info) => info,
            Err(err) => {
                client.close().await;
                return Err(err);
            }
        };
        let tools = match client.list_tools(timeout, cancel).await {
            Ok(list) => list,
            Err(err) => {
                client.close().await;
                return Err(err);
            }
        };
        Ok((client, init, tools))
    }

    pub async fn initialize(
        &self,
        timeout: Duration,
        cancel: CancellationToken,
    ) -> Result<McpInitializeInfo, McpTransportError> {
        let params = json!({
            "protocolVersion": PROTOCOL_VERSION,
            "capabilities": {},
            "clientInfo": {
                "name": "progressive-agent",
                "version": pa_plugin_protocol::APP_VERSION,
            }
        });
        let result = self
            .request("initialize", params, timeout, cancel.clone())
            .await?;
        let protocol_version = result
            .get("protocolVersion")
            .and_then(Value::as_str)
            .unwrap_or(PROTOCOL_VERSION)
            .to_owned();
        let server_name = result
            .get("serverInfo")
            .and_then(|i| i.get("name"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        let server_version = result
            .get("serverInfo")
            .and_then(|i| i.get("version"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        if let Transport::Http(http) = &self.transport {
            *http.protocol_version.lock().await = protocol_version.clone();
        }
        // Best-effort standard MCP initialized notification.
        let _ = self
            .notify("notifications/initialized", json!({}), timeout, cancel)
            .await;
        Ok(McpInitializeInfo {
            protocol_version,
            server_name,
            server_version,
        })
    }

    pub async fn list_tools(
        &self,
        timeout: Duration,
        cancel: CancellationToken,
    ) -> Result<Vec<McpToolInfo>, McpTransportError> {
        let mut tools = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..MAX_TOOLS_PAGES {
            let params = match &cursor {
                Some(c) => json!({ "cursor": c }),
                None => json!({}),
            };
            let result = self
                .request("tools/list", params, timeout, cancel.clone())
                .await?;
            let page = result
                .get("tools")
                .and_then(Value::as_array)
                .ok_or_else(|| {
                    McpTransportError::Protocol("tools/list response missing 'tools' array".into())
                })?;
            for item in page {
                if tools.len() >= MAX_TOOLS_PER_SERVER {
                    break;
                }
                let Some(name) = item
                    .get("name")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                else {
                    continue;
                };
                let description = item
                    .get("description")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_owned();
                let input_schema = normalize_input_schema(item.get("inputSchema"));
                let read_only = item
                    .get("annotations")
                    .and_then(|a| a.get("readOnlyHint"))
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                tools.push(McpToolInfo {
                    name: name.to_owned(),
                    description,
                    input_schema,
                    read_only,
                });
            }
            if tools.len() >= MAX_TOOLS_PER_SERVER {
                break;
            }
            cursor = result
                .get("nextCursor")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            if cursor.is_none() {
                break;
            }
        }
        Ok(tools)
    }

    pub async fn call_tool(
        &self,
        tool_name: &str,
        arguments: Value,
        cancel: CancellationToken,
    ) -> Result<McpCallResult, McpTransportError> {
        let params = json!({
            "name": tool_name,
            "arguments": arguments,
        });
        let result = self
            .request("tools/call", params, self.default_timeout, cancel)
            .await?;
        Ok(extract_call_result(&result))
    }

    pub async fn close(&self) {
        match &self.transport {
            Transport::Stdio(stdio) => stdio.close().await,
            Transport::Http(http) => http.close().await,
        }
    }

    async fn request(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
        cancel: CancellationToken,
    ) -> Result<Value, McpTransportError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let payload = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        let fut = async {
            match &self.transport {
                Transport::Stdio(stdio) => stdio.request(id, payload).await,
                Transport::Http(http) => http.request(id, method, payload, timeout).await,
            }
        };
        tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(McpTransportError::Cancelled),
            res = tokio::time::timeout(timeout, fut) => match res {
                Ok(inner) => inner,
                Err(_) => Err(McpTransportError::Timeout),
            }
        }
    }

    async fn notify(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
        cancel: CancellationToken,
    ) -> Result<(), McpTransportError> {
        let payload = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        });
        let fut = async {
            match &self.transport {
                Transport::Stdio(stdio) => stdio.notify(payload).await,
                Transport::Http(http) => http.notify(payload).await,
            }
        };
        tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(McpTransportError::Cancelled),
            res = tokio::time::timeout(timeout, fut) => match res {
                Ok(inner) => inner,
                Err(_) => Err(McpTransportError::Timeout),
            }
        }
    }
}

impl StdioTransport {
    fn spawn(config: &McpServerConfig) -> Result<Self, McpTransportError> {
        let cmd_str = config
            .command
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| McpTransportError::InvalidConfig("missing stdio command".into()))?;
        let mut cmd = Command::new(cmd_str);
        cmd.args(&config.args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        crate::platform::configure_no_window_tokio(&mut cmd);
        if let Some(cwd) = config.cwd.as_deref().filter(|s| !s.trim().is_empty()) {
            cmd.current_dir(cwd.trim());
        }
        for (k, v) in &config.env {
            cmd.env(k, v);
        }
        let mut child = cmd
            .spawn()
            .map_err(|err| McpTransportError::SpawnFailed(format!("{cmd_str}: {err}")))?;
        #[cfg(windows)]
        let _job = crate::platform::WindowsJob::attach_tokio_child(
            &child,
            &format!("mcp server '{cmd_str}'"),
        );
        let stdin = child.stdin.take().ok_or_else(|| {
            McpTransportError::SpawnFailed("failed to capture child stdin".into())
        })?;
        let stdout = child.stdout.take().ok_or_else(|| {
            McpTransportError::SpawnFailed("failed to capture child stdout".into())
        })?;
        let stderr = child.stderr.take().ok_or_else(|| {
            McpTransportError::SpawnFailed("failed to capture child stderr".into())
        })?;

        let stdin = Arc::new(tokio::sync::Mutex::new(stdin));
        let pending: PendingMap = Arc::new(Mutex::new(HashMap::new()));
        let closed = Arc::new(AtomicBool::new(false));
        let stderr_tail = Arc::new(Mutex::new(String::new()));

        let stderr_tail_bg = Arc::clone(&stderr_tail);
        let stderr_task = tokio::spawn(async move {
            let mut reader = BufReader::new(stderr);
            let mut line = Vec::new();
            // Drain oversized stderr lines without closing the pipe (avoids child SIGPIPE).
            while read_clamped_line(&mut reader, &mut line, 16 * 1024)
                .await
                .unwrap_or(false)
            {
                let text = String::from_utf8_lossy(&line);
                let mut guard = match stderr_tail_bg.lock() {
                    Ok(g) => g,
                    Err(poisoned) => poisoned.into_inner(),
                };
                if !guard.is_empty() {
                    guard.push('\n');
                }
                guard.push_str(text.trim_end());
                if guard.len() > MAX_STDERR_TAIL_BYTES {
                    let drop_from = guard.len() - MAX_STDERR_TAIL_BYTES;
                    let boundary = ceil_char_boundary(&guard, drop_from);
                    guard.drain(..boundary);
                }
            }
        });

        let pending_bg = Arc::clone(&pending);
        let closed_bg = Arc::clone(&closed);
        let stdin_bg = Arc::clone(&stdin);
        let stderr_tail_for_stdout = Arc::clone(&stderr_tail);
        let stdout_task = tokio::spawn(async move {
            let mut reader = BufReader::new(stdout);
            let mut line = Vec::new();
            let mut reason = "stdio stream closed".to_owned();
            loop {
                match read_bounded_line(&mut reader, &mut line, MAX_LINE_BYTES).await {
                    Ok(true) => {
                        let trimmed = trim_ascii_whitespace(&line);
                        if trimmed.is_empty() {
                            continue;
                        }
                        let Ok(msg) = serde_json::from_slice::<Value>(trimmed) else {
                            // Ignore stray non-JSON stdout banner lines cleanly.
                            continue;
                        };
                        // Handle server-to-client requests so compliant servers do not stall.
                        if let Some(resp) = server_request_reply(&msg) {
                            let _ = write_json_line(&stdin_bg, &resp).await;
                            continue;
                        }
                        if msg.get("method").is_none()
                            && let Some(id) = msg.get("id").and_then(Value::as_u64)
                        {
                            let tx = pending_bg.lock().ok().and_then(|mut map| map.remove(&id));
                            if let Some(tx) = tx {
                                let _ = tx.send(extract_jsonrpc_result(msg));
                            }
                        }
                    }
                    Ok(false) => break,
                    Err(err) => {
                        reason = format!("stdout read error: {err}");
                        break;
                    }
                }
            }
            mark_closed_and_fail_pending(&closed_bg, &pending_bg, &reason, &stderr_tail_for_stdout);
        });

        Ok(Self {
            stdin,
            pending,
            closed,
            stderr_tail,
            child: tokio::sync::Mutex::new(Some(child)),
            #[cfg(windows)]
            _job,
            stdout_task,
            stderr_task,
        })
    }

    async fn request(&self, id: u64, payload: Value) -> Result<Value, McpTransportError> {
        let (tx, rx) = oneshot::channel();
        {
            let mut guard = self
                .pending
                .lock()
                .map_err(|_| McpTransportError::Io("pending map poisoned".into()))?;
            if self.closed.load(Ordering::Acquire) {
                let tail = self
                    .stderr_tail
                    .lock()
                    .map(|s| s.clone())
                    .unwrap_or_default();
                let msg = if tail.is_empty() {
                    "stdio transport closed".to_owned()
                } else {
                    format!("stdio transport closed (stderr: {tail})")
                };
                return Err(McpTransportError::Closed(msg));
            }
            guard.insert(id, tx);
        }
        let _pending_guard = PendingGuard {
            map: Arc::clone(&self.pending),
            id,
        };
        write_json_line(&self.stdin, &payload).await?;
        match rx.await {
            Ok(res) => res,
            Err(_) => {
                let tail = self
                    .stderr_tail
                    .lock()
                    .map(|s| s.clone())
                    .unwrap_or_default();
                let msg = if tail.is_empty() {
                    "process exited unexpectedly".to_owned()
                } else {
                    format!("process exited: {tail}")
                };
                Err(McpTransportError::Closed(msg))
            }
        }
    }

    async fn notify(&self, payload: Value) -> Result<(), McpTransportError> {
        write_json_line(&self.stdin, &payload).await
    }

    async fn close(&self) {
        self.stdout_task.abort();
        self.stderr_task.abort();
        mark_closed_and_fail_pending(
            &self.closed,
            &self.pending,
            "client shutdown",
            &self.stderr_tail,
        );
        if let Some(mut child) = self.child.lock().await.take() {
            let _ = child.kill().await;
            let _ = child.wait().await;
        }
    }
}

impl HttpTransport {
    fn new(
        config: &McpServerConfig,
        inline_bearer_override: Option<String>,
        network: &NetworkProxy,
    ) -> Result<Self, McpTransportError> {
        let raw_url = config
            .url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| McpTransportError::InvalidConfig("missing http url".into()))?;
        let url = Url::parse(raw_url)
            .map_err(|err| McpTransportError::InvalidConfig(format!("invalid url: {err}")))?;
        let mut base_headers = HeaderMap::new();
        for (name, val) in &config.headers {
            let hname = HeaderName::from_bytes(name.as_bytes()).map_err(|_| {
                McpTransportError::InvalidConfig(format!("invalid header name '{name}'"))
            })?;
            let hval = HeaderValue::from_str(val).map_err(|_| {
                McpTransportError::InvalidConfig(format!("invalid header value for '{name}'"))
            })?;
            base_headers.insert(hname, hval);
        }
        let token = match inline_bearer_override {
            Some(secret) => Some(secret),
            None => config
                .resolve_bearer_token()
                .map_err(McpTransportError::InvalidConfig)?,
        };
        if let Some(secret) = token
            && !base_headers.contains_key(AUTHORIZATION)
        {
            let hval = HeaderValue::from_str(&format!("Bearer {secret}")).map_err(|_| {
                McpTransportError::InvalidConfig(
                    "bearer token cannot be formatted as HTTP header".into(),
                )
            })?;
            base_headers.insert(AUTHORIZATION, hval);
        }
        let client = RoutedHttp::new(network.route(&url, None), || {
            reqwest::Client::builder().connect_timeout(Duration::from_secs(10))
        })
        .map_err(Self::client_error)?;
        Ok(Self {
            client,
            url,
            base_headers,
            session_id: tokio::sync::Mutex::new(None),
            protocol_version: tokio::sync::Mutex::new(PROTOCOL_VERSION.to_owned()),
            legacy_sse: tokio::sync::Mutex::new(None),
        })
    }

    fn client_error(_: reqwest::Error) -> McpTransportError {
        McpTransportError::InvalidConfig("could not build MCP HTTP client".into())
    }

    fn post_headers(&self) -> HeaderMap {
        let mut headers = self.base_headers.clone();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        headers.insert(
            ACCEPT,
            HeaderValue::from_static("application/json, text/event-stream"),
        );
        headers
    }

    async fn build_post(
        &self,
        url: &Url,
        payload: &Value,
    ) -> Result<reqwest::RequestBuilder, McpTransportError> {
        let mut headers = self.post_headers();
        let ver = self.protocol_version.lock().await.clone();
        if let Ok(hv) = HeaderValue::from_str(&ver) {
            headers.insert(HeaderName::from_static("mcp-protocol-version"), hv);
        }
        if let Some(sid) = self.session_id.lock().await.as_deref()
            && let Ok(hv) = HeaderValue::from_str(sid)
        {
            headers.insert(HeaderName::from_static("mcp-session-id"), hv);
        }
        Ok(self
            .client
            .client()
            .map_err(Self::client_error)?
            .post(url.clone())
            .headers(headers)
            .json(payload))
    }

    async fn request(
        &self,
        id: u64,
        method: &str,
        payload: Value,
        timeout: Duration,
    ) -> Result<Value, McpTransportError> {
        if self.legacy_sse.lock().await.is_some() {
            return self.legacy_sse_request(id, payload).await;
        }
        let resp = self
            .build_post(&self.url, &payload)
            .await?
            .send()
            .await
            .map_err(|err| McpTransportError::Http {
                status: err.status().map(|s| s.as_u16()),
                message: err.to_string(),
            })?;

        let status = resp.status();
        // Transparent fallback to legacy 2024-11-05 HTTP+SSE when server rejects POST initialize
        // with 400, 404, or 405 (MCP 2025-03-26 backwards-compatibility guidance).
        if method == "initialize"
            && matches!(
                status,
                reqwest::StatusCode::BAD_REQUEST
                    | reqwest::StatusCode::NOT_FOUND
                    | reqwest::StatusCode::METHOD_NOT_ALLOWED
            )
        {
            self.start_legacy_sse(timeout).await?;
            return self.legacy_sse_request(id, payload).await;
        }

        if let Some(sid) = resp
            .headers()
            .get("mcp-session-id")
            .and_then(|v| v.to_str().ok())
            .filter(|s| !s.is_empty())
        {
            *self.session_id.lock().await = Some(sid.to_owned());
        }

        if status == reqwest::StatusCode::NOT_FOUND && self.session_id.lock().await.is_some() {
            *self.session_id.lock().await = None;
            return Err(McpTransportError::Closed(
                "MCP HTTP session expired (404)".into(),
            ));
        }

        if !status.is_success() {
            let body = read_bounded_bytes(resp, 512).await.unwrap_or_default();
            let snippet = String::from_utf8_lossy(&body).trim().to_owned();
            return Err(McpTransportError::Http {
                status: Some(status.as_u16()),
                message: if snippet.is_empty() {
                    status
                        .canonical_reason()
                        .unwrap_or("request failed")
                        .to_owned()
                } else {
                    snippet
                },
            });
        }

        let is_sse = resp
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|ct| ct.to_ascii_lowercase().contains("text/event-stream"));
        if is_sse {
            read_sse_jsonrpc_response(self, resp, id).await
        } else {
            let bytes = read_bounded_bytes(resp, MAX_HTTP_BODY_BYTES).await?;
            let msg: Value = serde_json::from_slice(&bytes).map_err(|err| {
                McpTransportError::Protocol(format!("invalid JSON-RPC response body: {err}"))
            })?;
            if msg.get("id").and_then(Value::as_u64) != Some(id) {
                return Err(McpTransportError::Protocol(
                    "JSON-RPC response ID does not match the request".into(),
                ));
            }
            extract_jsonrpc_result(msg)
        }
    }

    async fn notify(&self, payload: Value) -> Result<(), McpTransportError> {
        let target_url = if let Some(legacy) = self.legacy_sse.lock().await.as_ref() {
            legacy.post_url.clone()
        } else {
            self.url.clone()
        };
        let resp = self
            .build_post(&target_url, &payload)
            .await?
            .send()
            .await
            .map_err(|err| McpTransportError::Http {
                status: err.status().map(|s| s.as_u16()),
                message: err.to_string(),
            })?;
        if resp.status().is_success() {
            Ok(())
        } else {
            Err(McpTransportError::Http {
                status: Some(resp.status().as_u16()),
                message: "notification rejected".to_owned(),
            })
        }
    }

    async fn start_legacy_sse(&self, timeout: Duration) -> Result<(), McpTransportError> {
        let mut headers = self.base_headers.clone();
        headers.insert(ACCEPT, HeaderValue::from_static("text/event-stream"));
        let resp = self
            .client
            .client()
            .map_err(Self::client_error)?
            .get(self.url.clone())
            .headers(headers)
            .send()
            .await
            .map_err(|err| McpTransportError::Http {
                status: err.status().map(|s| s.as_u16()),
                message: format!("SSE connect failed: {err}"),
            })?;
        if !resp.status().is_success() {
            return Err(McpTransportError::Http {
                status: Some(resp.status().as_u16()),
                message: "SSE endpoint rejected GET".to_owned(),
            });
        }
        let is_sse = resp
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|ct| ct.to_ascii_lowercase().contains("text/event-stream"));
        if !is_sse {
            return Err(McpTransportError::Protocol(
                "SSE endpoint did not return text/event-stream".into(),
            ));
        }
        let pending: PendingMap = Arc::new(Mutex::new(HashMap::new()));
        let closed = Arc::new(AtomicBool::new(false));
        let pending_bg = Arc::clone(&pending);
        let closed_bg = Arc::clone(&closed);
        let base_url = self.url.clone();
        let client = self.client.clone();
        let post_headers = self.post_headers();
        let (endpoint_tx, endpoint_rx) = oneshot::channel::<Result<Url, McpTransportError>>();
        let task_guard = AbortOnDrop::new(tokio::spawn(async move {
            let mut endpoint_tx = Some(endpoint_tx);
            let mut post_url = None;
            let mut stream = resp.bytes_stream();
            let mut parser = SseParser::default();
            let mut close_reason = "SSE stream closed".to_owned();
            while let Some(chunk) = stream.next().await {
                let Ok(bytes) = chunk else {
                    break;
                };
                let events = match parser.push(&bytes) {
                    Ok(events) => events,
                    Err(err) => {
                        close_reason = err.to_string();
                        break;
                    }
                };
                for event in events {
                    if event.event.as_deref() == Some("endpoint") {
                        let resolved = base_url
                            .join(event.data.trim())
                            .map_err(|err| {
                                McpTransportError::Protocol(format!(
                                    "invalid SSE endpoint URL: {err}"
                                ))
                            })
                            .and_then(|url| {
                                if is_same_origin(&base_url, &url) {
                                    Ok(url)
                                } else {
                                    Err(McpTransportError::Protocol(
                                        "SSE endpoint URL must be same-origin".into(),
                                    ))
                                }
                            });
                        if let Some(tx) = endpoint_tx.take() {
                            post_url = resolved.as_ref().ok().cloned();
                            let _ = tx.send(resolved);
                        }
                    } else if matches!(event.event.as_deref(), None | Some("message"))
                        && let Ok(msg) = serde_json::from_str::<Value>(&event.data)
                    {
                        if let (Some(url), Some(reply)) = (&post_url, server_request_reply(&msg))
                            && let Ok(client) = client.client()
                        {
                            let _ = client
                                .post(url.clone())
                                .headers(post_headers.clone())
                                .json(&reply)
                                .timeout(timeout)
                                .send()
                                .await;
                        } else if msg.get("method").is_none()
                            && let Some(id) = msg.get("id").and_then(Value::as_u64)
                        {
                            let tx = pending_bg.lock().ok().and_then(|mut m| m.remove(&id));
                            if let Some(tx) = tx {
                                let _ = tx.send(extract_jsonrpc_result(msg));
                            }
                        }
                    }
                }
            }
            if let Some(tx) = endpoint_tx.take() {
                let _ = tx.send(Err(McpTransportError::Closed(
                    "SSE stream closed before endpoint event".into(),
                )));
            }
            let empty = Arc::new(Mutex::new(String::new()));
            mark_closed_and_fail_pending(&closed_bg, &pending_bg, &close_reason, &empty);
        }));

        let post_url = endpoint_rx
            .await
            .map_err(|_| McpTransportError::Closed("SSE reader terminated".into()))??;
        *self.legacy_sse.lock().await = Some(LegacySseState {
            post_url,
            pending,
            closed,
            task: task_guard.disarm(),
        });
        Ok(())
    }

    async fn legacy_sse_request(
        &self,
        id: u64,
        payload: Value,
    ) -> Result<Value, McpTransportError> {
        let (post_url, pending, closed) = {
            let guard = self.legacy_sse.lock().await;
            let state = guard
                .as_ref()
                .ok_or_else(|| McpTransportError::Closed("SSE session not active".into()))?;
            (
                state.post_url.clone(),
                Arc::clone(&state.pending),
                Arc::clone(&state.closed),
            )
        };
        let (tx, rx) = oneshot::channel();
        {
            let mut guard = pending
                .lock()
                .map_err(|_| McpTransportError::Io("pending map poisoned".into()))?;
            if closed.load(Ordering::Acquire) {
                return Err(McpTransportError::Closed("SSE stream closed".into()));
            }
            guard.insert(id, tx);
        }
        let _pending_guard = PendingGuard {
            map: Arc::clone(&pending),
            id,
        };
        let resp = self
            .build_post(&post_url, &payload)
            .await?
            .send()
            .await
            .map_err(|err| McpTransportError::Http {
                status: err.status().map(|s| s.as_u16()),
                message: err.to_string(),
            })?;
        if !resp.status().is_success() {
            return Err(McpTransportError::Http {
                status: Some(resp.status().as_u16()),
                message: "SSE message POST failed".to_owned(),
            });
        }
        // Some hybrid servers reply inline JSON directly on POST instead of via SSE.
        if resp
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|ct| ct.to_ascii_lowercase().contains("application/json"))
            && let Ok(bytes) = read_bounded_bytes(resp, MAX_HTTP_BODY_BYTES).await
            && !bytes.is_empty()
            && let Ok(msg) = serde_json::from_slice::<Value>(&bytes)
            && msg.get("method").is_none()
            && msg.get("id").and_then(Value::as_u64) == Some(id)
        {
            return extract_jsonrpc_result(msg);
        }
        rx.await.map_err(|_| {
            McpTransportError::Closed("SSE stream closed while awaiting reply".into())
        })?
    }

    async fn close(&self) {
        if let Some(legacy) = self.legacy_sse.lock().await.take() {
            legacy.task.abort();
            let empty = Arc::new(Mutex::new(String::new()));
            mark_closed_and_fail_pending(
                &legacy.closed,
                &legacy.pending,
                "client shutdown",
                &empty,
            );
        }
        if let Some(sid) = self.session_id.lock().await.take()
            && let Ok(client) = self.client.client()
        {
            let mut headers = self.base_headers.clone();
            if let Ok(hv) = HeaderValue::from_str(&sid) {
                headers.insert(HeaderName::from_static("mcp-session-id"), hv);
            }
            let _ = tokio::time::timeout(
                Duration::from_secs(2),
                client.delete(self.url.clone()).headers(headers).send(),
            )
            .await;
        }
    }
}

#[derive(Default)]
struct SseEvent {
    event: Option<String>,
    data: String,
}

fn is_same_origin(base: &Url, candidate: &Url) -> bool {
    base.scheme() == candidate.scheme()
        && base.host_str() == candidate.host_str()
        && base.port_or_known_default() == candidate.port_or_known_default()
}

#[derive(Default)]
struct SseParser {
    buf: Vec<u8>,
    cur_event: Option<String>,
    cur_data: Vec<String>,
    cur_data_bytes: usize,
}

impl SseParser {
    fn push(&mut self, bytes: &[u8]) -> Result<Vec<SseEvent>, McpTransportError> {
        if self.buf.len().saturating_add(bytes.len()) > MAX_HTTP_BODY_BYTES {
            return Err(McpTransportError::Protocol(
                "SSE frame exceeded 8 MiB limit".into(),
            ));
        }
        self.buf.extend_from_slice(bytes);
        let mut out = Vec::new();
        while let Some(pos) = self.buf.iter().position(|&b| b == b'\n') {
            let mut raw_line: Vec<u8> = self.buf.drain(..=pos).collect();
            raw_line.pop(); // remove '\n'
            if raw_line.last() == Some(&b'\r') {
                raw_line.pop();
            }
            let line = String::from_utf8_lossy(&raw_line);
            if line.is_empty() {
                if !self.cur_data.is_empty() {
                    out.push(SseEvent {
                        event: self.cur_event.take(),
                        data: self.cur_data.join("\n"),
                    });
                    self.cur_data.clear();
                    self.cur_data_bytes = 0;
                } else {
                    self.cur_event = None;
                }
            } else if line.starts_with(':') {
                continue;
            } else if let Some(rest) = line.strip_prefix("event:") {
                self.cur_event = Some(rest.trim().to_owned());
            } else if let Some(rest) = line.strip_prefix("data:") {
                let piece = rest.strip_prefix(' ').unwrap_or(rest);
                self.cur_data_bytes = self.cur_data_bytes.saturating_add(piece.len() + 1);
                if self.cur_data_bytes > MAX_HTTP_BODY_BYTES {
                    return Err(McpTransportError::Protocol(
                        "SSE event data exceeded 8 MiB limit".into(),
                    ));
                }
                self.cur_data.push(piece.to_owned());
            }
        }
        Ok(out)
    }
}

async fn read_sse_jsonrpc_response(
    http: &HttpTransport,
    resp: reqwest::Response,
    expected_id: u64,
) -> Result<Value, McpTransportError> {
    let mut stream = resp.bytes_stream();
    let mut parser = SseParser::default();
    let mut total = 0usize;
    while let Some(chunk) = stream.next().await {
        let bytes = chunk.map_err(|err| McpTransportError::Http {
            status: None,
            message: format!("SSE stream read failed: {err}"),
        })?;
        total = total.saturating_add(bytes.len());
        if total > MAX_HTTP_BODY_BYTES {
            return Err(McpTransportError::Protocol(
                "SSE response exceeded 8 MiB limit".into(),
            ));
        }
        for event in parser.push(&bytes)? {
            let Ok(msg) = serde_json::from_str::<Value>(&event.data) else {
                continue;
            };
            if let Some(reply) = server_request_reply(&msg) {
                // A ping can share the outstanding call's ID. Its reply is a
                // separate POST and must not consume that call's result.
                let _ = http.notify(reply).await;
            } else if msg.get("method").is_none()
                && msg.get("id").and_then(Value::as_u64) == Some(expected_id)
            {
                return extract_jsonrpc_result(msg);
            }
        }
    }
    Err(McpTransportError::Protocol(
        "SSE stream ended without matching JSON-RPC response".into(),
    ))
}

async fn read_bounded_bytes(
    resp: reqwest::Response,
    limit: usize,
) -> Result<Vec<u8>, McpTransportError> {
    let mut stream = resp.bytes_stream();
    let mut out = Vec::new();
    while let Some(chunk) = stream.next().await {
        let bytes = chunk.map_err(|err| McpTransportError::Http {
            status: None,
            message: err.to_string(),
        })?;
        if out.len().saturating_add(bytes.len()) > limit {
            return Err(McpTransportError::Protocol(format!(
                "HTTP response exceeded {limit} byte limit"
            )));
        }
        out.extend_from_slice(&bytes);
    }
    Ok(out)
}

async fn read_bounded_line<R: tokio::io::AsyncBufRead + Unpin>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    limit: usize,
) -> std::io::Result<bool> {
    buf.clear();
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            return Ok(!buf.is_empty());
        }
        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            let take = pos;
            if buf.len().saturating_add(take) > limit {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "MCP line exceeded maximum size",
                ));
            }
            buf.extend_from_slice(&available[..take]);
            reader.consume(pos + 1);
            if buf.last() == Some(&b'\r') {
                buf.pop();
            }
            return Ok(true);
        }
        let len = available.len();
        if buf.len().saturating_add(len) > limit {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "MCP line exceeded maximum size",
            ));
        }
        buf.extend_from_slice(available);
        reader.consume(len);
    }
}

async fn read_clamped_line<R: tokio::io::AsyncBufRead + Unpin>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    limit: usize,
) -> std::io::Result<bool> {
    buf.clear();
    let mut saw_any = false;
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            return Ok(saw_any);
        }
        saw_any = true;
        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            let keep = limit.saturating_sub(buf.len()).min(pos);
            if keep > 0 {
                buf.extend_from_slice(&available[..keep]);
            }
            reader.consume(pos + 1);
            if buf.last() == Some(&b'\r') {
                buf.pop();
            }
            return Ok(true);
        }
        let len = available.len();
        let keep = limit.saturating_sub(buf.len()).min(len);
        if keep > 0 {
            buf.extend_from_slice(&available[..keep]);
        }
        reader.consume(len);
    }
}

async fn write_json_line(
    stdin: &Arc<tokio::sync::Mutex<ChildStdin>>,
    payload: &Value,
) -> Result<(), McpTransportError> {
    let mut bytes = serde_json::to_vec(payload)
        .map_err(|err| McpTransportError::Protocol(format!("encode JSON-RPC: {err}")))?;
    bytes.push(b'\n');
    let mut guard = stdin.lock().await;
    guard
        .write_all(&bytes)
        .await
        .map_err(|err| McpTransportError::Closed(format!("stdin write failed: {err}")))?;
    guard
        .flush()
        .await
        .map_err(|err| McpTransportError::Closed(format!("stdin flush failed: {err}")))?;
    Ok(())
}

fn mark_closed_and_fail_pending(
    closed: &Arc<AtomicBool>,
    pending: &PendingMap,
    reason: &str,
    stderr_tail: &Arc<Mutex<String>>,
) {
    let tail = stderr_tail.lock().map(|s| s.clone()).unwrap_or_default();
    let msg = if tail.is_empty() {
        reason.to_owned()
    } else {
        format!("{reason} (stderr: {tail})")
    };
    if let Ok(mut guard) = pending.lock() {
        closed.store(true, Ordering::Release);
        for (_, tx) in guard.drain() {
            let _ = tx.send(Err(McpTransportError::Closed(msg.clone())));
        }
    } else {
        closed.store(true, Ordering::Release);
    }
}

fn server_request_reply(msg: &Value) -> Option<Value> {
    let id = msg.get("id")?;
    Some(match msg.get("method")?.as_str()? {
        "ping" => json!({"jsonrpc":"2.0","id":id,"result":{}}),
        _ => json!({
            "jsonrpc":"2.0", "id":id,
            "error":{"code":-32601,"message":"method not supported"}
        }),
    })
}

fn extract_jsonrpc_result(msg: Value) -> Result<Value, McpTransportError> {
    if let Some(error) = msg.get("error").filter(|v| !v.is_null()) {
        let code = error.get("code").and_then(Value::as_i64).unwrap_or(-32000);
        let message = error
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("unknown MCP error")
            .to_owned();
        return Err(McpTransportError::Rpc { code, message });
    }
    msg.get("result")
        .cloned()
        .ok_or_else(|| McpTransportError::Protocol("JSON-RPC reply missing result/error".into()))
}

fn normalize_input_schema(schema: Option<&Value>) -> Value {
    match schema {
        Some(Value::Object(map)) => {
            let mut out = map.clone();
            out.insert("type".to_owned(), json!("object"));
            if !out.get("properties").is_some_and(Value::is_object) {
                out.insert("properties".to_owned(), json!({}));
            }
            if let Some(req) = out.get("required") {
                if let Some(arr) = req.as_array() {
                    let clean: Vec<Value> = arr
                        .iter()
                        .filter_map(Value::as_str)
                        .map(|s| Value::String(s.to_owned()))
                        .collect();
                    out.insert("required".to_owned(), Value::Array(clean));
                } else {
                    out.remove("required");
                }
            }
            Value::Object(out)
        }
        _ => json!({ "type": "object", "properties": {} }),
    }
}

fn extract_call_result(result: &Value) -> McpCallResult {
    use base64::Engine as _;

    let is_error = result
        .get("isError")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut parts: Vec<String> = Vec::new();
    let mut content_items = 0usize;
    let mut images: Vec<McpCallImage> = Vec::new();
    let mut total_image_bytes = 0usize;
    let max_b64_len = crate::images::MAX_IMAGE_BYTES.div_ceil(3) * 4;
    if let Some(items) = result.get("content").and_then(Value::as_array) {
        content_items = items.len();
        for item in items {
            let kind = item.get("type").and_then(Value::as_str).unwrap_or("");
            match kind {
                "text" => {
                    if let Some(text) = item.get("text").and_then(Value::as_str) {
                        parts.push(text.to_owned());
                    }
                }
                "resource" => {
                    let uri = item
                        .get("resource")
                        .and_then(|r| r.get("uri"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    if let Some(text) = item
                        .get("resource")
                        .and_then(|r| r.get("text"))
                        .and_then(Value::as_str)
                    {
                        if uri.is_empty() {
                            parts.push(text.to_owned());
                        } else {
                            parts.push(format!("[resource: {uri}]\n{text}"));
                        }
                    } else {
                        parts.push(format!("[binary resource: {uri}]"));
                    }
                }
                "image" => {
                    let mime = item
                        .get("mimeType")
                        .and_then(Value::as_str)
                        .unwrap_or("image/*");
                    let Some(raw_data) = item.get("data").and_then(Value::as_str) else {
                        parts.push(format!("[image omitted ({mime}: missing_data)]"));
                        continue;
                    };
                    let trimmed = raw_data.trim();
                    if images.len() >= crate::images::MAX_IMAGES {
                        parts.push(format!("[image omitted ({mime}: count_limit)]"));
                        continue;
                    }
                    if trimmed.is_empty() || trimmed.len() > max_b64_len {
                        parts.push(format!("[image omitted ({mime}: size_limit)]"));
                        continue;
                    }
                    let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(trimmed)
                    else {
                        parts.push(format!("[image omitted ({mime}: invalid_base64)]"));
                        continue;
                    };
                    if total_image_bytes.saturating_add(bytes.len())
                        > crate::images::MAX_TOTAL_IMAGE_BYTES
                    {
                        parts.push(format!("[image omitted ({mime}: total_size_limit)]"));
                        continue;
                    }
                    match crate::images::inspect(&bytes) {
                        Ok(info) => {
                            let len = bytes.len();
                            total_image_bytes = total_image_bytes.saturating_add(len);
                            images.push(McpCallImage {
                                media_type: info.media_type,
                                bytes,
                                width: info.width,
                                height: info.height,
                            });
                            parts.push(format!(
                                "[image attached #{}: {} {}x{}, {} bytes]",
                                images.len(),
                                info.media_type,
                                info.width,
                                info.height,
                                len
                            ));
                        }
                        Err(reason) => {
                            parts.push(format!("[image omitted ({mime}: {reason})]"));
                        }
                    }
                }
                "audio" => {
                    let mime = item
                        .get("mimeType")
                        .and_then(Value::as_str)
                        .unwrap_or("audio/*");
                    parts.push(format!("[audio omitted ({mime})]"));
                }
                "resource_link" => {
                    let uri = item.get("uri").and_then(Value::as_str).unwrap_or("");
                    let name = item.get("name").and_then(Value::as_str).unwrap_or(uri);
                    parts.push(format!("[resource_link: {name} ({uri})]"));
                }
                _ => {
                    if let Ok(serialized) = serde_json::to_string(item) {
                        parts.push(serialized);
                    }
                }
            }
        }
    }
    if parts.is_empty()
        && let Some(structured) = result.get("structuredContent")
        && let Ok(serialized) = serde_json::to_string_pretty(structured)
    {
        parts.push(serialized);
    }
    let joined = parts.join("\n");
    let (content_text, truncated) = truncate_utf8(&joined, MAX_MCP_TOOL_OUTPUT_BYTES);
    McpCallResult {
        content_text,
        is_error,
        truncated,
        content_items,
        images,
    }
}

fn truncate_utf8(text: &str, max_bytes: usize) -> (String, bool) {
    if text.len() <= max_bytes {
        return (text.to_owned(), false);
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    (text[..end].to_owned(), true)
}

fn ceil_char_boundary(s: &str, mut idx: usize) -> usize {
    while idx < s.len() && !s.is_char_boundary(idx) {
        idx += 1;
    }
    idx
}

fn trim_ascii_whitespace(bytes: &[u8]) -> &[u8] {
    let start = bytes
        .iter()
        .position(|b| !b.is_ascii_whitespace())
        .unwrap_or(bytes.len());
    let end = bytes
        .iter()
        .rposition(|b| !b.is_ascii_whitespace())
        .map_or(start, |p| p + 1);
    &bytes[start..end]
}

#[cfg(test)]
mod proxy_tests {
    use super::*;
    use axum::{Router, http::Uri, routing::post};

    #[tokio::test]
    async fn saved_http_session_follows_proxy_changes_without_sending_settings_to_the_server() {
        let network = NetworkProxy::default();
        let config = McpServerConfig {
            url: Some("http://mcp.invalid/mcp".into()),
            ..Default::default()
        };
        let transport = HttpTransport::new(&config, None, &network).unwrap();
        for number in 1..=2 {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            network.set(Some(format!("http://{}", listener.local_addr().unwrap())));
            let router = Router::new().route(
                "/mcp",
                post(
                    move |uri: Uri, axum::Json(msg): axum::Json<Value>| async move {
                        assert_eq!(uri.to_string(), "http://mcp.invalid/mcp");
                        assert_eq!(msg, json!({"number":number}));
                    },
                ),
            );
            let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
            transport.notify(json!({"number":number})).await.unwrap();
            server.abort();
        }
    }
}

#[cfg(test)]
mod image_extract_tests {
    use super::*;
    use base64::Engine as _;

    fn valid_tiny_png_b64() -> String {
        let mut out = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut out, 1, 1);
            enc.set_color(png::ColorType::Rgba);
            enc.set_depth(png::BitDepth::Eight);
            let mut writer = enc.write_header().unwrap();
            writer.write_image_data(&[255, 0, 0, 255]).unwrap();
        }
        base64::engine::general_purpose::STANDARD.encode(&out)
    }

    #[test]
    fn extract_call_result_captures_valid_png_and_gracefully_skips_invalid_images() {
        let raw = json!({
            "isError": false,
            "content": [
                {"type": "text", "text": "Captured viewport"},
                {"type": "image", "mimeType": "image/png", "data": valid_tiny_png_b64()},
                {"type": "image", "mimeType": "image/svg+xml", "data": "PHN2Zz48L3N2Zz4="},
                {"type": "image", "mimeType": "image/png", "data": "%%%not-base64%%%"}
            ]
        });
        let res = extract_call_result(&raw);
        assert!(!res.is_error);
        assert_eq!(res.images.len(), 1);
        assert_eq!(res.images[0].media_type, "image/png");
        assert_eq!(res.images[0].width, 1);
        assert_eq!(res.images[0].height, 1);
        assert!(res.content_text.contains("Captured viewport"));
        assert!(
            res.content_text
                .contains("[image attached #1: image/png 1x1")
        );
        assert!(res.content_text.contains("[image omitted (image/svg+xml:"));
        assert!(res.content_text.contains("invalid_base64"));
    }
}
