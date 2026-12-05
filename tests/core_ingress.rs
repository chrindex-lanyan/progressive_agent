//! End-to-end integration tests for the managed debug ingress.
//!
//! Every test owns a private temporary directory, writes its own configuration and
//! starts the real progressive-agent binary, which in turn starts the real webui
//! binary. Network traffic stays on loopback: the ephemeral ingress port and,
//! when a model is needed, a test-owned mock. Credentials are synthetic and
//! injected explicitly. No fixed port, real credential, shared data directory
//! or production fault switch is used.

mod support;

use std::{
    fs,
    io::{BufRead, BufReader},
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    sync::{
        Arc, Mutex,
        mpsc::{self, Receiver, RecvTimeoutError},
    },
    time::{Duration, Instant},
};

use futures_util::{SinkExt, StreamExt};
use progressive_agent::wire::CONFLICT;
use reqwest::{
    StatusCode,
    header::{CONTENT_TYPE, COOKIE, HeaderMap, ORIGIN, SET_COOKIE},
};
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream,
    tungstenite::{ClientRequestBuilder, Error as WsError, Message, http::Uri},
};
use uuid::Uuid;

/// Token variable used by every test; the core child never inherits a real value.
const TOKEN_ENV: &str = "PA_DEBUG_UI_TOKEN";
/// Bounded readiness wait. The core itself allows its plugin ten seconds.
const READY_TIMEOUT: Duration = Duration::from_secs(10);
/// Bound applied to every HTTP exchange and websocket frame.
const IO_TIMEOUT: Duration = Duration::from_secs(10);
/// Bound applied when a test expects the core to exit on its own.
const EXIT_TIMEOUT: Duration = Duration::from_secs(15);
/// Upper bound on retained stderr lines: enough for diagnosis, never unbounded.
const MAX_LOG_LINES: usize = 4000;
/// Upper bound on one retained stderr line.
const MAX_LOG_CHARS: usize = 2048;

/// The configuration surface these tests intentionally vary.
#[derive(Clone, Copy)]
struct CoreConfig {
    max_clients: usize,
    restart_attempts: u32,
    idle_timeout_seconds: u64,
    port: u16,
}

impl Default for CoreConfig {
    fn default() -> Self {
        Self {
            max_clients: 1,
            restart_attempts: 0,
            idle_timeout_seconds: 1800,
            port: 0,
        }
    }
}

/// A per-test credential that is never a real one.
fn new_token() -> String {
    format!("pa-core-ingress-test-{}", Uuid::new_v4())
}

/// Writes the TOML configuration next to a freshly created workspace directory.
///
/// data_dir deliberately does not exist: the storage layer must create it with
/// private permissions. The plugin executable path is escaped through
/// serde_json::to_string so it is safe as a TOML basic string.
fn write_config(root: &Path, options: CoreConfig) -> PathBuf {
    fs::create_dir_all(root.join("workspace")).expect("workspace directory must be creatable");
    let command = serde_json::to_string(&support::ingress::executable())
        .expect("webui path must encode as a TOML string");
    let text = format!(
        "data_dir = \"data\"\n\
         workspace_dir = \"workspace\"\n\
         max_clients = {}\n\
         log_level = \"info\"\n\
         \n\
         [ingress]\n\
         name = \"webui\"\n\
         command = {command}\n\
         restart_attempts = {}\n\
         startup_timeout_ms = 10000\n\
         shutdown_timeout_ms = 3000\n\
         \n\
         [ingress.config]\n\
         bind = \"127.0.0.1\"\n\
         port = {}\n\
         token_env = \"{TOKEN_ENV}\"\n\
         idle_timeout_seconds = {}\n",
        options.max_clients, options.restart_attempts, options.port, options.idle_timeout_seconds,
    );
    let path = root.join("core.toml");
    fs::write(&path, text).expect("configuration must be writable");
    path
}

/// Extracts the endpoint from the core readiness log line.
///
/// The line is: core initialized; endpoint=http://127.0.0.1:<port>; ...
/// Only the plain string split is needed. A loopback address is required here.
fn parse_endpoint(line: &str) -> Option<String> {
    let rest = line.split("endpoint=").nth(1)?;
    let endpoint = rest.split(';').next()?.trim();
    let port = endpoint.strip_prefix("http://127.0.0.1:")?;
    let port = port.parse::<u16>().ok()?;
    if port == 0 {
        return None;
    }
    Some(endpoint.to_owned())
}

fn truncate_log_line(line: &str) -> String {
    if line.chars().count() <= MAX_LOG_CHARS {
        return line.to_owned();
    }
    line.chars().take(MAX_LOG_CHARS).collect()
}

/// A core process owned by one test.
///
/// Stderr is drained by a dedicated OS thread (a bounded ring of lines is retained)
/// so a chatty core can never block on a full pipe. Drop always kills and reaps the
/// process: it asks for a graceful SIGTERM first, then falls back to SIGKILL, and
/// finally waits for the reader thread to observe EOF.
struct CoreProcess {
    child: Option<Child>,
    logs: Arc<Mutex<Vec<String>>>,
    ready: Receiver<String>,
    reader: Option<std::thread::JoinHandle<()>>,
    token: String,
}

impl CoreProcess {
    /// Spawns the core with a cleared environment: only PATH (if present) and the
    /// per-test token are visible. asserted_token is the string that must never
    /// appear in stderr.
    fn spawn(config: &Path, token: Option<&str>, asserted_token: &str) -> Self {
        let mut command = Command::new(env!("CARGO_BIN_EXE_progressive-agent"));
        command
            .arg("--legacy-single-workspace")
            .arg("--config")
            .arg(config)
            .env_clear()
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        if let Some(path) = std::env::var_os("PATH") {
            command.env("PATH", path);
        }
        if let Some(token) = token {
            command.env(TOKEN_ENV, token);
        }
        let mut child = command
            .spawn()
            .expect("progressive-agent binary must spawn");
        let stderr = child.stderr.take().expect("core stderr must be piped");
        let logs = Arc::new(Mutex::new(Vec::<String>::new()));
        let reader_logs = Arc::clone(&logs);
        let (ready_tx, ready) = mpsc::channel::<String>();
        let reader = std::thread::spawn(move || {
            let mut reader = BufReader::new(stderr);
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
                let line = line.trim_end_matches(['\r', '\n']);
                // Every reported endpoint is forwarded: a bounded plugin restart
                // publishes a replacement address that a test may need to observe.
                if let Some(endpoint) = parse_endpoint(line) {
                    let _ = ready_tx.send(endpoint);
                }
                let mut logs = reader_logs
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if logs.len() < MAX_LOG_LINES {
                    logs.push(truncate_log_line(line));
                }
            }
        });
        Self {
            child: Some(child),
            logs,
            ready,
            reader: Some(reader),
            token: asserted_token.to_owned(),
        }
    }

    fn logs_text(&self) -> String {
        self.logs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .join("\n")
    }

    fn try_wait_status(&mut self) -> Option<ExitStatus> {
        let child = self.child.as_mut()?;
        child.try_wait().ok().flatten()
    }

    /// Waits up to ten seconds for the readiness line and returns its endpoint.
    fn wait_ready(&mut self) -> String {
        let deadline = Instant::now() + READY_TIMEOUT;
        loop {
            let now = Instant::now();
            if now >= deadline {
                panic!(
                    "core did not report readiness within {READY_TIMEOUT:?}; stderr:\n{}",
                    self.logs_text()
                );
            }
            let wait = (deadline - now).min(Duration::from_millis(100));
            match self.ready.recv_timeout(wait) {
                Ok(endpoint) => {
                    assert!(
                        self.try_wait_status().is_none(),
                        "core exited right after reporting readiness; stderr:\n{}",
                        self.logs_text()
                    );
                    return endpoint;
                }
                Err(RecvTimeoutError::Timeout) => {
                    if let Some(status) = self.try_wait_status() {
                        panic!(
                            "core exited before reporting readiness ({status}); stderr:\n{}",
                            self.logs_text()
                        );
                    }
                }
                Err(RecvTimeoutError::Disconnected) => {
                    let status = self.child.as_mut().and_then(|child| child.wait().ok());
                    panic!(
                        "core stderr closed before readiness (status {status:?}); stderr:\n{}",
                        self.logs_text()
                    );
                }
            }
        }
    }

    /// Waits for the endpoint published by a restarted plugin instance.
    #[cfg(target_os = "linux")]
    fn wait_next_endpoint(&mut self, limit: Duration) -> String {
        match self.ready.recv_timeout(limit) {
            Ok(endpoint) => endpoint,
            Err(_) => panic!(
                "core did not report a replacement endpoint within {limit:?}; stderr:\n{}",
                self.logs_text()
            ),
        }
    }

    /// Bounded wait for the process to exit, without killing it.
    fn wait_exit(&mut self, limit: Duration) -> ExitStatus {
        let deadline = Instant::now() + limit;
        loop {
            if let Some(status) = self.try_wait_status() {
                return status;
            }
            if Instant::now() >= deadline {
                panic!(
                    "core did not exit within {limit:?}; stderr:\n{}",
                    self.logs_text()
                );
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    /// Sends SIGTERM through the system kill command to the still-live child only.
    #[cfg(unix)]
    fn terminate_and_wait(&mut self, limit: Duration) -> ExitStatus {
        let pid = self
            .child
            .as_ref()
            .expect("core child must be alive before signalling")
            .id();
        let sent = Command::new("kill")
            .arg("-TERM")
            .arg(pid.to_string())
            .status()
            .map(|status| status.success())
            .unwrap_or(false);
        if !sent {
            let _ = self
                .child
                .as_mut()
                .expect("core child must be alive before signalling")
                .kill();
        }
        self.wait_exit(limit)
    }

    #[cfg(unix)]
    fn is_running(&mut self) -> bool {
        self.try_wait_status().is_none()
    }

    #[cfg(target_os = "linux")]
    fn pid(&self) -> u32 {
        self.child
            .as_ref()
            .expect("core child must be alive to read its pid")
            .id()
    }

    /// Gracefully stops the process (SIGTERM) and reaps it; safe to call twice.
    fn stop(&mut self) {
        self.stop_inner();
    }

    fn stop_inner(&mut self) {
        if let Some(mut child) = self.child.take() {
            let already_exited = matches!(child.try_wait(), Ok(Some(_)));
            if already_exited {
                let _ = child.wait();
            } else {
                #[cfg(unix)]
                {
                    let pid = child.id().to_string();
                    let signalled = Command::new("kill")
                        .arg("-TERM")
                        .arg(pid)
                        .status()
                        .map(|status| status.success())
                        .unwrap_or(false);
                    if signalled {
                        let deadline = Instant::now() + Duration::from_secs(5);
                        loop {
                            match child.try_wait() {
                                Ok(Some(_)) => break,
                                Ok(None) if Instant::now() < deadline => {
                                    std::thread::sleep(Duration::from_millis(25));
                                }
                                _ => {
                                    let _ = child.kill();
                                    let _ = child.wait();
                                    break;
                                }
                            }
                        }
                    } else {
                        let _ = child.kill();
                        let _ = child.wait();
                    }
                }
                #[cfg(not(unix))]
                {
                    let _ = child.kill();
                    let _ = child.wait();
                }
            }
        }
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
    }

    fn assert_token_hidden(&self) {
        let logs = self.logs_text();
        assert!(
            !logs.contains(&self.token),
            "authentication token leaked into core stderr:\n{logs}"
        );
    }
}

impl Drop for CoreProcess {
    fn drop(&mut self) {
        // Never leave an owned core process behind, including on panic paths.
        self.stop_inner();
    }
}

/// One HTTP response with its headers and raw body.
struct HttpOutcome {
    status: StatusCode,
    headers: HeaderMap,
    body: Vec<u8>,
}

impl HttpOutcome {
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or_else(|error| {
            panic!(
                "response is not JSON (status {}, {} bytes): {error}; body={}",
                self.status,
                self.body.len(),
                self.text()
            )
        })
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    fn content_type(&self) -> String {
        self.headers
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_owned()
    }

    /// The first Set-Cookie header reduced to its name=value pair.
    fn set_cookie(&self) -> Option<String> {
        self.headers
            .get_all(SET_COOKIE)
            .iter()
            .next()
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.split(';').next())
            .map(|pair| pair.trim().to_owned())
            .filter(|pair| !pair.is_empty())
    }
}

/// A deliberately cookie-jar-free HTTP client: cookies are carried by hand.
struct Api {
    http: reqwest::Client,
    base: String,
}

impl Api {
    fn new(endpoint: &str) -> Self {
        let http = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("HTTP client must build");
        Self {
            http,
            base: endpoint.trim_end_matches('/').to_owned(),
        }
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base)
    }

    async fn get(&self, path: &str) -> HttpOutcome {
        self.execute(self.http.get(self.url(path))).await
    }

    async fn post(
        &self,
        path: &str,
        body: Option<&Value>,
        cookie: Option<&str>,
        origin: Option<&str>,
    ) -> HttpOutcome {
        let mut request = self.http.post(self.url(path));
        if let Some(body) = body {
            // Encode by hand so the harness never depends on reqwest's serde version.
            let bytes = serde_json::to_vec(body).expect("request body must serialize");
            request = request.header(CONTENT_TYPE, "application/json").body(bytes);
        }
        if let Some(cookie) = cookie {
            request = request.header(COOKIE, cookie);
        }
        if let Some(origin) = origin {
            request = request.header(ORIGIN, origin);
        }
        self.execute(request).await
    }

    async fn execute(&self, request: reqwest::RequestBuilder) -> HttpOutcome {
        let response = tokio::time::timeout(IO_TIMEOUT, request.send())
            .await
            .unwrap_or_else(|_| panic!("HTTP request timed out"))
            .expect("HTTP request failed");
        let status = response.status();
        let headers = response.headers().clone();
        let body = tokio::time::timeout(IO_TIMEOUT, response.bytes())
            .await
            .expect("HTTP response body timed out")
            .expect("HTTP response body failed")
            .to_vec();
        HttpOutcome {
            status,
            headers,
            body,
        }
    }

    async fn login(&self, token: &str, cookie: Option<&str>) -> HttpOutcome {
        self.post("/api/login", Some(&json!({"token": token})), cookie, None)
            .await
    }

    async fn logout(&self, cookie: Option<&str>) -> HttpOutcome {
        self.post("/api/logout", None, cookie, None).await
    }

    async fn rpc(&self, cookie: Option<&str>, request: &Value) -> HttpOutcome {
        self.post("/rpc", Some(request), cookie, None).await
    }

    async fn rpc_with_origin(
        &self,
        cookie: Option<&str>,
        request: &Value,
        origin: &str,
    ) -> HttpOutcome {
        self.post("/rpc", Some(request), cookie, Some(origin)).await
    }
}

