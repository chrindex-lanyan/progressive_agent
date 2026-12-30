//! Token-authenticated HTTP and managed control transports owned by this preset plugin.
use crate::login_limiter::LoginLimiter;
use axum::{
    Json, Router,
    body::Bytes,
    extract::{
        ConnectInfo, DefaultBodyLimit, State, WebSocketUpgrade,
        ws::{CloseFrame, Message, WebSocket},
    },
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use flate2::{Compression, write::GzEncoder};
use futures_util::{SinkExt, StreamExt, stream::FuturesUnordered};
use pa_plugin_protocol::{
    self as wire, ClientReference, CoreEvent, ForwardRequest, Initialize, OpenClient, PluginReady,
    ProtocolVersion, RpcError,
};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
    io::{BufRead, BufReader, Write},
    net::{IpAddr, SocketAddr},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::{
    net::TcpListener,
    sync::{Semaphore, broadcast, mpsc, oneshot},
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

#[path = "loopback.rs"]
mod loopback;

#[cfg(any(target_os = "linux", windows))]
#[path = "workbench.rs"]
mod workbench;

const TOKEN_LIMIT: usize = 4096;
/// Same minimum strength as the Core-generated token: 32 printable ASCII
/// characters (the generated default is 32 hex digits = 128 bits).
const TOKEN_MIN_CHARS: usize = 32;
const QUEUE_LIMIT: usize = 128;
const EVENT_LIMIT: usize = 256;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_BATCH_WAIT: Duration = Duration::from_secs(300);
// Core may wait 30s for a job or for cancellation to reap its process. Keep
// the bridge open long enough to return that bounded result to the operator.
const JOB_CONTROL_REQUEST_TIMEOUT: Duration = Duration::from_secs(40);
// Core bounds synchronous session.export builds to 60s by default.
const EXPORT_REQUEST_TIMEOUT: Duration = Duration::from_secs(70);
// MCP probe/refresh may wait for server handshake + tool discovery.
pub(super) const MCP_REFRESH_REQUEST_TIMEOUT: Duration = Duration::from_secs(70);
// A discover call can probe several model candidates; Core bounds it to 150s.
const DISCOVERY_REQUEST_TIMEOUT: Duration = Duration::from_secs(155);
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);
// A notification socket is a long-lived subscription. Five seconds keeps NAT
// and reverse-proxy idle timers alive without the 15-second legacy cadence.
const WEBSOCKET_HEARTBEAT_MAX: Duration = Duration::from_secs(5);
const WEBSOCKET_HEARTBEAT_MIN: Duration = Duration::from_millis(500);
const BRIDGE_OFFLINE: i64 = -32099;
const BRIDGE_TIMEOUT: i64 = -32098;
const COOKIE_NAME: &str = "pa_session";
// The page ships no inline scripts or eval, keeping script-src and worker-src
// strictly 'self' (worker-src enables the vendored PDF.js Web Worker).
// style-src allows 'unsafe-inline' only because @xterm/xterm's DOM renderer
// injects dynamic dimension/theme style sheets and cell style attributes.
// Blob/data images come from attachment previews; /rpc and /ws are same-origin,
// and the explicit loopback WebSocket sources keep the default deployment
// working on user agents that do not treat ws: as part of 'self'.
const CONTENT_SECURITY_POLICY: &str = "default-src 'none'; script-src 'self'; worker-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' blob: data:; font-src 'self'; connect-src 'self' ws://127.0.0.1:* ws://localhost:* ws://[::1]:* wss://127.0.0.1:* wss://localhost:* wss://[::1]:*; frame-ancestors 'none'; base-uri 'none'; form-action 'self'; object-src 'none'";
type PendingReply = oneshot::Sender<Result<Value, RpcError>>;

/// Compiled assets supplied by a plugin. Request paths never address local files.
pub struct StaticAsset {
    pub path: &'static str,
    pub content_type: &'static str,
    pub body: &'static str,
}

/// Only opaque plugin configuration is parsed here; the core never sees the token.
#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct IngressConfig {
    pub bind: String,
    pub port: u16,
    pub token_env: String,
    pub idle_timeout_seconds: u64,
    pub trusted_proxies: Vec<IpAddr>,
    #[serde(rename = "type")]
    pub plugin_type: String,
}
impl Default for IngressConfig {
    fn default() -> Self {
        Self {
            bind: "127.0.0.1".into(),
            port: 8787,
            token_env: "PA_DEBUG_UI_TOKEN".into(),
            idle_timeout_seconds: 1800,
            trusted_proxies: Vec::new(),
            plugin_type: "access".into(),
        }
    }
}
impl IngressConfig {
    fn parse(value: Value) -> Result<Self, RpcError> {
        // Serde diagnostics can contain attacker-controlled field/value strings.
        let config: Self = serde_json::from_value(value)
            .map_err(|_| RpcError::invalid_params("invalid web ingress configuration"))?;
        if config.plugin_type != "access" {
            return Err(RpcError::invalid_params(
                "web ingress requires access plugin type",
            ));
        }
        if config.bind.is_empty()
            || config.bind.len() > 253
            || config.bind.chars().any(char::is_whitespace)
            || config.idle_timeout_seconds == 0
            || !valid_env_name(&config.token_env)
        {
            return Err(RpcError::invalid_params(
                "invalid web ingress configuration",
            ));
        }
        Ok(config)
    }
}
fn valid_env_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 256
        && name
            .bytes()
            .enumerate()
            .all(|(i, b)| b == b'_' || b.is_ascii_alphabetic() || (i > 0 && b.is_ascii_digit()))
}
fn token_digest(token: &str) -> Option<[u8; 32]> {
    if !(TOKEN_MIN_CHARS..=TOKEN_LIMIT).contains(&token.len())
        || !token.bytes().all(|byte| byte.is_ascii_graphic())
    {
        return None;
    }
    Some(Sha256::digest(token.as_bytes()).into())
}
fn token_matches(expected: &[u8; 32], candidate: &str) -> bool {
    let Some(actual) = token_digest(candidate) else {
        return false;
    };
    let difference = expected
        .iter()
        .zip(actual)
        .fold(0u8, |diff, (a, b)| diff | (a ^ b));
    std::hint::black_box(difference) == 0
}
/// Reject ambiguous cookies rather than accepting the first attacker-chosen value.
fn session_cookie(headers: &HeaderMap) -> Result<Option<String>, ()> {
    named_session_cookie(headers, COOKIE_NAME)
}

fn authentication_required() -> Response {
    http_error(StatusCode::UNAUTHORIZED, "authentication required")
}

// Called only after token validation. Never adopt a client-supplied ID that
// this WebUI process did not issue or that was explicitly logged out.
fn login_id(logins: &HashSet<String>, cookie: Result<Option<String>, ()>) -> String {
    cookie
        .ok()
        .flatten()
        .filter(|id| logins.contains(id))
        .unwrap_or_else(|| Uuid::new_v4().to_string())
}