type WsStream = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// Opens the websocket route with the session cookie and a same-origin Origin.
async fn ws_connect(endpoint: &str, cookie: &str, origin: &str) -> Result<WsStream, WsError> {
    let host = endpoint
        .strip_prefix("http://")
        .unwrap_or_else(|| panic!("endpoint is not an HTTP URL: {endpoint}"));
    let uri: Uri = format!("ws://{host}/ws")
        .parse()
        .unwrap_or_else(|error| panic!("invalid websocket URI: {error}"));
    let request = ClientRequestBuilder::new(uri)
        .with_header("Cookie", cookie)
        .with_header("Origin", origin);
    let (socket, _response) =
        tokio::time::timeout(IO_TIMEOUT, tokio_tungstenite::connect_async(request))
            .await
            .expect("websocket connection timed out")?;
    Ok(socket)
}

async fn ws_connect_ok(endpoint: &str, cookie: &str, origin: &str) -> WsClient {
    WsClient {
        socket: ws_connect(endpoint, cookie, origin)
            .await
            .unwrap_or_else(|error| panic!("websocket connection failed: {error}")),
    }
}

struct WsClient {
    socket: WsStream,
}

impl WsClient {
    /// Sends one request and waits for its response, skipping notifications.
    async fn call(&mut self, id: Value, method: &str, params: Value) -> Value {
        let payload = rpc_request(id.clone(), method, params).to_string();
        tokio::time::timeout(IO_TIMEOUT, self.socket.send(Message::text(payload)))
            .await
            .unwrap_or_else(|_| panic!("websocket send timed out"))
            .expect("websocket send failed");
        let deadline = Instant::now() + IO_TIMEOUT;
        loop {
            let now = Instant::now();
            assert!(
                now < deadline,
                "websocket response for id {id} did not arrive within {IO_TIMEOUT:?}"
            );
            let message = tokio::time::timeout(deadline - now, self.socket.next())
                .await
                .unwrap_or_else(|_| panic!("websocket receive timed out for id {id}"));
            match message {
                Some(Ok(Message::Text(text))) => {
                    let value: Value = serde_json::from_str(text.as_str())
                        .unwrap_or_else(|error| panic!("websocket payload was not JSON: {error}"));
                    if value.get("id") == Some(&id) {
                        return value;
                    }
                    // Notifications such as session.event carry no matching id.
                }
                Some(Ok(Message::Ping(_) | Message::Pong(_) | Message::Frame(_))) => {}
                Some(Ok(Message::Binary(bytes))) => {
                    panic!(
                        "unexpected binary websocket message ({} bytes)",
                        bytes.len()
                    )
                }
                Some(Ok(Message::Close(frame))) => {
                    panic!("websocket closed while waiting for id {id}: {frame:?}")
                }
                Some(Err(error)) => panic!("websocket read failed: {error}"),
                None => panic!("websocket stream ended while waiting for id {id}"),
            }
        }
    }

    async fn close(mut self) {
        let _ = tokio::time::timeout(Duration::from_secs(5), self.socket.close(None)).await;
    }
}

fn rpc_request(id: Value, method: &str, params: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})
}

fn rpc_notification(method: &str, params: Value) -> Value {
    json!({"jsonrpc": "2.0", "method": method, "params": params})
}

fn ok_result(response: &Value) -> &Value {
    assert!(
        response.get("error").is_none(),
        "unexpected JSON-RPC error: {response}"
    );
    response
        .get("result")
        .unwrap_or_else(|| panic!("missing JSON-RPC result: {response}"))
}

fn error_code(response: &Value) -> i64 {
    response["error"]["code"]
        .as_i64()
        .unwrap_or_else(|| panic!("missing JSON-RPC error code: {response}"))
}

/// Logs in a fresh client and returns its first Set-Cookie pair.
async fn login_cookie(api: &Api, token: &str) -> String {
    let outcome = api.login(token, None).await;
    assert_eq!(
        outcome.status,
        StatusCode::OK,
        "login failed: {}",
        outcome.text()
    );
    let cookie = outcome
        .set_cookie()
        .expect("login must return a session cookie");
    assert!(
        cookie.starts_with("pa_session="),
        "unexpected session cookie: {cookie}"
    );
    assert!(
        cookie.len() > "pa_session=".len(),
        "session cookie must carry an identifier: {cookie}"
    );
    cookie
}

async fn rpc_json(api: &Api, cookie: &str, request: &Value) -> Value {
    let outcome = api.rpc(Some(cookie), request).await;
    assert_eq!(
        outcome.status,
        StatusCode::OK,
        "unexpected RPC status {}; body: {}",
        outcome.status,
        outcome.text()
    );
    outcome.json()
}

async fn system_info(api: &Api, cookie: &str) -> Value {
    let response = rpc_json(
        api,
        cookie,
        &rpc_request(json!(900), "system.info", json!({})),
    )
    .await;
    ok_result(&response).clone()
}

#[cfg(unix)]
fn read_directory_text(path: &Path) -> String {
    let mut text = String::new();
    let entries =
        fs::read_dir(path).unwrap_or_else(|error| panic!("read {}: {error}", path.display()));
    let mut paths: Vec<PathBuf> = entries
        .map(|entry| entry.expect("directory entry").path())
        .collect();
    paths.sort();
    for entry in paths {
        if entry.is_file() {
            text.push_str(&fs::read_to_string(&entry).unwrap_or_default());
            text.push('\n');
        }
    }
    text
}

#[cfg(unix)]
fn assert_log_directory_has_content(path: &Path) {
    assert!(
        path.is_dir(),
        "log directory is missing: {}",
        path.display()
    );
    let entries =
        fs::read_dir(path).unwrap_or_else(|error| panic!("read {}: {error}", path.display()));
    assert!(
        entries.count() > 0,
        "log directory is empty: {}",
        path.display()
    );
}

#[tokio::test]
async fn single_client_health_auth_capacity_sessions_batch_origin_and_logout() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let token = new_token();
    let config = write_config(directory.path(), CoreConfig::default());
    assert!(
        !directory.path().join("data").exists(),
        "data_dir must be created by the storage layer, not by the test"
    );
    let mut core = CoreProcess::spawn(&config, Some(&token), &token);
    let endpoint = core.wait_ready();
    let api = Api::new(&endpoint);

    // Health, version and the bundled page are public.
    let health = api.get("/healthz").await;
    assert_eq!(
        health.status,
        StatusCode::OK,
        "health body: {}",
        health.text()
    );
    let health = health.json();
    assert_eq!(health["ready"], true);
    assert!(
        health["version"]
            .as_str()
            .is_some_and(|value| !value.is_empty())
    );

    let version = api.get("/version").await;
    assert_eq!(version.status, StatusCode::OK);
    let version = version.json();
    assert!(
        version["version"]
            .as_str()
            .is_some_and(|value| !value.is_empty())
    );
    assert_eq!(version["protocol"]["major"], 1);

    let page = api.get("/").await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(
        page.content_type().contains("text/html"),
        "page content type: {}",
        page.content_type()
    );
    let page = page.text();
    assert!(page.contains("<!DOCTYPE html>"));
    assert!(page.contains("Progressive Agent"));

    // Unauthenticated and wrongly authenticated requests are refused.
    let anonymous = api
        .rpc(None, &rpc_request(json!(1), "system.info", json!({})))
        .await;
    assert_eq!(anonymous.status, StatusCode::UNAUTHORIZED);
    let wrong = api.login("definitely-not-the-configured-token", None).await;
    assert_eq!(wrong.status, StatusCode::UNAUTHORIZED);
    assert!(wrong.set_cookie().is_none());

    let cookie = login_cookie(&api, &token).await;

    // Repeating the login with the same cookie does not consume a second slot.
    let repeated = api.login(&token, Some(cookie.as_str())).await;
    assert_eq!(
        repeated.status,
        StatusCode::OK,
        "repeat login body: {}",
        repeated.text()
    );
    assert_eq!(repeated.set_cookie().as_deref(), Some(cookie.as_str()));

    // An independent second client is rejected at capacity.
    let second = api.login(&token, None).await;
    assert_eq!(second.status, StatusCode::TOO_MANY_REQUESTS);
    assert!(second.set_cookie().is_none());

    let info = system_info(&api, &cookie).await;
    assert_eq!(info["active_clients"], 1);
    assert_eq!(info["max_clients"], 1);
    assert_eq!(info["ready"], true);
    assert!(
        info["capabilities"].as_array().is_some_and(|capabilities| {
            capabilities
                .iter()
                .any(|capability| capability.as_str() == Some("session.create"))
        }),
        "system.info must advertise session.create: {info}"
    );

    // The same cookie may use the websocket route; it is still one logical client.
    let origin = endpoint.clone();
    let mut socket = ws_connect_ok(&endpoint, &cookie, &origin).await;
    let ws_info = socket.call(json!(2), "system.info", json!({})).await;
    assert!(ws_info.get("error").is_none(), "websocket error: {ws_info}");
    assert_eq!(ws_info["result"]["active_clients"], 1);

    // Session creation is idempotent per operation_id and conflicts on changed
    // parameters.
    let operation_id = Uuid::new_v4();
    let create_request = rpc_request(
        json!(3),
        "session.create",
        json!({"operation_id": operation_id, "title": "core ingress"}),
    );
    let created = rpc_json(&api, &cookie, &create_request).await;
    let session = ok_result(&created).clone();
    let session_id = session["id"]
        .as_str()
        .expect("session id must be a string")
        .to_owned();
    assert_eq!(session["title"], "core ingress");

    // The create broadcast a session.event notification to this same logical
    // client; the next websocket call must skip it and still match its own id.
    let ws_after_create = socket.call(json!(12), "system.info", json!({})).await;
    assert!(
        ws_after_create.get("error").is_none(),
        "websocket error after session.event: {ws_after_create}"
    );
    assert_eq!(ws_after_create["result"]["active_clients"], 1);
    socket.close().await;

    // Closing the websocket neither invalidates nor duplicates the HTTP session.
    let after_ws = system_info(&api, &cookie).await;
    assert_eq!(after_ws["active_clients"], 1);

    let retried = rpc_json(
        &api,
        &cookie,
        &rpc_request(
            json!(4),
            "session.create",
            json!({"operation_id": operation_id, "title": "core ingress"}),
        ),
    )
    .await;
    assert_eq!(ok_result(&retried)["id"], session_id);

    let conflicting = rpc_json(
        &api,
        &cookie,
        &rpc_request(
            json!(5),
            "session.create",
            json!({"operation_id": operation_id, "title": "different parameters"}),
        ),
    )
    .await;
    assert_eq!(error_code(&conflicting), CONFLICT);

    // Event sequences are canonical decimal strings and M0 has exactly one event.
    let events = rpc_json(
        &api,
        &cookie,
        &rpc_request(
            json!(6),
            "session.events",
            json!({"session_id": session_id, "after_seq": "0"}),
        ),
    )
    .await;
    let events = ok_result(&events);
    let event_list = events["events"].as_array().expect("events array");
    assert_eq!(event_list.len(), 1);
    assert!(
        event_list[0]["seq"].is_string(),
        "seq must be a JSON string: {}",
        event_list[0]
    );
    assert_eq!(event_list[0]["seq"], "1");
    assert_eq!(event_list[0]["type"], "session.created");
    assert_eq!(
        event_list[0]["payload"]["operation_id"],
        operation_id.to_string()
    );
    assert_eq!(events["next_seq"], "1");

    // A mixed batch returns only requests that carry an id, in order.
    let mixed = json!([
        rpc_request(json!("first"), "system.info", json!({})),
        rpc_notification("system.info", json!({})),
        rpc_request(json!("second"), "session.list", json!({}))
    ]);
    let mixed_response = rpc_json(&api, &cookie, &mixed).await;
    let items = mixed_response.as_array().expect("batch response array");
    assert_eq!(items.len(), 2);
    assert_eq!(items[0]["id"], "first");
    assert_eq!(items[1]["id"], "second");
    assert_eq!(
        items[1]["result"]["sessions"]
            .as_array()
            .map(|sessions| sessions.len()),
        Some(1usize)
    );
    assert!(items.iter().all(|item| item.get("error").is_none()));

    // A notification-only batch is acknowledged with 204 and never parsed as JSON.
    let notifications = json!([
        rpc_notification("system.info", json!({})),
        rpc_notification("core.status", json!({}))
    ]);
    let no_content = api.rpc(Some(&cookie), &notifications).await;
    assert_eq!(no_content.status, StatusCode::NO_CONTENT);
    assert!(
        no_content.body.is_empty(),
        "204 must not carry a JSON body: {:?}",
        no_content.text()
    );
    let single_notification = api
        .rpc(Some(&cookie), &rpc_notification("system.info", json!({})))
        .await;
    assert_eq!(single_notification.status, StatusCode::NO_CONTENT);
    assert!(single_notification.body.is_empty());

    // Origin is enforced for HTTP requests and for the websocket upgrade.
    let cross_origin = api
        .rpc_with_origin(
            Some(&cookie),
            &rpc_request(json!(7), "system.info", json!({})),
            "http://evil.example",
        )
        .await;
    assert_eq!(cross_origin.status, StatusCode::FORBIDDEN);
    let cross_port = api
        .rpc_with_origin(
            Some(&cookie),
            &rpc_request(json!(8), "system.info", json!({})),
            "http://127.0.0.1:1",
        )
        .await;
    assert_eq!(cross_port.status, StatusCode::FORBIDDEN);
    match ws_connect(&endpoint, &cookie, "http://evil.example").await {
        Err(WsError::Http(response)) => {
            // Compare numerically: the websocket layer carries its own http types.
            assert_eq!(response.status().as_u16(), StatusCode::FORBIDDEN.as_u16())
        }
        Err(other) => panic!("cross-origin websocket upgrade failed unexpectedly: {other}"),
        Ok(_) => panic!("cross-origin websocket upgrade must be refused"),
    }

    // Logout releases the slot; it is idempotent and invalidates the old cookie.
    let logout = api.logout(Some(cookie.as_str())).await;
    assert_eq!(logout.status, StatusCode::NO_CONTENT);
    assert!(logout.body.is_empty());
    assert!(
        logout
            .headers
            .get_all(SET_COOKIE)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .any(|value| value.contains("Max-Age=0")),
        "logout must clear the session cookie"
    );
    let repeated_logout = api.logout(Some(cookie.as_str())).await;
    assert_eq!(repeated_logout.status, StatusCode::NO_CONTENT);

    let stale = api
        .rpc(
            Some(&cookie),
            &rpc_request(json!(9), "system.info", json!({})),
        )
        .await;
    assert_eq!(stale.status, StatusCode::UNAUTHORIZED);

    let fresh_cookie = login_cookie(&api, &token).await;
    assert_ne!(
        fresh_cookie, cookie,
        "logout must not reissue the same session id"
    );
    let info = system_info(&api, &fresh_cookie).await;
    assert_eq!(info["active_clients"], 1);

    core.stop();
    assert!(
        core.logs_text().contains("core initialized"),
        "core stderr is missing the readiness record:\n{}",
        core.logs_text()
    );
    core.assert_token_hidden();
}

#[tokio::test]
async fn shared_capacity_limits_four_clients_and_releases_after_logout() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let token = new_token();
    let config = write_config(
        directory.path(),
        CoreConfig {
            max_clients: 4,
            ..CoreConfig::default()
        },
    );
    let mut core = CoreProcess::spawn(&config, Some(&token), &token);
    let endpoint = core.wait_ready();
    let api = Api::new(&endpoint);

    let mut cookies = Vec::new();
    for _ in 0..4 {
        let cookie = login_cookie(&api, &token).await;
        assert!(
            !cookies.contains(&cookie),
            "each login must be a distinct logical client"
        );
        cookies.push(cookie);
    }
    let fifth = api.login(&token, None).await;
    assert_eq!(fifth.status, StatusCode::TOO_MANY_REQUESTS);
    assert!(fifth.set_cookie().is_none());
    let info = system_info(&api, &cookies[0]).await;
    assert_eq!(info["active_clients"], 4);

    // Releasing one session lets exactly one replacement in.
    let released = api.logout(Some(cookies[1].as_str())).await;
    assert_eq!(released.status, StatusCode::NO_CONTENT);
    let stale = api
        .rpc(
            Some(cookies[1].as_str()),
            &rpc_request(json!(10), "system.info", json!({})),
        )
        .await;
    assert_eq!(stale.status, StatusCode::UNAUTHORIZED);

    let replacement = login_cookie(&api, &token).await;
    assert!(!cookies.contains(&replacement));
    let info = system_info(&api, &cookies[0]).await;
    assert_eq!(info["active_clients"], 4);

    core.stop();
    core.assert_token_hidden();
}