fn named_session_cookie(headers: &HeaderMap, cookie_name: &str) -> Result<Option<String>, ()> {
    let mut result = None;
    if headers.get_all(header::COOKIE).iter().count() > 1 {
        return Err(());
    }
    for header in headers.get_all(header::COOKIE) {
        for item in header.to_str().map_err(|_| ())?.split(';') {
            let Some((name, value)) = item.trim().split_once('=') else {
                if item.trim() == cookie_name {
                    return Err(());
                }
                continue;
            };
            if name.trim() != cookie_name {
                continue;
            }
            if result.is_some() || value.len() != 36 {
                return Err(());
            }
            let id = Uuid::parse_str(value).map_err(|_| ())?;
            if id.hyphenated().to_string() != value {
                return Err(());
            }
            result = Some(value.to_owned());
        }
    }
    Ok(result)
}
/// Browser Origin is an origin, not a URL: no path, credentials, query or fragment.
fn origin_allowed(headers: &HeaderMap) -> bool {
    let origin_values = headers.get_all(header::ORIGIN);
    let mut origins = origin_values.iter();
    let Some(origin) = origins.next() else {
        return true;
    };
    if origins.next().is_some() {
        return false;
    }
    let Ok(origin) = origin.to_str() else {
        return false;
    };
    let Some(authority) = origin
        .strip_prefix("http://")
        .or_else(|| origin.strip_prefix("https://"))
    else {
        return false;
    };
    if authority.is_empty()
        || authority.contains(['/', '?', '#', '@'])
        || authority.chars().any(char::is_whitespace)
        || authority.parse::<axum::http::uri::Authority>().is_err()
    {
        return false;
    }
    let host_values = headers.get_all(header::HOST);
    let mut hosts = host_values.iter();
    let Some(host) = hosts.next() else {
        return false;
    };
    hosts.next().is_none()
        && host
            .to_str()
            .is_ok_and(|host| host.eq_ignore_ascii_case(authority))
}
/// Whether the browser loaded the page over HTTPS. Browsers send `Origin` on
/// every POST, and this request already requires it to equal `Host`, so its
/// scheme is the transport the page itself was served over. The ingress
/// configuration carries no TLS setting, and marking the default loopback HTTP
/// cookie `Secure` would keep the browser from ever sending it back.
fn browser_https(headers: &HeaderMap) -> bool {
    let mut origins = headers.get_all(header::ORIGIN).iter();
    let Some(origin) = origins.next() else {
        return false;
    };
    origins.next().is_none()
        && origin.to_str().is_ok_and(|origin| {
            origin
                .strip_prefix("https://")
                .is_some_and(|host| !host.is_empty())
        })
}

#[derive(Clone, Copy)]
enum FrameError {
    Io,
    TooLarge,
    Truncated,
}
/// Never allocates an unbounded line, including when the sender omits a newline.
fn read_frame(reader: &mut impl BufRead) -> Result<Option<Vec<u8>>, FrameError> {
    let mut frame = Vec::new();
    loop {
        let available = reader.fill_buf().map_err(|_| FrameError::Io)?;
        if available.is_empty() {
            return if frame.is_empty() {
                Ok(None)
            } else {
                Err(FrameError::Truncated)
            };
        }
        let newline = available.iter().position(|b| *b == b'\n');
        let count = newline.unwrap_or(available.len());
        if frame.len().saturating_add(count) > wire::MAX_FRAME_BYTES {
            return Err(FrameError::TooLarge);
        }
        frame.extend_from_slice(&available[..count]);
        reader.consume(count + usize::from(newline.is_some()));
        if newline.is_some() {
            if frame.last() == Some(&b'\r') {
                frame.pop();
            }
            return Ok(Some(frame));
        }
    }
}
struct OutputFrame {
    bytes: Vec<u8>,
    flushed: oneshot::Sender<Result<(), ()>>,
}
struct Bridge {
    output: mpsc::Sender<OutputFrame>,
    pending: Mutex<HashMap<String, PendingReply>>,
    counter: AtomicU64,
    stop: CancellationToken,
}
struct PendingGuard {
    bridge: Arc<Bridge>,
    id: String,
}
impl Drop for PendingGuard {
    fn drop(&mut self) {
        self.bridge.pending.lock().unwrap().remove(&self.id);
    }
}
fn offline() -> RpcError {
    RpcError::new(BRIDGE_OFFLINE, "core bridge unavailable")
}
impl Bridge {
    fn new(output: mpsc::Sender<OutputFrame>, stop: CancellationToken) -> Arc<Self> {
        Arc::new(Self {
            output,
            pending: Mutex::new(HashMap::new()),
            counter: AtomicU64::new(1),
            stop,
        })
    }
    async fn write(&self, value: Value) -> Result<(), RpcError> {
        let mut bytes = serde_json::to_vec(&value)
            .map_err(|_| RpcError::new(-32603, "protocol serialization failed"))?;
        if bytes.len() > wire::MAX_FRAME_BYTES {
            eprintln!("webui: outgoing managed frame exceeds limit");
            return Err(RpcError::new(-32600, "managed frame exceeds limit"));
        }
        bytes.push(b'\n');
        let (flushed, receipt) = oneshot::channel();
        tokio::select! {
            _ = self.stop.cancelled() => Err(offline()),
            result = tokio::time::timeout(WRITE_TIMEOUT, async {
                self.output.send(OutputFrame { bytes, flushed }).await.map_err(|_| offline())?;
                receipt.await.map_err(|_| offline())?.map_err(|_| offline())
            }) => match result {
                Ok(result) => result,
                Err(_) => {
                    eprintln!("webui: managed output stalled");
                    self.stop.cancel();
                    Err(offline())
                }
            }
        }
    }
    async fn request(self: &Arc<Self>, method: &str, params: Value) -> Result<Value, RpcError> {
        self.request_with_timeout(method, params, REQUEST_TIMEOUT)
            .await
    }
    async fn request_with_timeout(
        self: &Arc<Self>,
        method: &str,
        params: Value,
        request_timeout: Duration,
    ) -> Result<Value, RpcError> {
        if self.stop.is_cancelled() {
            return Err(offline());
        }
        let counter = self.counter.fetch_add(1, Ordering::Relaxed);
        if counter == u64::MAX {
            self.stop.cancel();
            return Err(offline());
        }
        let id = format!("p:{counter}");
        let (send, mut receive) = oneshot::channel();
        {
            let mut pending = self.pending.lock().unwrap();
            if pending.len() >= QUEUE_LIMIT {
                return Err(RpcError::new(wire::BUSY, "core bridge busy"));
            }
            pending.insert(id.clone(), send);
        }
        let _guard = PendingGuard {
            bridge: self.clone(),
            id: id.clone(),
        };
        tokio::time::timeout(request_timeout, async {
            let written = self.write(wire::request(id, method, params)).await;
            // A validated response is stronger evidence than a local write
            // receipt. Core may respond and close before this caller is polled.
            if let Ok(reply) = receive.try_recv() {
                return reply;
            }
            written?;
            tokio::select! {
                biased;
                reply = &mut receive => reply.map_err(|_| offline())?,
                _ = self.stop.cancelled() => receive.try_recv().unwrap_or_else(|_| Err(offline())),
            }
        })
        .await
        .unwrap_or_else(|_| {
            eprintln!("webui: core request timed out");
            Err(RpcError::new(BRIDGE_TIMEOUT, "core request timed out"))
        })
    }
    fn disconnect(&self) {
        self.stop.cancel();
        for (_, pending) in self.pending.lock().unwrap().drain() {
            let _ = pending.send(Err(offline()));
        }
    }
    fn response(&self, value: &Value) -> Result<(), ()> {
        let object = value.as_object().ok_or(())?;
        if object.get("jsonrpc").and_then(Value::as_str) != Some("2.0")
            || object.contains_key("method")
            || object.contains_key("params")
            || object.contains_key("result") == object.contains_key("error")
        {
            return Err(());
        }
        let id = object.get("id").filter(|id| wire::valid_id(id)).ok_or(())?;
        let result = if let Some(error) = object.get("error") {
            Err(serde_json::from_value::<RpcError>(error.clone()).map_err(|_| ())?)
        } else {
            Ok(object["result"].clone())
        };
        let Some(id) = id.as_str() else {
            eprintln!("webui: response has unknown request id");
            return Ok(());
        };
        let pending = self.pending.lock().unwrap().remove(id);
        match pending {
            Some(pending) => {
                let _ = pending.send(result);
            }
            None => eprintln!("webui: response has unknown or expired request id"),
        }
        Ok(())
    }
}

struct Session {
    client_ref: Uuid,
    // Independent of both the browser cookie and configured authentication token.
    key: String,
    last_seen: Mutex<Instant>,
    events: broadcast::Sender<Value>,
    closed: CancellationToken,
}
struct App {
    bridge: Arc<Bridge>,
    sessions: Mutex<HashMap<String, Arc<Session>>>,
    // Only the login ID survives release of an idle Core client.
    logins: tokio::sync::Mutex<HashSet<String>>,
    login_limiter: Mutex<LoginLimiter>,
    trusted_proxies: Vec<IpAddr>,
    token_hash: [u8; 32],
    ttl: Duration,
    max_clients: usize,
    core_version: String,
    operations: Arc<Semaphore>,
}
/// Slots whose private lifetime ended; the reaper and registration share it so a
/// returning user never waits for the periodic tick to reuse released capacity.
fn expired_cookies(sessions: &HashMap<String, Arc<Session>>, ttl: Duration) -> Vec<String> {
    sessions
        .iter()
        .filter(|(_, session)| {
            !session.closed.is_cancelled() && session.last_seen.lock().unwrap().elapsed() >= ttl
        })
        .map(|(cookie, _)| cookie.clone())
        .collect()
}