#[tokio::test]
async fn idle_timeout_expires_and_releases_without_public_health_extending_it() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let token = new_token();
    let config = write_config(
        directory.path(),
        CoreConfig {
            max_clients: 1,
            restart_attempts: 0,
            idle_timeout_seconds: 2,
            port: 0,
        },
    );
    let mut core = CoreProcess::spawn(&config, Some(&token), &token);
    let endpoint = core.wait_ready();
    let api = Api::new(&endpoint);
    let cookie = login_cookie(&api, &token).await;
    let info = system_info(&api, &cookie).await;
    assert_eq!(info["active_clients"], 1);

    // Public health is unauthenticated and must not extend the private lifetime.
    let started = Instant::now();
    while started.elapsed() < Duration::from_millis(3200) {
        let health = api.get("/healthz").await;
        assert_eq!(health.status, StatusCode::OK);
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let expired = api
        .rpc(
            Some(cookie.as_str()),
            &rpc_request(json!(11), "system.info", json!({})),
        )
        .await;
    assert_eq!(expired.status, StatusCode::UNAUTHORIZED);

    // The expired client capacity is reclaimed, so a fresh login succeeds.
    let deadline = Instant::now() + Duration::from_secs(5);
    let replacement = loop {
        let outcome = api.login(&token, None).await;
        match outcome.status {
            StatusCode::OK => {
                break outcome.set_cookie().expect("replacement session cookie");
            }
            StatusCode::TOO_MANY_REQUESTS => {
                assert!(
                    Instant::now() < deadline,
                    "expired client capacity was not released"
                );
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            other => panic!("unexpected login status {other}; body: {}", outcome.text()),
        }
    };
    assert_ne!(replacement, cookie);
    let info = system_info(&api, &replacement).await;
    assert_eq!(info["active_clients"], 1);

    core.stop();
    core.assert_token_hidden();
}

#[cfg(unix)]
#[tokio::test]
async fn restart_preserves_session_and_event_identity_without_token_leaks() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let token = new_token();
    let config = write_config(directory.path(), CoreConfig::default());

    let mut core = CoreProcess::spawn(&config, Some(&token), &token);
    let endpoint = core.wait_ready();
    let api = Api::new(&endpoint);
    let cookie = login_cookie(&api, &token).await;

    let operation_id = Uuid::new_v4();
    let created = rpc_json(
        &api,
        &cookie,
        &rpc_request(
            json!(1),
            "session.create",
            json!({"operation_id": operation_id, "title": "persisted"}),
        ),
    )
    .await;
    let session = ok_result(&created).clone();
    let session_id = session["id"]
        .as_str()
        .expect("session id must be a string")
        .to_owned();
    let before = rpc_json(
        &api,
        &cookie,
        &rpc_request(
            json!(2),
            "session.events",
            json!({"session_id": session_id.clone(), "after_seq": "0"}),
        ),
    )
    .await;
    let before = ok_result(&before).clone();
    assert_eq!(
        before["events"].as_array().map(|events| events.len()),
        Some(1usize)
    );
    let event_before = before["events"][0].clone();

    // The pid comes from the still-live child owned by this harness.
    assert!(core.is_running());
    let exited = core.terminate_and_wait(EXIT_TIMEOUT);
    assert!(
        exited.success(),
        "SIGTERM must terminate the core cleanly, got {exited:?}"
    );
    core.stop();
    let stderr = core.logs_text();
    assert!(
        stderr.contains("core initialized"),
        "core stderr is missing the readiness record:\n{stderr}"
    );
    core.assert_token_hidden();
    drop(core);

    let data = directory.path().join("data");
    assert!(
        data.join("storage.sqlite3").is_file(),
        "the storage database must be preserved"
    );
    assert!(
        data.join("instance.lock").is_file(),
        "the instance lock file must be preserved"
    );
    assert!(
        data.join("sessions")
            .join(session_id.as_str())
            .join("events.jsonl")
            .is_file(),
        "the session journal must be preserved"
    );
    let log_directory = data.join("logs");
    assert_log_directory_has_content(&log_directory);
    let first_logs = read_directory_text(&log_directory);
    assert!(
        first_logs.contains("core initialized"),
        "the core log is missing the readiness record"
    );
    assert!(
        !first_logs.contains(&token),
        "authentication token leaked into the core log"
    );

    // Start the same configuration again and prove durable identity is unchanged.
    let mut restarted = CoreProcess::spawn(&config, Some(&token), &token);
    let endpoint = restarted.wait_ready();
    let api = Api::new(&endpoint);
    let cookie = login_cookie(&api, &token).await;

    let fetched = rpc_json(
        &api,
        &cookie,
        &rpc_request(
            json!(3),
            "session.get",
            json!({"session_id": session_id.clone()}),
        ),
    )
    .await;
    assert_eq!(ok_result(&fetched), &session);

    let after = rpc_json(
        &api,
        &cookie,
        &rpc_request(
            json!(4),
            "session.events",
            json!({"session_id": session_id.clone(), "after_seq": "0"}),
        ),
    )
    .await;
    let after = ok_result(&after);
    assert_eq!(
        after["events"].as_array().map(|events| events.len()),
        Some(1usize),
        "restart must not duplicate the durable event"
    );
    assert_eq!(after["events"][0], event_before);
    assert_eq!(after["next_seq"], before["next_seq"]);

    // The same operation retried after restart still resolves to the same session.
    let retried = rpc_json(
        &api,
        &cookie,
        &rpc_request(
            json!(5),
            "session.create",
            json!({"operation_id": operation_id, "title": "persisted"}),
        ),
    )
    .await;
    assert_eq!(ok_result(&retried)["id"], session_id);
    let listed = rpc_json(
        &api,
        &cookie,
        &rpc_request(json!(6), "session.list", json!({})),
    )
    .await;
    assert_eq!(
        ok_result(&listed)["sessions"]
            .as_array()
            .map(|sessions| sessions.len()),
        Some(1usize)
    );

    restarted.stop();
    restarted.assert_token_hidden();
    let second_logs = read_directory_text(&log_directory);
    assert!(
        !second_logs.contains(&token),
        "authentication token leaked into the core log after restart"
    );
}

#[tokio::test]
async fn startup_without_token_generates_auto_token_and_reuses_it() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let asserted_unused = new_token();
    let config = write_config(directory.path(), CoreConfig::default());
    let data = directory.path().join("data");

    // Env is cleared, so the configured token variable is genuinely absent.
    let mut first = CoreProcess::spawn(&config, None, &asserted_unused);
    let endpoint = first.wait_ready();
    let stderr = first.logs_text();
    let token_path = data.join("ingress-token");
    let token = std::fs::read_to_string(&token_path)
        .expect("core must persist the generated token")
        .trim()
        .to_owned();
    assert!(token.len() >= 32, "generated token is too short: {token:?}");
    // This launch captures stderr through a pipe, so only the file location
    // may be printed and the token must stay out of redirected/CI logs.
    assert!(
        stderr.contains("token file:") && stderr.contains(&token_path.display().to_string()),
        "the token file location was not announced:\n{stderr}"
    );
    assert!(
        !stderr.contains(&token),
        "the generated token leaked into core stderr:\n{stderr}"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&token_path)
                .expect("token metadata")
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }
    let api = Api::new(&endpoint);
    let cookie = login_cookie(&api, &token).await;
    let info = system_info(&api, &cookie).await;
    assert_eq!(info["active_clients"], 1);
    first.stop();
    first.assert_token_hidden();
    assert!(
        !first.logs_text().contains(&token),
        "the generated token leaked into core stderr after stop"
    );
    drop(first);

    // A later start without the environment variable reuses the stored token.
    let mut second = CoreProcess::spawn(&config, None, &asserted_unused);
    let second_endpoint = second.wait_ready();
    let second_stderr = second.logs_text();
    assert!(
        second_stderr.contains("token file:")
            && second_stderr.contains(&token_path.display().to_string()),
        "the reused token file location was not announced:\n{second_stderr}"
    );
    assert!(
        !second_stderr.contains(&token),
        "the reused token leaked into core stderr:\n{second_stderr}"
    );
    let second_api = Api::new(&second_endpoint);
    let second_cookie = login_cookie(&second_api, &token).await;
    let second_info = system_info(&second_api, &second_cookie).await;
    assert_eq!(second_info["active_clients"], 1);
    second.stop();
    second.assert_token_hidden();
}

#[tokio::test]
async fn startup_with_weak_token_fails_closed_without_printing_it() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let weak = "short-token";
    let config = write_config(directory.path(), CoreConfig::default());

    let mut core = CoreProcess::spawn(&config, Some(weak), weak);
    let status = core.wait_exit(EXIT_TIMEOUT);
    core.stop();
    let stderr = core.logs_text();
    assert!(
        !status.success(),
        "a weak configured token must fail closed:\n{stderr}"
    );
    assert!(
        !stderr.contains("core initialized"),
        "a weak token must not reach readiness:\n{stderr}"
    );
    for expected in [
        "minimum strength",
        "PA_DEBUG_UI_TOKEN",
        "openssl rand -hex 32",
    ] {
        assert!(
            stderr.contains(expected),
            "the weak-token error must explain {expected}:\n{stderr}"
        );
    }
    assert!(
        !stderr.contains(weak),
        "the rejected token leaked into core stderr:\n{stderr}"
    );
    core.assert_token_hidden();
}

#[tokio::test]
async fn startup_with_occupied_port_fails_without_reporting_readiness() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let token = new_token();
    // A real listener owned by this test occupies the configured port.
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("bind the occupied port");
    let port = listener.local_addr().expect("listener address").port();
    assert_ne!(port, 0);
    let config = write_config(
        directory.path(),
        CoreConfig {
            port,
            ..CoreConfig::default()
        },
    );

    let mut core = CoreProcess::spawn(&config, Some(&token), &token);
    let status = core.wait_exit(EXIT_TIMEOUT);
    core.stop();
    let stderr = core.logs_text();
    assert!(
        !status.success(),
        "core must fail when the configured port is occupied"
    );
    assert!(
        !stderr.contains("core initialized"),
        "an unready core must not report initialization:\n{stderr}"
    );
    assert!(
        stderr.contains("plugin initialization failed"),
        "the bind failure was not reported:\n{stderr}"
    );
    assert!(
        stderr.contains("progressive-agent:"),
        "the main error was not reported:\n{stderr}"
    );
    core.assert_token_hidden();
    drop(listener);
}

/// Pids of the direct children of every thread of one process.
#[cfg(target_os = "linux")]
fn process_children(parent: u32) -> Vec<u32> {
    let mut pids = Vec::new();
    let tasks = match fs::read_dir(format!("/proc/{parent}/task")) {
        Ok(tasks) => tasks,
        Err(_) => return pids,
    };
    for task in tasks.flatten() {
        let path = task.path().join("children");
        if let Ok(text) = fs::read_to_string(path) {
            pids.extend(
                text.split_whitespace()
                    .filter_map(|value| value.parse::<u32>().ok()),
            );
        }
    }
    pids.sort_unstable();
    pids.dedup();
    pids
}

#[cfg(target_os = "linux")]
fn process_parent(pid: u32) -> Option<u32> {
    let status = fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    status.lines().find_map(|line| {
        line.strip_prefix("PPid:")
            .and_then(|value| value.trim().parse::<u32>().ok())
    })
}

/// Identifies the configured test plugin without scanning or signalling unrelated processes.
#[cfg(target_os = "linux")]
fn matches_test_plugin(pid: u32) -> bool {
    if let Some(argument) = std::env::var_os("PA_TEST_INGRESS_PROCESS_ARGUMENT") {
        use std::os::unix::ffi::OsStrExt;
        assert!(std::env::var_os("PA_TEST_INGRESS_EXECUTABLE").is_some());
        fs::read(format!("/proc/{pid}/cmdline")).is_ok_and(|bytes| {
            bytes
                .split(|byte| *byte == 0)
                .any(|part| part == argument.as_bytes())
        })
    } else {
        fs::read_link(format!("/proc/{pid}/exe"))
            .is_ok_and(|path| path == support::ingress::executable())
    }
}