impl App {
    async fn expire_sessions(self: &Arc<Self>) -> Result<(), RpcError> {
        let expired = {
            let sessions = self.sessions.lock().unwrap();
            let cookies = expired_cookies(&sessions, self.ttl);
            cookies
                .into_iter()
                .filter_map(|cookie| sessions.get(&cookie).cloned())
                .inspect(|session| session.closed.cancel())
                .collect::<Vec<_>>()
        };
        for session in expired {
            self.close_session(session).await?;
        }
        Ok(())
    }
    fn active(&self, cookie: &str) -> Option<Arc<Session>> {
        let sessions = self.sessions.lock().unwrap();
        let session = sessions.get(cookie)?;
        self.touch(session).then(|| session.clone())
    }
    async fn authenticated(
        self: &Arc<Self>,
        headers: &HeaderMap,
    ) -> Result<Arc<Session>, Response> {
        let Some(cookie) = session_cookie(headers).ok().flatten() else {
            return Err(authentication_required());
        };
        if let Some(session) = self.active(&cookie) {
            return Ok(session);
        }
        // Like login, client.open must finish even if the browser disconnects.
        let app = self.clone();
        let permit = self
            .operations
            .clone()
            .try_acquire_owned()
            .map_err(|_| bridge_error(RpcError::new(wire::BUSY, "core bridge busy")))?;
        tokio::spawn(async move {
            let _permit = permit;
            let logins = app.logins.lock().await;
            if !logins.contains(&cookie) {
                return Err(authentication_required());
            }
            app.activate(&cookie).await.map_err(bridge_error)
        })
        .await
        .map_err(|_| bridge_error(offline()))?
    }
    fn touch(&self, session: &Session) -> bool {
        let mut seen = session.last_seen.lock().unwrap();
        if session.closed.is_cancelled() {
            return false;
        }
        *seen = Instant::now();
        true
    }
    fn route_event(&self, event: CoreEvent) {
        let sessions = self.sessions.lock().unwrap();
        if let Some(session) = sessions.values().find(|s| s.client_ref == event.client_ref)
            && !session.closed.is_cancelled()
        {
            let _ = session.events.send(event.event);
        }
    }
    async fn close_session(&self, session: Arc<Session>) -> Result<(), RpcError> {
        session.closed.cancel();
        // Retain the independent key with its registration until release completes.
        let _key = &session.key;
        let result = self
            .bridge
            .request(
                "client.close",
                json!(ClientReference {
                    client_ref: session.client_ref
                }),
            )
            .await;
        match result {
            Ok(result) if result.get("released").and_then(Value::as_bool).is_some() => {
                self.sessions
                    .lock()
                    .unwrap()
                    .retain(|_, candidate| !Arc::ptr_eq(candidate, &session));
                Ok(())
            }
            _ => {
                // An uncertain close must never leave capacity permanently allocated.
                eprintln!("webui: client release uncertain; stopping managed instance");
                self.bridge.disconnect();
                Err(offline())
            }
        }
    }
    async fn register(self: Arc<Self>, headers: HeaderMap) -> Result<String, RpcError> {
        let mut logins = self.logins.lock().await;
        let cookie = login_id(&logins, session_cookie(&headers));
        self.activate(&cookie).await?;
        logins.insert(cookie.clone());
        Ok(cookie)
    }
    async fn activate(self: &Arc<Self>, cookie: &str) -> Result<Arc<Session>, RpcError> {
        if self.bridge.stop.is_cancelled() {
            return Err(offline());
        }
        if let Some(session) = self.active(cookie) {
            return Ok(session);
        }
        // Release locally expired slots first: the reaper may be up to 30s away,
        // and a returning user must not be told capacity is full meanwhile.
        self.expire_sessions().await?;
        if self.sessions.lock().unwrap().len() >= self.max_clients {
            return Err(RpcError::new(wire::CAPACITY_FULL, "client capacity full"));
        }
        let key = Uuid::new_v4().to_string();
        let result = self
            .bridge
            .request("client.open", json!(OpenClient { key: key.clone() }))
            .await;
        let reference = match result {
            Ok(value) => match serde_json::from_value::<ClientReference>(value) {
                Ok(reference) => {
                    if self
                        .sessions
                        .lock()
                        .unwrap()
                        .values()
                        .any(|s| s.client_ref == reference.client_ref)
                    {
                        self.bridge.disconnect();
                        return Err(offline());
                    }
                    reference
                }
                Err(_) => {
                    self.bridge.disconnect();
                    return Err(offline());
                }
            },
            Err(error) => {
                // With timeout/disconnect the core may have committed registration.
                if error.code == BRIDGE_TIMEOUT || error.code == BRIDGE_OFFLINE {
                    self.bridge.disconnect();
                }
                return Err(error);
            }
        };
        let (events, _) = broadcast::channel(EVENT_LIMIT);
        let session = Arc::new(Session {
            client_ref: reference.client_ref,
            key,
            last_seen: Mutex::new(Instant::now()),
            events,
            closed: CancellationToken::new(),
        });
        self.sessions
            .lock()
            .unwrap()
            .insert(cookie.to_owned(), session.clone());
        Ok(session)
    }
}
async fn protocol_reader(mut input: mpsc::Receiver<Result<Vec<u8>, FrameError>>, app: Arc<App>) {
    loop {
        let frame = tokio::select! {
            _ = app.bridge.stop.cancelled() => break,
            frame = input.recv() => frame,
        };
        let value: Value = match frame {
            Some(Ok(frame)) => match crate::strict_json::parse(&frame) {
                Ok(value) => value,
                Err(_) => {
                    eprintln!("webui: malformed managed JSON frame");
                    break;
                }
            },
            Some(Err(FrameError::TooLarge)) => {
                eprintln!("webui: managed input frame exceeds limit");
                break;
            }
            Some(Err(_)) => {
                eprintln!("webui: managed input failed or was truncated");
                break;
            }
            None => break,
        };
        // Responses are classified first and can never be executed as requests.
        if value.get("result").is_some()
            || value.get("error").is_some()
            || value.get("method").is_none()
        {
            if app.bridge.response(&value).is_err() {
                eprintln!("webui: invalid managed response envelope");
                break;
            }
            continue;
        }
        if wire::validate_request(&value).is_err() {
            eprintln!("webui: invalid managed request envelope");
            break;
        }
        let method = value["method"].as_str().unwrap();
        match (method, value.get("id")) {
            ("plugin.shutdown", Some(id)) => {
                let _ = app.bridge.write(wire::success(id.clone(), json!({}))).await;
                break;
            }
            ("core.event", None) => {
                match serde_json::from_value::<CoreEvent>(
                    value.get("params").cloned().unwrap_or(Value::Null),
                ) {
                    Ok(event) => app.route_event(event),
                    Err(_) => {
                        eprintln!("webui: invalid core event envelope");
                        break;
                    }
                }
            }
            (_, Some(id)) => {
                if app
                    .bridge
                    .write(wire::failure(
                        id.clone(),
                        RpcError::new(-32601, "method not found"),
                    ))
                    .await
                    .is_err()
                {
                    break;
                }
            }
            _ => eprintln!("webui: unknown managed notification"),
        }
    }
    app.bridge.disconnect();
}

fn http_error(status: StatusCode, message: &'static str) -> Response {
    (status, Json(json!({"error": message}))).into_response()
}
fn bridge_error(error: RpcError) -> Response {
    // Bridge diagnostics/data are not browser errors; business errors pass through
    // inside the dispatch response value rather than entering this branch.
    if error.code == wire::CAPACITY_FULL {
        http_error(StatusCode::TOO_MANY_REQUESTS, "client capacity full")
    } else {
        http_error(StatusCode::SERVICE_UNAVAILABLE, "core bridge unavailable")
    }
}
/// Resolve only the login throttle key. A forwarded address is not an
/// authentication credential and must not affect Origin or cookie handling.
fn login_source(peer: IpAddr, headers: &HeaderMap, trusted_proxies: &[IpAddr]) -> IpAddr {
    let is_trusted = |address: IpAddr| {
        let address = address.to_canonical();
        trusted_proxies
            .iter()
            .any(|proxy| proxy.to_canonical() == address)
    };
    if !is_trusted(peer) {
        return peer;
    }
    let forwarded = headers.get_all("x-forwarded-for");
    let mut values = forwarded.iter();
    let Some(value) = values.next().and_then(|value| value.to_str().ok()) else {
        return peer;
    };
    if values.next().is_some() {
        return peer;
    }
    // Walk only the suffix added by known proxies. The nearest untrusted
    // address is the boundary; don't use anything that source prepended.
    for hop in value.rsplit(',') {
        let Ok(address) = hop.trim().parse::<IpAddr>() else {
            return peer;
        };
        if !is_trusted(address) {
            return address.to_canonical();
        }
    }
    peer
}

fn rate_limited(retry_after: Duration) -> Response {
    // The body is deliberately identical for every source and every token: a
    // throttled reply must not reveal whether the submitted token exists.
    let seconds = retry_after.as_secs().max(1).to_string();
    let mut response = http_error(
        StatusCode::TOO_MANY_REQUESTS,
        "too many authentication attempts",
    );
    response.headers_mut().insert(
        header::RETRY_AFTER,
        HeaderValue::from_str(&seconds).expect("retry-after is a valid header value"),
    );
    response
}
async fn version(State(app): State<Arc<App>>) -> Json<Value> {
    Json(json!({"version": app.core_version, "protocol": ProtocolVersion::default()}))
}

/// Only Origin is a hard request error. A session cookie with invalid syntax is
/// not: it is HttpOnly, so the page cannot remove a leftover value that would
/// then make login and logout both fail forever (WEBUI-003). Callers treat it
/// as "not signed in", and the strict parser still refuses ambiguous cookies.
fn check_origin(headers: &HeaderMap) -> Option<Response> {
    if !origin_allowed(headers) {
        return Some(http_error(StatusCode::FORBIDDEN, "origin rejected"));
    }
    None
}

async fn response_headers(mut response: Response) -> Response {
    let headers = response.headers_mut();
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    // Static assets set their own validator-friendly directive; every other
    // response (HTML, /rpc, /api/*, /healthz, errors) keeps the old no-store.
    if !headers.contains_key(header::CACHE_CONTROL) {
        headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    }
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(CONTENT_SECURITY_POLICY),
    );
    headers.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    headers.insert(
        "cross-origin-opener-policy",
        HeaderValue::from_static("same-origin"),
    );
    response
}
async fn health(State(app): State<Arc<App>>) -> Response {
    match app.bridge.request("core.status", json!({})).await {
        Ok(status) => {
            let Some(ready) = status.get("ready").and_then(Value::as_bool) else {
                return http_error(StatusCode::SERVICE_UNAVAILABLE, "core bridge unavailable");
            };
            let Some(version) = status.get("version").and_then(Value::as_str) else {
                return http_error(StatusCode::SERVICE_UNAVAILABLE, "core bridge unavailable");
            };
            (
                if ready {
                    StatusCode::OK
                } else {
                    StatusCode::SERVICE_UNAVAILABLE
                },
                Json(json!({"ready": ready, "version": version})),
            )
                .into_response()
        }
        Err(_) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"ready": false})),
        )
            .into_response(),
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Login {
    token: String,
}
// The Err is the HTTP response axum returns immediately on a rejected login;
// boxing it would allocate on every failed attempt for no benefit.
#[allow(clippy::result_large_err)]
fn validate_login(body: &[u8], hash: &[u8; 32]) -> Result<(), Response> {
    let login: Login = serde_json::from_slice(body)
        .map_err(|_| http_error(StatusCode::BAD_REQUEST, "invalid login request"))?;
    if !token_matches(hash, &login.token) {
        return Err(http_error(
            StatusCode::UNAUTHORIZED,
            "authentication failed",
        ));
    }
    Ok(())
}
/// `Secure` is added only for a page served over HTTPS; see `browser_https`.
fn session_cookie_header(cookie_name: &str, value: &str, secure: bool) -> HeaderValue {
    let mut cookie = format!("{cookie_name}={value}; HttpOnly; SameSite=Strict; Path=/");
    if secure {
        cookie.push_str("; Secure");
    }
    HeaderValue::from_str(&cookie).expect("session cookie is a valid header")
}
fn clear_cookie_header(cookie_name: &str, secure: bool) -> HeaderValue {
    let mut cookie = format!("{cookie_name}=; HttpOnly; SameSite=Strict; Path=/; Max-Age=0");
    if secure {
        cookie.push_str("; Secure");
    }
    HeaderValue::from_str(&cookie).expect("clear cookie is a valid header")
}
fn login_cookie(cookie: &str, secure: bool) -> Response {
    named_login_cookie(COOKIE_NAME, cookie, secure)
}
fn named_login_cookie(cookie_name: &str, cookie: &str, secure: bool) -> Response {
    let mut response = Json(json!({"ok": true})).into_response();
    response.headers_mut().insert(
        header::SET_COOKIE,
        session_cookie_header(cookie_name, cookie, secure),
    );
    response
}
fn logout_cookie(status: StatusCode, secure: bool) -> Response {
    named_logout_cookie(status, COOKIE_NAME, secure)
}
fn named_logout_cookie(status: StatusCode, cookie_name: &str, secure: bool) -> Response {
    let mut response = status.into_response();
    response
        .headers_mut()
        .insert(header::SET_COOKIE, clear_cookie_header(cookie_name, secure));
    response
}
async fn login(
    State(app): State<Arc<App>>,
    ConnectInfo(remote): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    // A leftover malformed cookie must not block a fresh login: ignore it and
    // replace it with the new Set-Cookie below.
    if let Some(error) = check_origin(&headers) {
        return error;
    }
    let source = login_source(remote.ip(), &headers, &app.trusted_proxies);
    // Reserve the attempt before comparing the digest so concurrent guesses
    // cannot exceed the per-source window.
    if let Some(retry_after) = app
        .login_limiter
        .lock()
        .unwrap()
        .begin(source, Instant::now())
    {
        return rate_limited(retry_after);
    }
    if let Err(response) = validate_login(&body, &app.token_hash) {
        return response;
    }
    app.login_limiter.lock().unwrap().success(source);
    let secure = browser_https(&headers);
    // Dropping a JoinHandle detaches, rather than cancelling, registration.
    let Ok(permit) = app.operations.clone().try_acquire_owned() else {
        return bridge_error(RpcError::new(wire::BUSY, "core bridge busy"));
    };
    match tokio::spawn(async move {
        let _permit = permit;
        app.register(headers).await
    })
    .await
    {
        Ok(Ok(cookie)) => login_cookie(&cookie, secure),
        Ok(Err(error)) => bridge_error(error),
        Err(_) => http_error(StatusCode::SERVICE_UNAVAILABLE, "core bridge unavailable"),
    }
}
async fn logout(State(app): State<Arc<App>>, headers: HeaderMap) -> Response {
    if let Some(error) = check_origin(&headers) {
        return error;
    }
    let secure = browser_https(&headers);
    // Signing out never depends on a well-formed cookie: the HttpOnly value may
    // be malformed or already released, and the page still needs the clear
    // header to escape a login deadlock (WEBUI-003).
    let Ok(Some(cookie)) = session_cookie(&headers) else {
        return logout_cookie(StatusCode::NO_CONTENT, secure);
    };
    let session = {
        let mut logins = app.logins.lock().await;
        logins.remove(&cookie);
        let sessions = app.sessions.lock().unwrap();
        let Some(session) = sessions.get(&cookie).filter(|s| !s.closed.is_cancelled()) else {
            return logout_cookie(StatusCode::NO_CONTENT, secure);
        };
        session.closed.cancel();
        session.clone()
    };
    // At most one close per active slot. Finish release even if HTTP is cancelled.
    let app = app.clone();
    let status = match tokio::spawn(async move { app.close_session(session).await }).await {
        Ok(Ok(())) => StatusCode::NO_CONTENT,
        _ => StatusCode::SERVICE_UNAVAILABLE,
    };
    logout_cookie(status, secure)
}
fn parse_business_request(body: &[u8]) -> Result<Value, Value> {
    let value: Value = crate::strict_json::parse(body)
        .map_err(|_| wire::failure(Value::Null, RpcError::new(-32700, "parse error")))?;
    if (!value.is_object() && !value.is_array())
        || value
            .as_array()
            .is_some_and(|items| items.is_empty() || items.len() > wire::MAX_BATCH_ITEMS)
    {
        return Err(wire::failure(
            Value::Null,
            RpcError::new(-32600, "invalid request"),
        ));
    }
    Ok(value)
}
async fn dispatch(app: Arc<App>, session: Arc<Session>, request: Value) -> Result<Value, RpcError> {
    forward(app, session, request).await
}