/// Waits for a plugin owned directly by this test core, matching its configured identity.
#[cfg(target_os = "linux")]
fn wait_for_owned_plugin(core_pid: u32, exclude: Option<u32>, limit: Duration) -> u32 {
    let deadline = Instant::now() + limit;
    loop {
        let candidate = process_children(core_pid)
            .into_iter()
            .filter(|pid| Some(*pid) != exclude)
            .filter(|pid| process_parent(*pid) == Some(core_pid))
            .find(|pid| matches_test_plugin(*pid));
        if let Some(pid) = candidate {
            return pid;
        }
        assert!(
            Instant::now() < deadline,
            "no managed ingress child of core {core_pid} appeared within {limit:?}"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
}

/// Kills only this test's own managed plugin, proving the core survives a bounded
/// restart and that the crashed instance capacity is reclaimed.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn restart_after_owned_plugin_crash_reclaims_capacity() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let token = new_token();
    let config = write_config(
        directory.path(),
        CoreConfig {
            max_clients: 1,
            restart_attempts: 1,
            idle_timeout_seconds: 1800,
            port: 0,
        },
    );
    let mut core = CoreProcess::spawn(&config, Some(&token), &token);
    let endpoint = core.wait_ready();
    let api = Api::new(&endpoint);
    let cookie = login_cookie(&api, &token).await;
    let info = system_info(&api, &cookie).await;
    assert_eq!(info["active_clients"], 1);

    let core_pid = core.pid();
    let plugin_pid = wait_for_owned_plugin(core_pid, None, Duration::from_secs(10));
    assert!(
        matches_test_plugin(plugin_pid),
        "the child identity is not the configured managed plugin"
    );
    assert_eq!(process_parent(plugin_pid), Some(core_pid));
    assert!(
        core.is_running(),
        "core must stay alive while its plugin runs"
    );

    // Kill only the verified, core-owned plugin child of this test.
    let killed = Command::new("kill")
        .arg("-KILL")
        .arg(plugin_pid.to_string())
        .status()
        .expect("run the system kill for the owned plugin");
    assert!(killed.success(), "SIGKILL to the owned plugin failed");

    let replacement = wait_for_owned_plugin(core_pid, Some(plugin_pid), Duration::from_secs(15));
    assert_ne!(replacement, plugin_pid);
    assert!(
        matches_test_plugin(replacement),
        "replacement is not the configured managed plugin"
    );
    assert_eq!(process_parent(replacement), Some(core_pid));
    assert!(
        core.is_running(),
        "core must survive a bounded plugin restart; stderr:\n{}",
        core.logs_text()
    );

    // The replacement binds a new ephemeral port; use the endpoint it reported.
    // Waiting for that line also proves the bounded restart completed.
    let replacement_endpoint = core.wait_next_endpoint(Duration::from_secs(10));
    assert!(
        core.logs_text().contains("ingress restarted"),
        "core did not log the bounded restart:\n{}",
        core.logs_text()
    );
    let api = Api::new(&replacement_endpoint);

    // The crashed instance session is gone and its capacity was reclaimed.
    let stale = api
        .rpc(
            Some(cookie.as_str()),
            &rpc_request(json!(1), "system.info", json!({})),
        )
        .await;
    assert_eq!(stale.status, StatusCode::UNAUTHORIZED);
    let fresh = login_cookie(&api, &token).await;
    assert_ne!(fresh, cookie);
    let info = system_info(&api, &fresh).await;
    assert_eq!(info["active_clients"], 1);

    core.stop();
    core.assert_token_hidden();
}

#[test]
fn missing_default_webui_fails_process_startup_without_silent_fallback() {
    let temp = tempfile::tempdir().unwrap();
    let binary = temp.path().join("progressive-agent");
    fs::copy(env!("CARGO_BIN_EXE_progressive-agent"), &binary).unwrap();
    fs::create_dir(temp.path().join("workspace")).unwrap();
    let config = temp.path().join("core.toml");
    fs::write(
        &config,
        r#"data_dir = "data"
workspace_dir = "workspace"
log_level = "info"
[ingress]
name = "webui"
restart_attempts = 0
startup_timeout_ms = 1000
shutdown_timeout_ms = 1000
[ingress.config]
bind = "127.0.0.1"
port = 0
token_env = "PA_DEBUG_UI_TOKEN"
"#,
    )
    .unwrap();
    let output = Command::new("timeout")
        .args([
            "10",
            binary.to_str().unwrap(),
            "--legacy-single-workspace",
            "--config",
            config.to_str().unwrap(),
        ])
        .current_dir(temp.path())
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env(TOKEN_ENV, new_token())
        .output()
        .unwrap();
    assert!(
        output
            .status
            .code()
            .is_some_and(|code| code != 0 && code != 124),
        "Core must fail itself rather than hang or silently run without WebUI: {output:?}"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("failed to start configured ingress executable"),
        "{stderr}"
    );
    assert!(!stderr.contains("core initialized"), "{stderr}");
}

#[cfg(target_os = "linux")]
fn stored_team_task(
    db: &rusqlite::Connection,
    workspace: &str,
    session: &str,
    team: &str,
    task: &str,
) -> Value {
    db.query_row(
        "SELECT t.status,t.assignment_mode,t.owner_member_id,t.revision,c.team_id,c.member_id,c.claimed_at,
                (SELECT count(*) FROM team_task_dispatches WHERE task_id=t.id),
                (SELECT count(*) FROM team_member_runs WHERE task_id=t.id),
                (SELECT count(*) FROM team_completions WHERE task_id=t.id)
         FROM team_tasks t JOIN teams g ON g.id=t.team_id
         JOIN sessions s ON s.id=g.root_session_id
         LEFT JOIN team_task_claims c ON c.task_id=t.id
         WHERE t.id=?1 AND t.team_id=?2 AND s.id=?3 AND s.workspace_id=?4",
        rusqlite::params![task, team, session, workspace],
        |r| Ok(json!({
            "status":r.get::<_, String>(0)?, "assignment_mode":r.get::<_, String>(1)?,
            "owner_member_id":r.get::<_, Option<String>>(2)?, "revision":r.get::<_, u64>(3)?,
            "marker_team":r.get::<_, Option<String>>(4)?, "marker_owner":r.get::<_, Option<String>>(5)?,
            "claimed_at":r.get::<_, Option<String>>(6)?,
            "history":[r.get::<_, i64>(7)?,r.get::<_, i64>(8)?,r.get::<_, i64>(9)?],
        })),
    )
    .unwrap()
}

#[cfg(target_os = "linux")]
fn write_loopback_catalog(config: &Path, listener: &tokio::net::TcpListener, fake_key: &str) {
    use std::{io::Write, os::unix::fs::PermissionsExt};

    let key = config.with_file_name("fixture-model.key");
    fs::write(&key, fake_key).unwrap();
    fs::set_permissions(&key, fs::Permissions::from_mode(0o600)).unwrap();
    writeln!(
        fs::OpenOptions::new().append(true).open(config).unwrap(),
        r#"
[catalog]
 default = {{ provider_id = "loopback", model_id = "m" }}
[catalog.providers.loopback]
 name = "Loopback fixture"
 profile = "open_ai"
 base_url = "http://{}"
 api_key_env = ""
 api_key_file = {}
[catalog.providers.loopback.models.m]
 wire_model = "loopback"
 context_window = 32768
 max_output_tokens = 128"#,
        listener.local_addr().unwrap(),
        serde_json::to_string(&key).unwrap(),
    )
    .unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn sigterm_drains_admitted_team_claim_before_exit() {
    let directory = tempfile::tempdir().unwrap();
    let config = write_config(directory.path(), CoreConfig::default());
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    write_loopback_catalog(&config, &listener, "synthetic-team-sigterm-key");
    let (arrivals, mut requests) = tokio::sync::mpsc::unbounded_channel::<Value>();
    let mock = axum::Router::new().route(
        "/chat/completions",
        axum::routing::post(
            move |headers: HeaderMap, axum::Json(request): axum::Json<Value>| {
                assert!(
                    headers
                        .get("authorization")
                        .is_some_and(|value| value == "Bearer synthetic-team-sigterm-key")
                );
                arrivals.send(request).unwrap();
                std::future::pending::<axum::http::StatusCode>()
            },
        ),
    );
    let server = tokio::spawn(async move { axum::serve(listener, mock).await.unwrap() });
    let token = new_token();
    let mut core = CoreProcess::spawn(&config, Some(&token), &token);
    let endpoint = core.wait_ready();
    let core_pid = core.pid();
    assert_ne!(
        wait_for_owned_plugin(core_pid, None, READY_TIMEOUT),
        core_pid
    );
    let api = Api::new(&endpoint);
    let cookie = login_cookie(&api, &token).await;
    let call = |id, method: &'static str, params| {
        let (api, cookie) = (&api, &cookie);
        async move {
            ok_result(&rpc_json(api, cookie, &rpc_request(json!(id), method, params)).await).clone()
        }
    };
    let created = call(
        1,
        "session.create",
        json!({"operation_id":Uuid::new_v4(),"title":"standalone shutdown"}),
    )
    .await;
    let session = &created["id"];
    let invoked = call(
        2,
        "team.member.create",
        json!({"session_id":session,"name":"invoked"}),
    )
    .await;
    let claimant = call(
        3,
        "team.member.create",
        json!({"session_id":session,"name":"idle claimant"}),
    )
    .await;
    let task = call(
        4,
        "team.task.save",
        json!({"session_id":session,"subject":"eligible manual task"}),
    )
    .await;
    assert_eq!(task["status"], "pending");
    assert_eq!(task["assignment_mode"], "manual");
    assert!(task["owner_member_id"].is_null());

    let prompt = "hold this admitted batch before SIGTERM";
    let batch = json!([
        rpc_request(
            json!(5),
            "team.member.invoke",
            json!({
                "session_id":session,"member_id":invoked["id"],"input":prompt
            })
        ),
        rpc_request(
            json!(6),
            "team.task.claim_next",
            json!({
                "session_id":session,"member_id":claimant["id"]
            })
        )
    ]);
    let reply = async {
        // The standard Api::rpc helper requires a response; shutdown may close this one.
        let response = api
            .http
            .post(api.url("/rpc"))
            .header(COOKIE, &cookie)
            .header(CONTENT_TYPE, "application/json")
            .body(batch.to_string())
            .send()
            .await?;
        Ok::<_, reqwest::Error>((response.status(), response.bytes().await?))
    };
    tokio::pin!(reply);
    let model_request = tokio::select! {
        early = &mut reply => panic!("admitted batch replied before shutdown: {early:?}"),
        arrived = tokio::time::timeout(IO_TIMEOUT, requests.recv()) => arrived.unwrap().unwrap(),
    };
    assert_eq!(
        model_request["messages"]
            .as_array()
            .unwrap()
            .last()
            .unwrap()["content"],
        prompt
    );

    let db = rusqlite::Connection::open_with_flags(
        directory.path().join("data/storage.sqlite3"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    let (task_id, team, session_id, workspace_id) = (
        task["id"].as_str().unwrap(),
        task["team_id"].as_str().unwrap(),
        session.as_str().unwrap(),
        created["workspace_id"].as_str().unwrap(),
    );
    let stored_task = || stored_team_task(&db, workspace_id, session_id, team, task_id);
    let before = stored_task();
    assert_eq!(
        before,
        json!({
            "status":"pending","assignment_mode":"manual","owner_member_id":null,"revision":task["revision"],
            "marker_team":null,"marker_owner":null,"claimed_at":null,"history":[0,0,0],
        })
    );
    let stored_run = || -> (String, String, Option<String>, Option<String>, i64) {
        db.query_row(
            "SELECT r.id,r.status,r.task_id,r.output,
                    (SELECT count(*) FROM team_completions WHERE run_id=r.id)
             FROM team_member_runs r WHERE r.team_id=?1 AND r.member_id=?2 AND r.input=?3",
            rusqlite::params![team, invoked["id"].as_str().unwrap(), prompt],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .unwrap()
    };
    let started = stored_run();
    assert_eq!(
        (&*started.1, &started.2, &started.3, started.4),
        ("running", &None, &None, 0)
    );

    let stop = tokio::task::spawn_blocking(move || {
        let status = core.terminate_and_wait(EXIT_TIMEOUT);
        (core, status)
    });
    let (stopped, receipt) = tokio::join!(stop, tokio::time::timeout(IO_TIMEOUT, &mut reply));
    let (mut core, status) = stopped.unwrap();
    assert!(
        status.success(),
        "Core did not exit cleanly: {status}\n{}",
        core.logs_text()
    );

    // Drain may persist the suffix even if the independently stopped ingress cannot reply.
    let claimed = stored_task();
    let claimed_at = claimed["claimed_at"].as_str().unwrap();
    assert!(!claimed_at.is_empty());
    assert_eq!(
        claimed,
        json!({
            "status":"in_progress","assignment_mode":"manual","owner_member_id":claimant["id"],
            "revision":before["revision"].as_u64().unwrap()+1,"marker_team":team,
            "marker_owner":claimant["id"],"claimed_at":claimed_at,"history":[0,0,0],
        })
    );
    assert_eq!(stored_run(), started);
    match receipt.expect("ingress response or disconnect deadline") {
        Ok((StatusCode::OK, body)) => {
            let batch: Value = serde_json::from_slice(&body).unwrap();
            let [invocation, claim] = batch.as_array().unwrap().as_slice() else {
                panic!("unexpected batch receipt: {batch}");
            };
            assert_eq!(invocation["id"], 5);
            assert!(invocation["error"].is_object());
            assert_eq!(claim["id"], 6);
            let receipt = ok_result(claim);
            assert_eq!(receipt["id"], task["id"]);
            assert_eq!(receipt["team_id"], task["team_id"]);
            for key in ["status", "assignment_mode", "owner_member_id", "revision"] {
                assert_eq!(receipt[key], claimed[key]);
            }
        }
        Ok((code, _)) => assert_eq!(code, StatusCode::SERVICE_UNAVAILABLE),
        Err(error) => assert!(error.is_request() || error.is_body(), "{error}"),
    }
    assert!(
        requests.try_recv().is_err(),
        "unexpected second model request"
    );
    core.stop();
    core.assert_token_hidden();
    server.abort();
}

/// Back up a stopped fixture and point a new config at its restored data only.
#[cfg(target_os = "linux")]
fn cold_core_copy(root: &Path, config: &Path) -> (PathBuf, PathBuf, PathBuf) {
    let source = root.join("data");
    let backup = root.join("backup");
    let restored = root.join("restored-data");
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/offline_backup.py");
    for (operation, input_flag, input, output) in [
        ("backup", "--data-dir", &source, &backup),
        ("restore", "--backup", &backup, &restored),
    ] {
        let result = Command::new("python3")
            .args(["-I", "-B"])
            .arg(&script)
            .args([operation, input_flag])
            .arg(input)
            .arg("--output")
            .arg(output)
            .current_dir(root)
            .output()
            .unwrap();
        assert!(result.status.success(), "{operation}: {result:?}");
    }
    for name in [
        "instance.lock",
        "storage.sqlite3-wal",
        "storage.sqlite3-shm",
    ] {
        assert!(
            !restored.join(name).exists(),
            "restore copied live file {name}"
        );
    }

    // Keep the canonical workspace root to select the original workspace ID.
    let restore_config = root.join("restored.toml");
    let text = fs::read_to_string(config).unwrap();
    let rest = text.strip_prefix("data_dir = \"data\"\n").unwrap();
    fs::write(
        &restore_config,
        format!("data_dir = \"restored-data\"\n{rest}"),
    )
    .unwrap();
    (backup, restored, restore_config)
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn startup_on_cold_copy_releases_only_marked_team_claim() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    // Deliberately configure no Provider or SSH. All inputs are local, manual tasks.
    let config = write_config(root, CoreConfig::default());
    let token = new_token();
    let mut seed = CoreProcess::spawn(&config, Some(&token), &token);
    let api = Api::new(&seed.wait_ready());
    let cookie = login_cookie(&api, &token).await;
    let call = |id, method: &'static str, params| {
        let (api, cookie) = (&api, &cookie);
        async move {
            ok_result(&rpc_json(api, cookie, &rpc_request(json!(id), method, params)).await).clone()
        }
    };
    let created = call(
        1,
        "session.create",
        json!({"operation_id":Uuid::new_v4(),"title":"cold startup fixture"}),
    )
    .await;
    let session = created["id"].as_str().unwrap();
    let workspace = created["workspace_id"].as_str().unwrap();
    let claimant = call(
        2,
        "team.member.create",
        json!({"session_id":session,"name":"claimant"}),
    )
    .await;
    let assignee = call(
        3,
        "team.member.create",
        json!({"session_id":session,"name":"assignee"}),
    )
    .await;
    let pending = call(
        4,
        "team.task.save",
        json!({"session_id":session,"subject":"only a queue claim"}),
    )
    .await;
    let claim = call(
        5,
        "team.task.claim_next",
        json!({"session_id":session,"member_id":claimant["id"]}),
    )
    .await;
    assert_eq!(claim["id"], pending["id"]);
    let unassigned = call(
        6,
        "team.task.save",
        json!({"session_id":session,"subject":"explicit reservation"}),
    )
    .await;
    let assigned = call(
        7,
        "team.task.save",
        json!({
            "session_id":session,"id":unassigned["id"],"expected_revision":unassigned["revision"],
            "subject":unassigned["subject"],"status":"in_progress","owner_member_id":assignee["id"],
        }),
    )
    .await;
    assert_eq!(assigned["id"], unassigned["id"]);
    assert_ne!(assigned["id"], claim["id"]);
    assert_eq!(assigned["team_id"], claim["team_id"]);
    let status = seed.terminate_and_wait(EXIT_TIMEOUT);
    assert!(
        status.success(),
        "seed Core: {status}\n{}",
        seed.logs_text()
    );
    seed.stop();
    seed.assert_token_hidden();

    let team = claim["team_id"].as_str().unwrap();
    let task_ids = [&claim, &assigned].map(|task| task["id"].as_str().unwrap());
    let snapshot = |data: &Path| {
        let db = rusqlite::Connection::open_with_flags(
            data.join("storage.sqlite3"),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        let tasks = task_ids.map(|id| stored_team_task(&db, workspace, session, team, id));
        let mut query = db
            .prepare("SELECT member_id,status,content FROM team_messages WHERE team_id=?1 AND role='system'")
            .unwrap();
        let events = query
            .query_map([team], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .collect::<rusqlite::Result<Vec<(String, String, String)>>>()
            .unwrap();
        (tasks, events)
    };
    let source = root.join("data");
    let baseline = snapshot(&source);
    for (row, (receipt, owner)) in baseline
        .0
        .iter()
        .zip([(&claim, &claimant), (&assigned, &assignee)])
    {
        assert_eq!(receipt["owner_member_id"], owner["id"]);
        assert_eq!(row["status"], "in_progress");
        assert_eq!(row["assignment_mode"], "manual");
        for key in ["status", "assignment_mode", "owner_member_id", "revision"] {
            assert_eq!(row[key], receipt[key]);
        }
        assert_eq!(row["history"], json!([0, 0, 0]));
    }
    assert_eq!(baseline.0[0]["marker_team"], team);
    assert_eq!(baseline.0[0]["marker_owner"], claimant["id"]);
    assert!(
        baseline.0[0]["claimed_at"]
            .as_str()
            .is_some_and(|at| !at.is_empty())
    );
    for key in ["marker_team", "marker_owner", "claimed_at"] {
        assert!(baseline.0[1][key].is_null());
    }
    assert!(baseline.1.is_empty());

    let (backup, restored, restore_config) = cold_core_copy(root, &config);
    assert_eq!(snapshot(&backup), baseline);
    assert_eq!(snapshot(&restored), baseline);
    let token = new_token();
    let mut core = CoreProcess::spawn(&restore_config, Some(&token), &token);
    let endpoint = core.wait_ready();
    let pid = core.pid();
    assert_ne!(wait_for_owned_plugin(pid, None, READY_TIMEOUT), pid);
    let api = Api::new(&endpoint);
    let cookie = login_cookie(&api, &token).await;
    let reply = rpc_json(
        &api,
        &cookie,
        &rpc_request(json!(8), "team.task.list", json!({"session_id":session})),
    )
    .await;

    // Reconcile while Core is ready and still live: the write came from startup.
    let (rows, events) = snapshot(&restored);
    let mut released = baseline.0[0].clone();
    released["status"] = json!("pending");
    released["revision"] = json!(claim["revision"].as_u64().unwrap() + 1);
    for key in [
        "owner_member_id",
        "marker_team",
        "marker_owner",
        "claimed_at",
    ] {
        released[key] = Value::Null;
    }
    assert_eq!(rows, [released, baseline.0[1].clone()]);
    let [(member, status, content)] = events.as_slice() else {
        panic!("expected one startup recovery event: {events:?}");
    };
    assert_eq!(member.as_str(), claimant["id"].as_str().unwrap());
    assert_eq!(status, "delivered");
    assert!(content.contains(task_ids[0]) && content.contains("startup recovery"));

    let tasks = ok_result(&reply).as_array().unwrap();
    assert_eq!(tasks.len(), 2);
    let find = |id: &str| tasks.iter().find(|task| task["id"] == id).unwrap();
    assert_eq!(find(task_ids[1]), &assigned);
    let current_claim = find(task_ids[0]);
    assert_eq!(current_claim["team_id"], team);
    assert_eq!(current_claim["subject"], claim["subject"]);
    for key in ["status", "assignment_mode", "owner_member_id", "revision"] {
        assert_eq!(current_claim[key], rows[0][key]);
    }
    assert_eq!(snapshot(&source), baseline);
    assert_eq!(snapshot(&backup), baseline);
    let status = core.terminate_and_wait(EXIT_TIMEOUT);
    assert!(
        status.success(),
        "restored Core: {status}\n{}",
        core.logs_text()
    );
    core.stop();
    core.assert_token_hidden();
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn startup_on_cold_copy_orphans_bound_uninjected_team_message() {
    use progressive_agent::{
        journal::ModelSelection, runtime::RuntimeSettings, storage::Storage, team::MemberWaitTarget,
    };
    use std::collections::BTreeSet;

    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let config = write_config(root, CoreConfig::default());
    let source = root.join("data");
    let workspace = root.join("workspace");
    // No runtime, Provider or SSH during seeding. Use public Storage operations
    // for a real eligible delivery and an admitted request-free tool-loop run.
    let (session, member, message, run) = {
        let mut store = Storage::open(&source, &workspace).unwrap();
        let session = store
            .create_session(Uuid::new_v4(), "bound delivery recovery fixture")
            .unwrap();
        store.set_team_mode(session.id, true).unwrap();
        let member = store.create_member(session.id, "member", None, "").unwrap();
        let leader = store
            .members(session.id)
            .unwrap()
            .into_iter()
            .find(|item| item.role == "leader")
            .unwrap()
            .id;
        let message = store
            .send_message(
                session.id,
                Some(leader),
                Some(member.id),
                "synthetic team delivery",
            )
            .unwrap();
        let (candidate, trigger) = store
            .pending_member_delivery(session.id, &BTreeSet::new())
            .unwrap()
            .unwrap();
        assert_eq!((candidate.id, trigger), (member.id, message.id));
        assert_eq!(
            store.pending_member_delivery_sessions().unwrap(),
            vec![session.id]
        );
        let selection = ModelSelection {
            provider_id: "fixture".into(),
            model_id: "fixture".into(),
        };
        let limits = RuntimeSettings {
            max_steps: 2,
            max_requests: 2,
            max_tool_calls: 2,
            ..RuntimeSettings::default()
        };
        let run = store
            .start_member_tool_run_with_id(
                session.id,
                Uuid::new_v4(),
                member.id,
                Some(&selection),
                "synthetic member wake",
                None,
                None,
                &json!(limits),
            )
            .unwrap();
        (session, member, message, run)
    };
    let journal =
        fs::read_to_string(source.join(format!("sessions/{}/events.jsonl", session.id))).unwrap();
    assert!(journal.lines().any(|line| {
        let event: Value = serde_json::from_str(line).unwrap();
        event["type"] == "team.mode.changed"
            && event["payload"].get("message") == Some(&Value::Null)
    }));
    {
        // Reproduce only the private admission transaction's binding in this
        // disposable fixture; no request is prepared and no production hook is needed.
        let db = rusqlite::Connection::open(source.join("storage.sqlite3")).unwrap();
        db.pragma_update(None, "foreign_keys", "ON").unwrap();
        assert_eq!(
            db.execute(
                "UPDATE team_member_deliveries SET run_id=?1
             WHERE message_id=?2 AND run_id IS NULL AND injected_at IS NULL",
                rusqlite::params![run.id.to_string(), message.id.to_string()],
            )
            .unwrap(),
            1
        );
    }
    let snapshot = |data: &Path| {
        let db = rusqlite::Connection::open_with_flags(
            data.join("storage.sqlite3"),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        db.query_row(
            "SELECT m.status AS delivery_status,m.content,d.run_id,d.injected_at,
                    r.status AS run_status,r.error_kind,r.error_code,r.output,r.finished_at,
                    r.requests_used,r.steps_used,r.tools_used,
                    (SELECT count(*) FROM team_member_steps WHERE run_id=r.id) AS steps,
                    (SELECT count(*) FROM team_member_tool_calls WHERE run_id=r.id) AS tool_calls,
                    (SELECT count(*) FROM team_member_runs WHERE team_id=t.id) AS runs,
                    (SELECT count(*) FROM team_task_dispatches WHERE team_id=t.id) AS dispatches,
                    (SELECT count(*) FROM team_completions WHERE team_id=t.id) AS completions,
                    (SELECT count(*) FROM inputs WHERE session_id=s.id) AS main_inputs,
                    (SELECT count(*) FROM team_messages WHERE team_id=t.id
                       AND recipient_member_id=m.sender_member_id) AS leader_messages,
                    c.id AS completion_id
             FROM sessions s JOIN teams t ON t.root_session_id=s.id
             JOIN team_messages m ON m.team_id=t.id
             JOIN team_member_deliveries d ON d.message_id=m.id
             JOIN team_member_runs r ON r.team_id=t.id AND r.member_id=m.recipient_member_id
               AND r.task_id IS NULL AND r.dispatch_id IS NULL
             LEFT JOIN team_completions c ON c.run_id=r.id AND c.member_id=r.member_id AND c.team_id=t.id
             WHERE s.workspace_id=?1 AND s.id=?2 AND t.id=?3
               AND m.recipient_member_id=?4 AND m.member_id=?4 AND m.id=?5 AND r.id=?6
               AND m.sender_member_id=?7 AND m.role='user'",
            rusqlite::params![session.workspace_id.to_string(),session.id.to_string(),member.team_id.to_string(),
                member.id.to_string(),message.id.to_string(),run.id.to_string(), message.sender_member_id.unwrap().to_string()],
            |r| Ok(json!({
                "delivery_status":r.get::<_, String>("delivery_status")?, "content":r.get::<_, String>("content")?,
                "bound_run":r.get::<_, Option<String>>("run_id")?, "injected_at":r.get::<_, Option<String>>("injected_at")?,
                "run_status":r.get::<_, String>("run_status")?, "error_kind":r.get::<_, Option<String>>("error_kind")?,
                "error_code":r.get::<_, Option<String>>("error_code")?, "output":r.get::<_, Option<String>>("output")?,
                "finished_at":r.get::<_, Option<String>>("finished_at")?,
                "requests_used":r.get::<_, u64>("requests_used")?, "steps_used":r.get::<_, u64>("steps_used")?,
                "tools_used":r.get::<_, u64>("tools_used")?, "steps":r.get::<_, u64>("steps")?,
                "tool_calls":r.get::<_, u64>("tool_calls")?, "runs":r.get::<_, u64>("runs")?,
                "dispatches":r.get::<_, u64>("dispatches")?, "completions":r.get::<_, u64>("completions")?,
                "main_inputs":r.get::<_, u64>("main_inputs")?, "leader_messages":r.get::<_, u64>("leader_messages")?,
                "completion_id":r.get::<_, Option<String>>("completion_id")?,
            })),
        ).unwrap()
    };
    let before = snapshot(&source);
    assert_eq!(
        before,
        json!({
            "delivery_status":"delivered", "content":message.content, "bound_run":run.id,"injected_at":null,
            "run_status":"running", "error_kind":null, "error_code":null,"output":null,"finished_at":null,
            "requests_used":0,"steps_used":0,"tools_used":0,"steps":0,"tool_calls":0,
            "runs":1,"dispatches":0,"completions":0,"main_inputs":0,"leader_messages":0,
            "completion_id":null,
        })
    );
    let (backup, restored, restore_config) = cold_core_copy(root, &config);
    assert_eq!(snapshot(&backup), before);
    assert_eq!(snapshot(&restored), before);

    let token = new_token();
    let mut core = CoreProcess::spawn(&restore_config, Some(&token), &token);
    let api = Api::new(&core.wait_ready());
    let pid = core.pid();
    assert_ne!(wait_for_owned_plugin(pid, None, READY_TIMEOUT), pid);
    let cookie = login_cookie(&api, &token).await;
    let listed = rpc_json(
        &api,
        &cookie,
        &rpc_request(
            json!(1),
            "team.message.list",
            json!({
                "session_id":session.id,"member_id":member.id,
            }),
        ),
    )
    .await;
    let delivered = ok_result(&listed)
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == json!(message.id))
        .unwrap();
    // This public list deliberately does not expose a binding without injection.
    assert_eq!(delivered, &json!(message));
    let history = rpc_json(
        &api,
        &cookie,
        &rpc_request(
            json!(2),
            "team.completion.list",
            json!({"session_id":session.id}),
        ),
    )
    .await;
    let [completion] = ok_result(&history).as_array().unwrap().as_slice() else {
        panic!("expected just the original run's completion: {history}");
    };
    assert_eq!(completion["run_id"], json!(run.id));
    assert_eq!(completion["member_id"], json!(member.id));
    assert_eq!(completion["status"], "orphaned");
    assert_eq!(completion["error_kind"], "orphaned");
    assert_eq!(completion["error_code"], "startup_recovery");
    assert!(completion["task_id"].is_null() && completion["notice_input_id"].is_null());

    // Reconcile while still ready; shutdown is not what creates the completion.
    let after = snapshot(&restored);
    let mut expected = before.clone();
    expected["run_status"] = json!("failed");
    expected["error_kind"] = json!("orphaned");
    expected["error_code"] = json!("startup_recovery");
    assert!(
        after["finished_at"]
            .as_str()
            .is_some_and(|at| !at.is_empty())
    );
    expected["finished_at"] = after["finished_at"].clone();
    expected["completions"] = json!(1);
    let completion_id = completion["id"].as_str().unwrap().parse::<Uuid>().unwrap();
    expected["completion_id"] = json!(completion_id);
    assert_eq!(after, expected);
    assert_eq!(snapshot(&source), before);
    assert_eq!(snapshot(&backup), before);
    let status = core.terminate_and_wait(EXIT_TIMEOUT);
    assert!(
        status.success(),
        "restored Core: {status}\n{}",
        core.logs_text()
    );
    core.stop();
    core.assert_token_hidden();

    // Query both real selectors on the stopped copy without invoking recovery
    // again. They run before model resolution, and the member is no longer busy.
    let store = Storage::open(&restored, &workspace).unwrap();
    let controls = store.controls(session.id).unwrap();
    assert!(!controls.user_stopped && !controls.needs_review && !controls.budget_exhausted);
    assert!(store.team_mode(session.id).unwrap());
    let members = store.members(session.id).unwrap();
    assert_eq!(
        members
            .iter()
            .find(|row| row.id == member.id)
            .unwrap()
            .status,
        "active"
    );
    let outcome = store
        .member_wait_result(session.id, MemberWaitTarget::Message(message.id))
        .unwrap();
    assert_eq!(
        outcome,
        json!({"message_id":message.id,"member_id":member.id,"run_id":run.id,
        "status":"orphaned","injected_at":null,"untrusted_text":null,"error_code":"startup_recovery"})
    );
    assert!(
        store
            .pending_member_delivery(session.id, &BTreeSet::new())
            .unwrap()
            .is_none()
    );
    assert!(store.pending_member_delivery_sessions().unwrap().is_empty());
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn startup_on_cold_copy_wakes_only_reply_for_current_stop() {
    use progressive_agent::{
        prompts::PromptSettings,
        providers::{catalog::ProviderCatalog, registry::ProviderRegistry},
        runtime::{RuntimeService, RuntimeSettings, StopMode},
        storage::Storage,
        team::TeamMessage,
        tools::ToolHost,
    };

    struct Seed {
        workspace: Uuid,
        session: Uuid,
        message: TeamMessage,
        marker: u64,
        latest: u64,
    }

    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let config = write_config(root, CoreConfig::default());
    let source = root.join("data");
    let workspace = root.join("workspace");
    let store = Arc::new(Mutex::new(Storage::open(&source, &workspace).unwrap()));
    // Write real Stop journal evidence without ever activating the seed runtime
    // or configuring a model. Storage admits the reply but does not kick a run.
    let runtime = RuntimeService::new_configured(
        store.clone(),
        Arc::new(ToolHost::new(&workspace, Default::default()).unwrap()),
        Arc::new(ProviderRegistry::new(ProviderCatalog::default()).unwrap()),
        PromptSettings::default(),
        RuntimeSettings::default(),
        tokio::sync::broadcast::channel(32).0,
    );
    runtime.recover().await.unwrap();
    let mut seeds = Vec::new();
    for (content, supersede_stop) in [
        ("synthetic reply for superseded Stop", true),
        ("synthetic reply for current Stop", false),
    ] {
        // Separate sessions: a legitimately resumed session could drain more
        // than one queued input, irrespective of what authorized its wake.
        let (session, member, leader) = {
            let mut s = store.lock().unwrap();
            let session = s
                .create_session(Uuid::new_v4(), "leader reply recovery fixture")
                .unwrap();
            s.set_team_mode(session.id, true).unwrap();
            let member = s.create_member(session.id, "member", None, "").unwrap();
            let leader = s
                .members(session.id)
                .unwrap()
                .into_iter()
                .find(|m| m.role == "leader")
                .unwrap();
            (session, member.id, leader.id)
        };
        runtime.stop(session.id, StopMode::Immediate).await.unwrap();
        let operation = Uuid::new_v4();
        let (marker, reply) = {
            let mut s = store.lock().unwrap();
            let marker = s.controls_versioned(session.id).unwrap().revision;
            let reply = s
                .send_message_with_operation(
                    session.id,
                    Some(member),
                    Some(leader),
                    content,
                    Some(operation),
                )
                .unwrap();
            (marker, reply)
        };
        assert!(reply.leader_directed);
        assert_eq!(reply.message.id, operation);
        if supersede_stop {
            runtime.stop(session.id, StopMode::Immediate).await.unwrap();
        }
        let latest = store
            .lock()
            .unwrap()
            .controls_versioned(session.id)
            .unwrap()
            .revision;
        assert_eq!(latest, marker + u64::from(supersede_stop));
        seeds.push(Seed {
            workspace: session.workspace_id,
            session: session.id,
            message: reply.message,
            marker,
            latest,
        });
    }
    assert!(!runtime.is_active());
    drop(runtime);
    drop(store);
    let [stale, current] = seeds.as_slice() else {
        unreachable!()
    };

    let rows = |data: &Path, seed: &Seed| {
        let db = rusqlite::Connection::open_with_flags(
            data.join("storage.sqlite3"),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        db.query_row(
            "SELECT m.content,m.status,i.origin,i.consumed_by,w.stop_revision,c.revision,c.user_stopped,
                    (SELECT count(*) FROM inputs WHERE session_id=s.id),
                    (SELECT count(*) FROM team_messages WHERE team_id=t.id),
                    (SELECT count(*) FROM runs WHERE session_id=s.id),
                    (SELECT count(*) FROM runs WHERE session_id=s.id AND status='completed' AND requests=1)
             FROM sessions s JOIN teams t ON t.root_session_id=s.id
             JOIN team_messages m ON m.team_id=t.id
             JOIN inputs i ON i.session_id=s.id AND i.id=m.id AND i.operation_id=m.id
                 AND i.created_at=m.created_at AND i.content=m.content
             JOIN team_leader_message_wakes w ON w.message_id=m.id
             JOIN session_controls c ON c.session_id=s.id
             WHERE s.workspace_id=?1 AND s.id=?2 AND t.id=?3 AND m.id=?4
                 AND m.sender_member_id=?5 AND m.recipient_member_id=?6 AND m.role='assistant'",
            rusqlite::params![seed.workspace.to_string(),seed.session.to_string(),seed.message.team_id.to_string(),
                seed.message.id.to_string(),seed.message.sender_member_id.unwrap().to_string(),
                seed.message.recipient_member_id.unwrap().to_string()],
            |r| Ok(json!({
                "content":r.get::<_, String>(0)?, "status":r.get::<_, String>(1)?,
                "origin":r.get::<_, String>(2)?, "consumed_by":r.get::<_, Option<String>>(3)?,
                "marker":r.get::<_, u64>(4)?, "revision":r.get::<_, u64>(5)?, "stopped":r.get::<_, bool>(6)?,
                "inputs":r.get::<_, u64>(7)?, "messages":r.get::<_, u64>(8)?,
                "runs":r.get::<_, u64>(9)?, "completed_one_request":r.get::<_, u64>(10)?,
            })),
        ).unwrap()
    };
    let journal = |data: &Path, seed: &Seed| -> Vec<Value> {
        fs::read_to_string(
            data.join("sessions")
                .join(seed.session.to_string())
                .join("events.jsonl"),
        )
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|e| {
            matches!(
                e["type"].as_str(),
                Some("control.stop" | "control.resume" | "request.snapshot")
            )
        })
        .collect()
    };
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    const FAKE_KEY: &str = "synthetic-leader-reply-key";
    write_loopback_catalog(&config, &listener, FAKE_KEY);
    let (backup, restored, restore_config) = cold_core_copy(root, &config);
    let baseline = seeds.iter().map(|seed| {
        let before = rows(&source, seed);
        assert_eq!(before, json!({
            "content":seed.message.content,"status":"delivered","origin":"team_message","consumed_by":null,
            "marker":seed.marker,"revision":seed.latest,"stopped":true,"inputs":1,"messages":1,
            "runs":0,"completed_one_request":0,
        }));
        let evidence = journal(&source, seed);
        assert_eq!(evidence.len(), (seed.latest - seed.marker + 1) as usize);
        for (revision, event) in (seed.marker..=seed.latest).zip(&evidence) {
            assert_eq!(event["type"], "control.stop");
            assert_eq!(event["payload"]["source"], "session.stop");
            assert_eq!(event["payload"]["revision"], revision);
        }
        for copy in [&backup, &restored] {
            assert_eq!(rows(copy, seed), before);
            assert_eq!(journal(copy, seed), evidence);
        }
        (before, evidence)
    }).collect::<Vec<_>>();

    let (arrivals, mut requests) = tokio::sync::mpsc::unbounded_channel::<Value>();
    let mock = axum::Router::new().route("/chat/completions", axum::routing::post(
        move |headers: HeaderMap, axum::Json(request): axum::Json<Value>| async move {
            assert_eq!(headers["authorization"], format!("Bearer {FAKE_KEY}"));
            arrivals.send(request).unwrap();
            let chunk = json!({"id":"fixture","model":"loopback","choices":[{"index":0,
                "delta":{"role":"assistant","content":"synthetic reply handled"},"finish_reason":"stop"}],
                "usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}});
            ([(CONTENT_TYPE, "text/event-stream")], format!("data: {chunk}\n\ndata: [DONE]\n\n"))
        },
    ));
    let server = tokio::spawn(async move { axum::serve(listener, mock).await.unwrap() });
    let token = new_token();
    let mut core = CoreProcess::spawn(&restore_config, Some(&token), &token);
    let api = Api::new(&core.wait_ready());
    let pid = core.pid();
    assert_ne!(wait_for_owned_plugin(pid, None, READY_TIMEOUT), pid);
    let request = tokio::time::timeout(IO_TIMEOUT, requests.recv())
        .await
        .unwrap_or_else(|_| panic!("current Stop was not woken\n{}", core.logs_text()))
        .unwrap();
    let messages = &request["messages"];
    assert!(
        messages.as_array().unwrap().iter().any(|row| {
            let body = row["content"].to_string();
            body.contains(&current.message.id.to_string())
                && body.contains(&current.message.content)
        }),
        "{messages}"
    );
    assert!(!messages.to_string().contains(&stale.message.id.to_string()));
    assert!(!messages.to_string().contains(&stale.message.content));
    // Wait for the admitted request to settle, not for a quiet-time guess.
    tokio::time::timeout(IO_TIMEOUT, async {
        while rows(&restored, current)["completed_one_request"] != 1 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("current run did not finish\n{}", core.logs_text()));
    let consumed = rows(&restored, current)["consumed_by"].clone();
    assert!(consumed.is_string());
    let cookie = login_cookie(&api, &token).await;
    for (id, seed) in seeds.iter().enumerate() {
        let listed = rpc_json(
            &api,
            &cookie,
            &rpc_request(
                json!(id),
                "team.message.list",
                json!({
                    "session_id":seed.session,"member_id":seed.message.recipient_member_id,
                }),
            ),
        )
        .await;
        let mut expected = json!(seed.message);
        if seed.session == current.session {
            expected["consumed_by"] = consumed.clone();
        }
        assert_eq!(ok_result(&listed), &json!([expected]));
    }
    let (mut core, status) = tokio::task::spawn_blocking(move || {
        let status = core.terminate_and_wait(EXIT_TIMEOUT);
        (core, status)
    })
    .await
    .unwrap();
    assert!(
        status.success(),
        "restored Core: {status}\n{}",
        core.logs_text()
    );
    core.stop();
    core.assert_token_hidden();
    assert_eq!(
        requests.try_recv(),
        Err(tokio::sync::mpsc::error::TryRecvError::Empty)
    );
    server.abort();

    for (seed, (before, evidence)) in seeds.iter().zip(&baseline) {
        for untouched in [&source, &backup] {
            assert_eq!(&rows(untouched, seed), before);
            assert_eq!(&journal(untouched, seed), evidence);
        }
    }
    assert_eq!(rows(&restored, stale), baseline[0].0);
    assert_eq!(journal(&restored, stale), baseline[0].1);
    let current_log = journal(&restored, current);
    assert_eq!(current_log.first(), baseline[1].1.first());
    let [_, resume, snapshot] = current_log.as_slice() else {
        panic!("{current_log:?}")
    };
    assert_eq!(resume["type"], "control.resume");
    assert_eq!(resume["payload"]["revision"], current.latest + 1);
    assert_eq!(
        resume["payload"]["team_message_id"],
        json!(current.message.id)
    );
    assert_eq!(snapshot["type"], "request.snapshot");
    assert_eq!(
        snapshot["payload"]["input_ids"],
        json!([current.message.id])
    );
    let event_id = snapshot["event_id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    let mut expected = baseline[1].0.clone();
    expected["stopped"] = json!(false);
    expected["revision"] = json!(current.latest + 1);
    assert_eq!(consumed, json!(event_id));
    expected["consumed_by"] = consumed;
    expected["runs"] = json!(1);
    expected["completed_one_request"] = json!(1);
    assert_eq!(rows(&restored, current), expected);
}