async fn forward(app: Arc<App>, session: Arc<Session>, request: Value) -> Result<Value, RpcError> {
    if session.closed.is_cancelled() {
        return Err(offline());
    }
    let request_timeout = dispatch_timeout(&request);
    let result = app
        .bridge
        .request_with_timeout(
            "rpc.dispatch",
            json!(ForwardRequest {
                client_ref: session.client_ref,
                request,
            }),
            request_timeout,
        )
        .await?;
    result.get("response").cloned().ok_or_else(|| {
        eprintln!("webui: malformed dispatch response");
        app.bridge.disconnect();
        offline()
    })
}
fn dispatch_timeout(request: &Value) -> Duration {
    let timeout = |item: &Value| match item.get("method").and_then(Value::as_str) {
        Some("provider.models.discover") => DISCOVERY_REQUEST_TIMEOUT,
        Some("session.export") => EXPORT_REQUEST_TIMEOUT,
        Some("mcp.server.refresh") => MCP_REFRESH_REQUEST_TIMEOUT,
        Some("job.wait" | "job.cancel" | "session.stop" | "workspace.files.inspect_document") => {
            JOB_CONTROL_REQUEST_TIMEOUT
        }
        _ => REQUEST_TIMEOUT,
    };
    request.as_array().map_or_else(
        || timeout(request),
        // Core executes batches sequentially; cap only the browser bridge
        // wait, not the execution of an already forwarded batch.
        |items| {
            items
                .iter()
                .map(timeout)
                .sum::<Duration>()
                .max(REQUEST_TIMEOUT)
                .min(MAX_BATCH_WAIT)
        },
    )
}
async fn rpc(State(app): State<Arc<App>>, headers: HeaderMap, body: Bytes) -> Response {
    if let Some(error) = check_origin(&headers) {
        return error;
    }
    let session = match app.authenticated(&headers).await {
        Ok(session) => session,
        Err(response) => return response,
    };
    let request = match parse_business_request(&body) {
        Ok(request) => request,
        Err(error) => return Json(error).into_response(),
    };
    match dispatch(app, session, request).await {
        Ok(Value::Null) => StatusCode::NO_CONTENT.into_response(),
        Ok(response) => Json(response).into_response(),
        Err(error) => bridge_error(error),
    }
}
async fn ws(
    State(app): State<Arc<App>>,
    headers: HeaderMap,
    upgrade: WebSocketUpgrade,
) -> Response {
    if let Some(error) = check_origin(&headers) {
        return error;
    }
    let session = match app.authenticated(&headers).await {
        Ok(session) => session,
        Err(response) => return response,
    };
    if app.bridge.stop.is_cancelled() {
        return bridge_error(offline());
    }
    // Subscribe before upgrading so events during the handshake remain bounded.
    let events = session.events.subscribe();
    upgrade
        .max_message_size(wire::MAX_FRAME_BYTES)
        .max_frame_size(wire::MAX_FRAME_BYTES)
        .on_upgrade(move |socket| websocket(socket, app, session, events))
}
async fn websocket(
    socket: WebSocket,
    app: Arc<App>,
    session: Arc<Session>,
    mut events: broadcast::Receiver<Value>,
) {
    let context = SocketContext {
        stop: app.bridge.stop.clone(),
        closed: session.closed.clone(),
        ttl: app.ttl,
        touch: || app.touch(&session),
        dispatch: |request| dispatch(app.clone(), session.clone(), request),
    };
    websocket_scoped(socket, &mut events, context).await;
}
struct SocketContext<Touch, Dispatch> {
    stop: CancellationToken,
    closed: CancellationToken,
    ttl: Duration,
    touch: Touch,
    dispatch: Dispatch,
}
// The Core still validates the request. Keep only the IDs needed if the bridge
// cannot return its business response; valid notifications do not get replies.
fn websocket_reply_ids(request: &Value) -> Vec<Value> {
    request
        .as_array()
        .map_or_else(|| std::slice::from_ref(request), Vec::as_slice)
        .iter()
        .filter_map(|item| match item.get("id") {
            Some(id) if wire::valid_id(id) => Some(id.clone()),
            None if wire::validate_request(item).is_ok() => None,
            _ => Some(Value::Null),
        })
        .collect()
}

fn websocket_rpc_error(ids: Vec<Value>, batch: bool, code: i64) -> Value {
    if ids.is_empty() {
        return Value::Null;
    }
    // Like bridge_error for HTTP, never expose outer diagnostics or data.
    let error = match code {
        BRIDGE_TIMEOUT => RpcError::new(BRIDGE_TIMEOUT, "core request timed out"),
        wire::BUSY => RpcError::new(wire::BUSY, "core bridge busy"),
        wire::CAPACITY_FULL => RpcError::new(wire::CAPACITY_FULL, "client capacity full"),
        _ => offline(),
    };
    let mut replies = ids.into_iter().map(|id| wire::failure(id, error.clone()));
    if batch {
        Value::Array(replies.collect())
    } else {
        replies.next().unwrap_or(Value::Null)
    }
}

fn websocket_heartbeat_period(ttl: Duration) -> Duration {
    (ttl / 2)
        .min(WEBSOCKET_HEARTBEAT_MAX)
        .max(WEBSOCKET_HEARTBEAT_MIN)
}

async fn websocket_scoped<Touch, Dispatch, Reply>(
    socket: WebSocket,
    events: &mut broadcast::Receiver<Value>,
    context: SocketContext<Touch, Dispatch>,
) where
    Touch: Fn() -> bool + Send,
    Dispatch: Fn(Value) -> Reply + Send,
    Reply: std::future::Future<Output = Result<Value, RpcError>> + Send + 'static,
{
    let (mut output, mut input) = socket.split();
    let mut pending = FuturesUnordered::new();
    let rpc_reply =
        |response: Value| (!response.is_null()).then(|| Message::Text(response.to_string().into()));
    let heartbeat_period = websocket_heartbeat_period(context.ttl);
    let mut heartbeat = tokio::time::interval(heartbeat_period);
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut missed_heartbeats = 0_u8;
    let mut closing = false;
    loop {
        if context.stop.is_cancelled() || context.closed.is_cancelled() {
            break;
        }
        let outgoing = tokio::select! {
            _ = context.stop.cancelled() => break,
            _ = context.closed.cancelled() => break,
            event = events.recv() => {
                let event = match event {
                    Ok(event) => event,
                    Err(broadcast::error::RecvError::Lagged(skipped)) =>
                        wire::notification("events.lagged", json!({"skipped":skipped})),
                    Err(broadcast::error::RecvError::Closed) => break,
                };
                Some(Message::Text(event.to_string().into()))
            },
            result = pending.next(), if !pending.is_empty() => result.and_then(rpc_reply),
            message = input.next() => match message {
                Some(Ok(message @ (Message::Text(_) | Message::Binary(_)))) => {
                    missed_heartbeats = 0;
                    if !(context.touch)() { break; }
                    match parse_business_request(&message.into_data()) {
                        Ok(request) => {
                            let ids = websocket_reply_ids(&request);
                            let batch = request.is_array();
                            if pending.len() >= 16 {
                                rpc_reply(websocket_rpc_error(ids, batch, wire::BUSY))
                            } else {
                                let dispatched = (context.dispatch)(request);
                                pending.push(async move {
                                    match dispatched.await {
                                        Ok(response) => response,
                                        Err(error) => websocket_rpc_error(ids, batch, error.code),
                                    }
                                });
                                None
                            }
                        }
                        Err(error) => rpc_reply(error),
                    }
                }
                Some(Ok(Message::Pong(_))) => {
                    missed_heartbeats = 0;
                    if !(context.touch)() { break; }
                    None
                }
                Some(Ok(Message::Ping(bytes))) => {
                    missed_heartbeats = 0;
                    if !(context.touch)() { break; }
                    Some(Message::Pong(bytes))
                }
                Some(Ok(Message::Close(_))) | None => { closing = true; break; }
                Some(Err(_)) => { eprintln!("webui: websocket input rejected or disconnected"); closing = true; break; }
            },
            _ = heartbeat.tick() => {
                if missed_heartbeats >= 2 {
                    eprintln!("webui: websocket heartbeat timed out; closing 1011");
                    closing = true;
                    Some(Message::Close(Some(CloseFrame {
                        code: 1011,
                        reason: "heartbeat timeout".into(),
                    })))
                } else {
                    missed_heartbeats += 1;
                    Some(Message::Ping(Bytes::new()))
                }
            },
        };
        if let Some(message) = outgoing {
            // A slow socket cannot prevent EOF or shutdown cleanup indefinitely.
            let write_failed = tokio::select! {
                _ = context.stop.cancelled() => None,
                _ = context.closed.cancelled() => None,
                result = tokio::time::timeout(WRITE_TIMEOUT, output.send(message)) => {
                    Some(!matches!(result, Ok(Ok(()))))
                }
            };
            match write_failed {
                Some(false) => {}
                Some(true) => {
                    eprintln!("webui: websocket write timed out or failed");
                    closing = true;
                    break;
                }
                None => break,
            }
            if closing {
                break;
            }
        }
    }
    // Dropping futures removes pending entries, not the authenticated session.
    drop(pending);
    // Never let a server-initiated transport teardown look like an unexplained
    // 1005 to the browser: send one explicit going-away frame, then close.
    if !closing {
        let close = Message::Close(Some(CloseFrame {
            code: 1001,
            reason: "bridge closing".into(),
        }));
        let _ = tokio::time::timeout(Duration::from_millis(250), output.send(close)).await;
    }
    let _ = tokio::time::timeout(Duration::from_millis(250), output.close()).await;
}

#[cfg(test)]
mod heartbeat_tests {
    use super::{WEBSOCKET_HEARTBEAT_MAX, WEBSOCKET_HEARTBEAT_MIN, websocket_heartbeat_period};
    use std::time::Duration;

    #[test]
    fn websocket_heartbeat_period_is_bounded_for_long_lived_subscriptions() {
        assert_eq!(
            websocket_heartbeat_period(Duration::from_secs(1800)),
            WEBSOCKET_HEARTBEAT_MAX
        );
        assert_eq!(
            websocket_heartbeat_period(Duration::from_secs(10)),
            Duration::from_secs(5)
        );
        assert_eq!(
            websocket_heartbeat_period(Duration::from_secs(1)),
            WEBSOCKET_HEARTBEAT_MIN
        );
        assert_eq!(
            websocket_heartbeat_period(Duration::ZERO),
            WEBSOCKET_HEARTBEAT_MIN
        );
    }
}
async fn reap_sessions(app: Arc<App>) {
    let period = (app.ttl / 2)
        .min(Duration::from_secs(30))
        .max(Duration::from_millis(100));
    let mut interval = tokio::time::interval(period);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _ = app.bridge.stop.cancelled() => break,
            _ = interval.tick() => {}
        }
        let _logins = app.logins.lock().await;
        if app.expire_sessions().await.is_err() {
            return;
        }
    }
}
#[cfg(unix)]
fn protocol_stdout() -> std::io::Result<std::fs::File> {
    use std::os::fd::AsFd;
    Ok(std::fs::File::from(
        std::io::stdout().as_fd().try_clone_to_owned()?,
    ))
}
#[cfg(windows)]
fn protocol_stdout() -> std::io::Result<std::fs::File> {
    use std::os::windows::io::AsHandle;
    Ok(std::fs::File::from(
        std::io::stdout().as_handle().try_clone_to_owned()?,
    ))
}
fn start_stdio(
    stop: CancellationToken,
) -> (Arc<Bridge>, mpsc::Receiver<Result<Vec<u8>, FrameError>>) {
    let (input_send, input) = mpsc::channel(16);
    let (output, mut output_receive) = mpsc::channel::<OutputFrame>(QUEUE_LIMIT);
    // OS threads avoid Tokio runtime shutdown waiting forever for blocking stdin
    // when the core keeps stdin open after plugin.shutdown. No Tokio blocking pool.
    std::thread::spawn(move || {
        let mut reader = BufReader::new(std::io::stdin());
        loop {
            match read_frame(&mut reader) {
                Ok(Some(frame)) => {
                    if input_send.blocking_send(Ok(frame)).is_err() {
                        break;
                    }
                }
                Ok(None) => break,
                Err(error) => {
                    let _ = input_send.blocking_send(Err(error));
                    break;
                }
            }
        }
    });
    let writer_stop = stop.clone();
    std::thread::spawn(move || {
        // A duplicated OS handle avoids holding the global stdout lock while a
        // pipe is blocked, which would otherwise also block process-exit flushing.
        let Ok(mut writer) = protocol_stdout() else {
            writer_stop.cancel();
            return;
        };
        while let Some(frame) = output_receive.blocking_recv() {
            let result = writer
                .write_all(&frame.bytes)
                .and_then(|_| writer.flush())
                .map_err(|_| ());
            let failed = result.is_err();
            let _ = frame.flushed.send(result);
            if failed {
                writer_stop.cancel();
                break;
            }
        }
    });
    (Bridge::new(output, stop), input)
}
async fn initialize(
    bridge: &Bridge,
    input: &mut mpsc::Receiver<Result<Vec<u8>, FrameError>>,
    expected_instance: Option<Uuid>,
) -> anyhow::Result<(Initialize, IngressConfig, [u8; 32], TcpListener)> {
    let first = tokio::select! {
        _ = bridge.stop.cancelled() => return Err(anyhow::anyhow!("initialization transport closed")),
        result = tokio::time::timeout(REQUEST_TIMEOUT, input.recv()) => result
            .map_err(|_| anyhow::anyhow!("initialization timed out"))?
            .ok_or_else(|| anyhow::anyhow!("initialization input closed"))?,
    };
    let frame = first.map_err(|error| {
        match error {
            FrameError::TooLarge => eprintln!("webui: initialization frame exceeds limit"),
            _ => eprintln!("webui: initialization input failed or was truncated"),
        }
        anyhow::anyhow!("initialization frame rejected")
    })?;
    let value: Value = match crate::strict_json::parse(&frame) {
        Ok(value) => value,
        Err(_) => {
            let _ = bridge
                .write(wire::failure(
                    Value::Null,
                    RpcError::new(-32700, "parse error"),
                ))
                .await;
            return Err(anyhow::anyhow!("initialization JSON rejected"));
        }
    };
    let id = value
        .get("id")
        .filter(|id| wire::valid_id(id))
        .cloned()
        .unwrap_or(Value::Null);
    let checked = async {
        if wire::validate_request(&value).is_err()
            || value.get("id").is_none()
            || value.get("method").and_then(Value::as_str) != Some("plugin.initialize")
            || value.get("result").is_some()
            || value.get("error").is_some()
        {
            return Err(RpcError::new(
                -32600,
                "first frame must be plugin.initialize request",
            ));
        }
        let invalid_init = || RpcError::invalid_params("invalid initialize parameters");
        let params = value
            .get("params")
            .filter(|params| params.is_object())
            .ok_or_else(invalid_init)?;
        let init: Initialize =
            serde_json::from_value(params.clone()).map_err(|_| invalid_init())?;
        if expected_instance.is_some_and(|expected| init.plugin_instance != expected) {
            return Err(RpcError::invalid_params(
                "initialize plugin instance mismatch",
            ));
        }
        let config = IngressConfig::parse(init.config.clone())?;
        let token = std::env::var(&config.token_env).map_err(|_| {
            RpcError::invalid_params("configured authentication token is unavailable")
        })?;
        let hash = token_digest(&token).ok_or_else(|| {
            RpcError::invalid_params("configured authentication token is invalid")
        })?;
        drop(token);
        let listener = TcpListener::bind((config.bind.as_str(), config.port))
            .await
            .map_err(|_| RpcError::new(-32603, "web ingress listener could not bind"))?;
        Ok((init, config, hash, listener))
    }
    .await;
    match checked {
        Ok((init, config, hash, listener)) => {
            let address = listener
                .local_addr()
                .map_err(|_| anyhow::anyhow!("listener address unavailable"))?;
            let ready = PluginReady {
                plugin_type: "access".into(),
                endpoint: format!("http://{address}"),
                authentication: "configured_token".into(),
            };
            bridge.write(wire::success(id, json!(ready))).await?;
            Ok((init, config, hash, listener))
        }
        Err(error) => {
            let _ = bridge.write(wire::failure(id, error)).await;
            Err(anyhow::anyhow!("managed initialization rejected"))
        }
    }
}
async fn finish_task(mut task: JoinHandle<()>) {
    if tokio::time::timeout(Duration::from_secs(2), &mut task)
        .await
        .is_err()
    {
        task.abort();
        let _ = task.await;
    }
}
/// Compiled assets are immutable for the lifetime of the binary. Prepare both
/// representations and their strong validators before accepting requests.
struct AssetRepresentation {
    body: Bytes,
    etag: Option<HeaderValue>,
}

impl AssetRepresentation {
    fn new(body: Bytes, cacheable: bool) -> Self {
        let etag = if cacheable {
            HeaderValue::try_from(format!("\"{:x}\"", Sha256::digest(&body))).ok()
        } else {
            None
        };
        Self { body, etag }
    }
}

struct PreparedAsset {
    content_type: &'static str,
    cache_control: HeaderValue,
    identity: AssetRepresentation,
    gzip: Option<AssetRepresentation>,
}

impl PreparedAsset {
    fn new(asset: &StaticAsset) -> Self {
        Self::from_bytes(asset.path != "/", asset.content_type, asset.body.as_bytes())
    }

    fn from_bytes(cacheable: bool, content_type: &'static str, raw: &'static [u8]) -> Self {
        let body = Bytes::from_static(raw);
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        let gzip = encoder
            .write_all(&body)
            .and_then(|()| encoder.finish())
            .ok()
            .map(|bytes| AssetRepresentation::new(bytes.into(), cacheable));
        Self {
            content_type,
            cache_control: HeaderValue::from_static(if cacheable {
                "no-cache"
            } else {
                "no-store"
            }),
            identity: AssetRepresentation::new(body, cacheable),
            gzip,
        }
    }

    fn from_bytes_raw(
        cache_control: &'static str,
        content_type: &'static str,
        raw: &'static [u8],
    ) -> Self {
        let body = Bytes::from_static(raw);
        Self {
            content_type,
            cache_control: HeaderValue::from_static(cache_control),
            identity: AssetRepresentation::new(body, true),
            gzip: None,
        }
    }
}

/// RFC 9110 qvalue is a decimal in [0, 1] with at most three fractional digits.
/// Keep integer thousandths, not floats (which accept extra syntax and round).
fn quality(value: &str) -> Option<u16> {
    let (whole, fraction) = value.split_once('.').unwrap_or((value, ""));
    if fraction.len() > 3 || !fraction.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    match whole {
        "0" => Some(
            fraction
                .bytes()
                .zip([100, 10, 1])
                .map(|(b, scale)| u16::from(b - b'0') * scale)
                .sum(),
        ),
        "1" if fraction.bytes().all(|byte| byte == b'0') => Some(1000),
        _ => None,
    }
}

fn coding_quality(entry: &str) -> Option<(&str, u16)> {
    let entry = entry.trim_ascii();
    let Some((coding, weight)) = entry.split_once(';') else {
        return Some((entry, 1000));
    };
    let (name, value) = weight.trim_ascii().split_once('=')?;
    if !name.eq_ignore_ascii_case("q") {
        return None;
    }
    Some((coding.trim_ascii_end(), quality(value)?))
}

fn accepted_qualities(request: &HeaderMap) -> (u16, u16) {
    let mut identity = None;
    let mut gzip = None;
    let mut wildcard = None;
    for field in request.get_all(header::ACCEPT_ENCODING) {
        for entry in field.as_bytes().split(|&byte| byte == b',') {
            let Some((coding, q)) = std::str::from_utf8(entry).ok().and_then(coding_quality) else {
                continue;
            };
            let slot =
                if coding.eq_ignore_ascii_case("gzip") || coding.eq_ignore_ascii_case("x-gzip") {
                    &mut gzip
                } else if coding.eq_ignore_ascii_case("identity") {
                    &mut identity
                } else if coding == "*" {
                    &mut wildcard
                } else {
                    continue;
                };
            *slot = Some(slot.unwrap_or(0).max(q));
        }
    }
    // Prefer identity when the field is absent or empty. Explicit entries win
    // over the wildcard; only *;q=0 changes the default identity quality.
    let identity = identity.unwrap_or(if wildcard == Some(0) { 0 } else { 1000 });
    (identity, gzip.or(wildcard).unwrap_or(0))
}

/// RFC 9110 weak comparison ignores W/. Quoted opaque tags can contain commas
/// and obs-text, so split only on unquoted commas and compare the raw bytes.
fn if_none_match_hits(headers: &HeaderMap, etag: &HeaderValue) -> bool {
    let fields = headers.get_all(header::IF_NONE_MATCH);
    let mut values = fields.iter();
    let Some(first) = values.next() else {
        return false;
    };
    if first.as_bytes().trim_ascii() == b"*" && values.next().is_none() {
        return true;
    }
    fields.iter().any(|field| {
        let mut quoted = false;
        field
            .as_bytes()
            .split(|&byte| {
                if byte == b'"' {
                    quoted = !quoted;
                }
                byte == b',' && !quoted
            })
            .any(|tag| {
                let tag = tag.trim_ascii();
                tag.strip_prefix(b"W/").unwrap_or(tag) == etag.as_bytes()
            })
    })
}

fn compiled_asset_response(asset: &PreparedAsset, request: &HeaderMap) -> Response {
    let (identity_q, gzip_q) = accepted_qualities(request);
    let selected = match &asset.gzip {
        Some(gzip) if gzip_q != 0 && gzip_q >= identity_q => Some((gzip, true)),
        _ if identity_q != 0 => Some((&asset.identity, false)),
        _ => None,
    };
    let mut response = if let Some((representation, gzipped)) = selected {
        let mut response = if representation
            .etag
            .as_ref()
            .is_some_and(|etag| if_none_match_hits(request, etag))
        {
            // Suppress Axum's automatic Content-Length: 0 on conditional HEAD.
            // A 304 may omit the length, but must not advertise the empty body as
            // the selected representation's length.
            let empty = axum::body::Body::from_stream(futures_util::stream::empty::<
                Result<Bytes, std::convert::Infallible>,
            >());
            (StatusCode::NOT_MODIFIED, empty).into_response()
        } else {
            let mut response = (
                [(header::CONTENT_TYPE, asset.content_type)],
                representation.body.clone(),
            )
                .into_response();
            if gzipped {
                response
                    .headers_mut()
                    .insert(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
            }
            response
        };
        if let Some(etag) = &representation.etag {
            response.headers_mut().insert(header::ETAG, etag.clone());
        }
        response
    } else {
        StatusCode::NOT_ACCEPTABLE.into_response()
    };
    let cache_control = if selected.is_some() {
        asset.cache_control.clone()
    } else {
        HeaderValue::from_static("no-cache")
    };
    let headers = response.headers_mut();
    headers.insert(header::CACHE_CONTROL, cache_control);
    headers.insert(header::VARY, HeaderValue::from_static("Accept-Encoding"));
    response
}

fn public_router<S: Clone + Send + Sync + 'static>(
    mut router: Router<S>,
    assets: &'static [StaticAsset],
) -> Router<S> {
    for asset in assets {
        let path = asset.path;
        let asset = Arc::new(PreparedAsset::new(asset));
        // Axum's GET route also handles HEAD, retaining the selected GET
        // representation headers (including length) while stripping its body.
        router = router.route(
            path,
            get(move |request: HeaderMap| async move { compiled_asset_response(&asset, &request) }),
        );
    }
    let cmaps: Arc<HashMap<&'static str, PreparedAsset>> = Arc::new(
        crate::assets::PDFJS_CMAPS
            .iter()
            .filter_map(|asset| {
                asset
                    .path
                    .strip_prefix("/static/vendor/pdfjs/cmaps/")
                    .map(|name| {
                        (
                            name,
                            PreparedAsset::from_bytes(true, asset.content_type, asset.body),
                        )
                    })
            })
            .collect(),
    );
    router = router.route(
        "/static/vendor/pdfjs/cmaps/{name}",
        get(
            move |axum::extract::Path(name): axum::extract::Path<String>, request: HeaderMap| {
                let cmaps = cmaps.clone();
                async move {
                    match cmaps.get(name.as_str()) {
                        Some(asset) => compiled_asset_response(asset, &request),
                        None => StatusCode::NOT_FOUND.into_response(),
                    }
                }
            },
        ),
    );
    static PREPARED_FONTS: [std::sync::OnceLock<PreparedAsset>; crate::assets::WEB_FONTS.len()] =
        [const { std::sync::OnceLock::new() }; crate::assets::WEB_FONTS.len()];
    router =
        router.route(
            "/static/fonts/{name}",
            get(
                move |axum::extract::Path(name): axum::extract::Path<String>,
                      request: HeaderMap| async move {
                    let Some(index) = crate::assets::WEB_FONTS.iter().position(|asset| {
                        asset.path.strip_prefix("/static/fonts/") == Some(name.as_str())
                    }) else {
                        return StatusCode::NOT_FOUND.into_response();
                    };
                    let asset = PREPARED_FONTS[index].get_or_init(|| {
                        let raw = &crate::assets::WEB_FONTS[index];
                        PreparedAsset::from_bytes_raw(
                            "public, max-age=604800",
                            raw.content_type,
                            raw.body,
                        )
                    });
                    compiled_asset_response(asset, &request)
                },
            ),
        );
    router
        .layer(axum::middleware::map_response(response_headers))
        .layer(DefaultBodyLimit::max(wire::MAX_FRAME_BYTES))
}

pub async fn run_cli(assets: &'static [StaticAsset]) -> anyhow::Result<()> {
    let mut args = std::env::args_os().skip(1);
    match args.next().as_deref() {
        None => run(assets).await,
        #[cfg(any(target_os = "linux", windows))]
        Some(flag) if flag == "--workbench-connect" => workbench::run(assets, args).await,
        _ => anyhow::bail!("invalid startup mode"),
    }
}

/// Run only as a child of the core plugin host, using its selected control transport.
pub async fn run(assets: &'static [StaticAsset]) -> anyhow::Result<()> {
    let use_loopback = loopback::selected(std::env::var_os(wire::loopback::ENV).as_deref())?;
    #[cfg(any(target_os = "linux", windows))]
    let workspace_endpoint = std::env::var_os("PA_CORE_WORKSPACE_SOCKET")
        .map(|path| workbench::checked_endpoint(path.into()))
        .transpose()?;
    let stop = CancellationToken::new();
    let _stop_on_drop = stop.clone().drop_guard();
    let (bridge, mut input, instance, transport_task) = if use_loopback {
        let (bridge, input, instance, task) = loopback::start(stop.clone()).await?;
        (bridge, input, Some(instance), Some(task))
    } else {
        let (bridge, input) = start_stdio(stop.clone());
        (bridge, input, None, None)
    };
    let initialized = initialize(&bridge, &mut input, instance).await;
    let result = match initialized {
        Ok(initialized) => {
            serve_managed(
                assets,
                initialized,
                bridge.clone(),
                input,
                #[cfg(any(target_os = "linux", windows))]
                workspace_endpoint,
            )
            .await
        }
        Err(error) => Err(error),
    };
    bridge.disconnect();
    if let Some(task) = transport_task {
        finish_task(task).await;
    }
    result
}

async fn serve_managed(
    assets: &'static [StaticAsset],
    (init, config, token_hash, listener): (Initialize, IngressConfig, [u8; 32], TcpListener),
    bridge: Arc<Bridge>,
    input: mpsc::Receiver<Result<Vec<u8>, FrameError>>,
    #[cfg(any(target_os = "linux", windows))] workspace_endpoint: Option<workbench::Endpoint>,
) -> anyhow::Result<()> {
    let stop = bridge.stop.clone();
    #[cfg(any(target_os = "linux", windows))]
    if let Some(endpoint) = workspace_endpoint {
        let pipe_bridge = bridge.clone();
        let lifetime = tokio::spawn(async move {
            let mut input = input;
            while let Some(frame) = tokio::select! {
                biased;
                _ = pipe_bridge.stop.cancelled() => None,
                frame = input.recv() => frame,
            } {
                let Ok(frame) = frame else { break };
                let Ok(value) = crate::strict_json::parse(&frame) else {
                    break;
                };
                if wire::validate_request(&value).is_err() {
                    break;
                }
                if let Some(id) = value.get("id") {
                    let is_shutdown = value["method"] == "plugin.shutdown";
                    let response = if is_shutdown {
                        wire::success(id.clone(), json!({}))
                    } else {
                        wire::failure(id.clone(), RpcError::new(-32601, "method not found"))
                    };
                    if pipe_bridge.write(response).await.is_err() || is_shutdown {
                        break;
                    }
                } else if value["method"] == "plugin.shutdown" {
                    break;
                }
            }
            pipe_bridge.disconnect();
        });
        let result = workbench::serve(
            assets,
            listener,
            endpoint,
            init.core_version,
            token_hash,
            config,
            init.max_clients,
            stop,
        )
        .await;
        bridge.disconnect();
        finish_task(lifetime).await;
        return result;
    }
    let app = Arc::new(App {
        bridge: bridge.clone(),
        sessions: Mutex::new(HashMap::new()),
        logins: tokio::sync::Mutex::new(HashSet::new()),
        login_limiter: Mutex::new(LoginLimiter::standard()),
        trusted_proxies: config.trusted_proxies,
        token_hash,
        ttl: Duration::from_secs(config.idle_timeout_seconds),
        max_clients: init.max_clients,
        core_version: init.core_version,
        operations: Arc::new(Semaphore::new(QUEUE_LIMIT)),
    });
    let router = public_router(
        Router::new()
            .route("/healthz", get(health))
            .route("/version", get(version))
            .route("/api/login", post(login))
            .route("/api/logout", post(logout))
            .route("/rpc", post(rpc))
            .route("/ws", get(ws)),
        assets,
    )
    .with_state(app.clone());
    let server_stop = stop.clone();
    let mut server = tokio::spawn(async move {
        let shutdown = server_stop.clone();
        if axum::serve(
            listener,
            router.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(shutdown.cancelled_owned())
        .await
        .is_err()
        {
            eprintln!("webui: HTTP server stopped unexpectedly");
        }
        server_stop.cancel();
    });
    let mut reader = tokio::spawn(protocol_reader(input, app.clone()));
    let mut reaper = tokio::spawn(reap_sessions(app.clone()));
    // A crashed worker must not strand a listener or an instance allocation.
    let completed = tokio::select! {
        _ = stop.cancelled() => 0,
        _ = &mut reader => 1,
        _ = &mut reaper => 2,
        _ = &mut server => 3,
    };
    bridge.disconnect();
    for (_, session) in app.sessions.lock().unwrap().drain() {
        session.closed.cancel();
    }
    // Core owns instance-wide reclamation once this managed process exits.
    if completed != 1 {
        finish_task(reader).await;
    }
    if completed != 2 {
        finish_task(reaper).await;
    }
    if completed != 3 {
        finish_task(server).await;
    }
    Ok(())
}

#[cfg(test)]
#[path = "../tests/unit/static_http.rs"]
mod asset_cache_tests;
#[cfg(test)]
#[path = "../tests/unit/mod.rs"]
mod tests;
