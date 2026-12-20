//! Real-process end-to-end test for the explicit managed ingress restart.
//!
//! The test owns a private temporary directory, writes its own configuration and
//! starts the real progressive-agent binary, which in turn starts the real
//! webui binary. The restart request travels over the same loopback HTTP RPC
//! surface a browser uses; the only credential is a per-test token injected
//! explicitly into the core environment. No fixed port, real credential, shared
//! data directory or external network is used.
//!
//! The important ordering contract is exercised from the outside:
//!   1. rejected parameters must return an RPC error and leave the live
//!      process/endpoint/instance untouched;
//!   2. a valid plugin.restart must first deliver the forwarded
//!      result.accepted=true response, then drop the old client connection, reap
//!      the old plugin instance and start a fresh one - even though
//!      restart_attempts=0 leaves no automatic retry budget;
//!   3. the core must stay alive and never leak the token.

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

use futures_util::StreamExt;
use reqwest::{
    StatusCode,
    header::{CONTENT_TYPE, COOKIE, SET_COOKIE},
};
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream,
    tungstenite::{ClientRequestBuilder, http::Uri},
};
use uuid::Uuid;

/// Token variable used by every test; the core child never inherits a real value.
const TOKEN_ENV: &str = "PA_DEBUG_UI_TOKEN";
/// Bounded readiness wait. The core itself allows its plugin ten seconds.
const READY_TIMEOUT: Duration = Duration::from_secs(10);
/// Bound applied to every HTTP exchange and websocket frame.
const IO_TIMEOUT: Duration = Duration::from_secs(10);
/// Bound applied when waiting for the old websocket to close.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(10);
/// Bound applied when waiting for the replacement endpoint.
const RESTART_TIMEOUT: Duration = Duration::from_secs(15);
/// Upper bound on retained stderr lines: enough for diagnosis, never unbounded.
const MAX_LOG_LINES: usize = 4000;
/// Upper bound on one retained stderr line.
const MAX_LOG_CHARS: usize = 2048;

/// A per-test credential that is never a real one.
fn new_token() -> String {
    format!("pa-plugin-restart-test-{}", Uuid::new_v4())
}

/// Writes the TOML configuration next to a freshly created workspace directory.
///
/// restart_attempts is deliberately zero: an explicit restart must not depend on
/// the automatic retry budget. max_clients is one so that the old client must be
/// reclaimed before a fresh login can succeed. The plugin executable path is
/// escaped through serde_json::to_string so it is safe as a TOML basic string.
fn write_config(root: &Path, transport: &str) -> PathBuf {
    fs::create_dir_all(root.join("workspace")).expect("workspace directory must be creatable");
    let command = serde_json::to_string(&support::ingress::executable())
        .expect("webui path must encode as a TOML string");
    let text = format!(
        "data_dir = \"data\"\n\
         workspace_dir = \"workspace\"\n\
         max_clients = 1\n\
         log_level = \"info\"\n\
         \n\
         [ingress]\n\
         name = \"webui\"\n\
         command = {command}\n\
         {transport}\n\
         restart_attempts = 0\n\
         startup_timeout_ms = 10000\n\
         shutdown_timeout_ms = 3000\n\
         \n\
         [ingress.config]\n\
         bind = \"127.0.0.1\"\n\
         port = 0\n\
         token_env = \"{TOKEN_ENV}\"\n\
         idle_timeout_seconds = 1800\n",
    );
    let path = root.join("core.toml");
    fs::write(&path, text).expect("configuration must be writable");
    path
}

/// Extracts the endpoint from a core log line.
///
/// The line is: core initialized; endpoint=http://127.0.0.1:<port>; ...
/// and, after a restart: ingress restarted; endpoint=http://127.0.0.1:<port>.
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

/// Concatenates the regular files of one bounded directory in sorted order.
fn read_directory_text(path: &Path) -> String {
    let entries =
        fs::read_dir(path).unwrap_or_else(|error| panic!("read {}: {error}", path.display()));
    let mut paths: Vec<PathBuf> = entries
        .map(|entry| entry.expect("directory entry").path())
        .collect();
    paths.sort();
    let mut text = String::new();
    for entry in paths {
        if entry.is_file() {
            text.push_str(&fs::read_to_string(&entry).unwrap_or_default());
            text.push('\n');
        }
    }
    text
}

/// A core process owned by one test.
///
/// Stderr is drained by a dedicated OS thread (a bounded ring of lines is
/// retained) so a chatty core can never block on a full pipe. Every endpoint
/// reported by the core is forwarded over a channel: the readiness endpoint and
/// any replacement endpoint published by an explicit restart. Drop always kills
/// and reaps the process, including on panic paths.
struct CoreProcess {
    child: Option<Child>,
    logs: Arc<Mutex<Vec<String>>>,
    ready: Receiver<String>,
    reader: Option<std::thread::JoinHandle<()>>,
    token: String,
}

impl CoreProcess {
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
        #[cfg(windows)]
        for key in ["SystemRoot", "WINDIR", "TEMP", "TMP"] {
            if let Some(value) = std::env::var_os(key) {
                command.env(key, value);
            }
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

    /// Waits up to READY_TIMEOUT for the readiness line and returns its endpoint.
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

    /// Waits for the endpoint published by the restarted plugin instance.
    fn wait_next_endpoint(&mut self, limit: Duration) -> String {
        match self.ready.recv_timeout(limit) {
            Ok(endpoint) => endpoint,
            Err(RecvTimeoutError::Timeout) => panic!(
                "core did not report a replacement endpoint within {limit:?}; stderr:\n{}",
                self.logs_text()
            ),
            Err(RecvTimeoutError::Disconnected) => panic!(
                "core stderr closed while waiting for a replacement endpoint; stderr:\n{}",
                self.logs_text()
            ),
        }
    }

    /// Asserts that no replacement endpoint is published within duration.
    fn expect_no_endpoint(&mut self, duration: Duration) {
        match self.ready.recv_timeout(duration) {
            Ok(endpoint) => panic!("unexpected plugin restart endpoint: {endpoint}"),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                panic!("core stderr closed while expecting no restart endpoint")
            }
        }
    }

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
    headers: reqwest::header::HeaderMap,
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
            request = request.header(reqwest::header::ORIGIN, origin);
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

    async fn rpc(&self, cookie: Option<&str>, request: &Value) -> HttpOutcome {
        self.post("/rpc", Some(request), cookie, None).await
    }
}

type WsStream = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// Opens the websocket route with the session cookie and a same-origin Origin.
async fn ws_connect(endpoint: &str, cookie: &str, origin: &str) -> WsStream {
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
            .expect("websocket connection timed out")
            .unwrap_or_else(|error| panic!("websocket connection failed: {error}"));
    socket
}

/// Waits until the old client connection is closed by the shutting-down instance.
async fn wait_ws_closed(socket: &mut WsStream, limit: Duration) {
    let deadline = Instant::now() + limit;
    loop {
        let now = Instant::now();
        assert!(
            now < deadline,
            "old websocket stayed open for {limit:?} after plugin.restart"
        );
        match tokio::time::timeout(deadline - now, socket.next()).await {
            Err(_) => panic!("old websocket stayed open for {limit:?} after plugin.restart"),
            Ok(None) => return,
            Ok(Some(Err(_))) => return,
            Ok(Some(Ok(tokio_tungstenite::tungstenite::Message::Close(_)))) => return,
            // Notifications or heartbeats may still arrive before the close frame.
            Ok(Some(Ok(_))) => {}
        }
    }
}

/// Waits until the plugin listener answers its public health route.
///
/// The readiness log line is written as soon as the core validates the
/// handshake; the plugin's HTTP server is spawned immediately afterwards. A
/// bounded health poll keeps that tiny startup window from becoming a flake.
async fn wait_endpoint_ready(endpoint: &str, limit: Duration) {
    let deadline = Instant::now() + limit;
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_millis(300))
        .timeout(Duration::from_millis(800))
        .pool_max_idle_per_host(0)
        .build()
        .expect("health poll client must build");
    loop {
        match client.get(format!("{endpoint}/healthz")).send().await {
            Ok(response) if response.status() == StatusCode::OK => return,
            Ok(_) | Err(_) => {}
        }
        assert!(
            Instant::now() < deadline,
            "plugin endpoint {endpoint} did not become healthy within {limit:?}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Asserts the old plugin listener eventually refuses connections.
async fn assert_endpoint_closed(endpoint: &str, limit: Duration) {
    let deadline = Instant::now() + limit;
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_millis(300))
        .timeout(Duration::from_millis(800))
        .pool_max_idle_per_host(0)
        .build()
        .expect("probe HTTP client must build");
    loop {
        match client.get(format!("{endpoint}/healthz")).send().await {
            Err(_) => return,
            Ok(response) => {
                let status = response.status();
                assert!(
                    Instant::now() < deadline,
                    "old plugin endpoint still answered /healthz ({status}) after {limit:?}"
                );
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

fn rpc_request(id: Value, method: &str, params: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})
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

async fn fetch_plugin_status(api: &Api, cookie: &str) -> Value {
    let response = rpc_json(
        api,
        cookie,
        &rpc_request(json!(901), "plugin.status", json!({})),
    )
    .await;
    ok_result(&response).clone()
}

fn capabilities(info: &Value) -> Vec<&str> {
    info.get("capabilities")
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default()
}

fn plugin_entry(status: &Value) -> &Value {
    status
        .get("plugins")
        .and_then(Value::as_array)
        .and_then(|plugins| plugins.first())
        .unwrap_or_else(|| panic!("plugin.status has no plugins entry: {status}"))
}

fn instance_id(status: &Value) -> String {
    plugin_entry(status)["instance_id"]
        .as_str()
        .unwrap_or_else(|| panic!("plugin.status instance_id is not a string: {status}"))
        .to_owned()
}

fn status_endpoint(status: &Value) -> String {
    plugin_entry(status)["endpoint"]
        .as_str()
        .unwrap_or_else(|| panic!("plugin.status endpoint is not a string: {status}"))
        .to_owned()
}

/// The exact top-level field the UI uses to gate its explicit restart control.
fn restart_supported(status: &Value) -> bool {
    status.get("restart_supported").and_then(Value::as_bool) == Some(true)
}

/// An invalid plugin.restart params object must be a JSON-RPC error, never a
/// partially forwarded success and never a restart.
fn assert_restart_rejected(response: &Value, case: &str) {
    assert!(
        response.get("result").is_none(),
        "plugin.restart with {case} must return an error, got: {response}"
    );
    let error = response
        .get("error")
        .unwrap_or_else(|| panic!("plugin.restart with {case} is missing an error: {response}"));
    assert!(
        error.get("code").is_some_and(Value::is_i64),
        "plugin.restart with {case} must return a numeric error code: {error}"
    );
    assert!(
        error["message"]
            .as_str()
            .is_some_and(|message| !message.trim().is_empty()),
        "plugin.restart with {case} must return a non-empty error message: {error}"
    );
}

/// Polls plugin.status until the replacement instance is running.
async fn wait_for_running_instance(
    api: &Api,
    cookie: &str,
    old_instance: &str,
    limit: Duration,
) -> Value {
    let deadline = Instant::now() + limit;
    loop {
        let status = fetch_plugin_status(api, cookie).await;
        let fresh_running = status.get("state").and_then(Value::as_str) == Some("running")
            && restart_supported(&status)
            && status
                .get("plugins")
                .and_then(Value::as_array)
                .and_then(|plugins| plugins.first())
                .and_then(|plugin| plugin.get("instance_id"))
                .and_then(Value::as_str)
                .is_some_and(|instance| instance != old_instance);
        if fresh_running {
            return status;
        }
        assert!(
            Instant::now() < deadline,
            "restart did not reach a fresh running instance within {limit:?}: {status}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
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

/// Identifies the configured test plugin without scanning unrelated processes.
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

/// Waits for a plugin owned directly by this test core, matching its identity.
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

/// Waits until the old plugin process is no longer a child of the core.
#[cfg(target_os = "linux")]
fn wait_for_child_reaped(core_pid: u32, pid: u32, limit: Duration) {
    let deadline = Instant::now() + limit;
    loop {
        if !process_children(core_pid).contains(&pid) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "old plugin pid {pid} was not reaped within {limit:?}"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
}

#[tokio::test]
async fn explicit_restart_forwards_acceptance_then_replaces_instance_with_zero_budget() {
    explicit_restart_round_trip("").await;
}

#[tokio::test]
async fn managed_loopback_explicit_restart_replaces_instance_with_zero_budget() {
    explicit_restart_round_trip("transport = \"loopback\"").await;
}

#[cfg(target_os = "linux")]
const HOST_DEATH_FIXTURE: &str = "managed_loopback_host_death_fixture";
#[cfg(target_os = "linux")]
const BOOTSTRAP_WRITER_FIXTURE: &str = "managed_loopback_partial_bootstrap_writer";
#[cfg(target_os = "linux")]
const DEATH_FIXTURE_ENV: &str = "PA_TEST_RESTART_DEATH_FIXTURE";
#[cfg(target_os = "linux")]
const HOST_DEATH_VERIFIED: &str = "managed loopback host death verified";

#[cfg(target_os = "linux")]
fn death_fixture_args(name: &str) -> [&str; 4] {
    ["--ignored", "--exact", name, "--nocapture"]
}

#[cfg(target_os = "linux")]
fn death_fixture_context(name: &str, parent: nix::unistd::Pid) -> String {
    format!("{name}:{parent}")
}

#[cfg(target_os = "linux")]
fn death_fixture_command(name: &str) -> Command {
    let mut command = Command::new(std::env::current_exe().expect("test executable"));
    command.args(death_fixture_args(name)).env(
        DEATH_FIXTURE_ENV,
        death_fixture_context(name, nix::unistd::getpid()),
    );
    command
}

#[cfg(target_os = "linux")]
fn death_fixture_requested(name: &str) -> bool {
    use std::ffi::OsStr;

    // #[ignore] alone is bypassed by --include-ignored. Require the wrapper's
    // exact single-test invocation and a purpose bound to our actual parent.
    let context = death_fixture_context(name, nix::unistd::getppid());
    std::env::var_os(DEATH_FIXTURE_ENV).as_deref() == Some(OsStr::new(&context))
        && std::env::args_os()
            .skip(1)
            .eq(death_fixture_args(name).map(OsStr::new))
}

#[cfg(target_os = "linux")]
#[test]
fn managed_loopback_death_fixtures_are_inert_when_directly_selected() {
    use nix::unistd::{getpid, getppid};

    let directory = tempfile::tempdir().unwrap();
    // No real plugin is available: any attempt to resolve it must fail.
    let missing_plugin = directory.path().join("no-webui-for-direct-fixtures");
    for (name, other) in [
        (HOST_DEATH_FIXTURE, BOOTSTRAP_WRITER_FIXTURE),
        (BOOTSTRAP_WRITER_FIXTURE, HOST_DEATH_FIXTURE),
    ] {
        for (flag, context) in [
            ("--include-ignored", None),
            (
                "--include-ignored",
                Some(death_fixture_context(name, getpid())),
            ),
            ("--ignored", Some(death_fixture_context(other, getpid()))),
            ("--ignored", Some(death_fixture_context(name, getppid()))),
        ] {
            let mut command = Command::new(std::env::current_exe().unwrap());
            command
                .args([flag, "--exact", name, "--nocapture"])
                .env_clear()
                .env("TMPDIR", directory.path())
                .env("PA_TEST_INGRESS_EXECUTABLE", &missing_plugin);
            if let Some(context) = &context {
                command.env(DEATH_FIXTURE_ENV, context);
            }
            let output = command.output().expect("run directly selected fixture");
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                output.status.success()
                    && stdout.contains("1 passed;")
                    && !stdout.contains(HOST_DEATH_VERIFIED)
                    && !stdout.contains("owned-webui:"),
                "direct fixture {name} ({flag}, {context:?}) must be a no-op; status={}\nstdout:\n{stdout}\nstderr:\n{}",
                output.status,
                String::from_utf8_lossy(&output.stderr),
            );
        }
    }

    // The process-wide flag cannot be queried from the parent of a libtest
    // subprocess. Also call the unmarked entry here to observe the flag.
    let subreaper = nix::sys::prctl::get_child_subreaper().expect("read subreaper state");
    managed_loopback_host_death_fixture();
    assert_eq!(
        nix::sys::prctl::get_child_subreaper().expect("read subreaper state"),
        subreaper,
        "a directly invoked fixture must not change the process-wide subreaper flag",
    );
}

// Isolate Linux child-subreaper state in a fresh test process. When the Core
// dies hard, its WebUI is adopted here, not left to the test host's PID 1.
#[cfg(target_os = "linux")]
#[test]
fn managed_loopback_webui_exits_when_its_host_is_killed() {
    let output = death_fixture_command(HOST_DEATH_FIXTURE)
        .output()
        .expect("run dedicated host-death fixture");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains(HOST_DEATH_VERIFIED),
        "dedicated host-death fixture did not verify both lifecycle steps; status={}\nstdout:\n{stdout}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stderr),
    );
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "run by managed_loopback_webui_exits_when_its_host_is_killed in a dedicated subreaper"]
async fn managed_loopback_host_death_fixture() {
    if !death_fixture_requested(HOST_DEATH_FIXTURE) {
        return;
    }
    nix::sys::prctl::set_child_subreaper(true).expect("configure test adoption");
    // Declared first so the writer's kill-on-drop and CoreProcess cleanup run
    // before we sweep any adopted children, even if a PID was never reported.
    let _reap_children = ReapFixtureChildren;
    assert_plugin_exits_when_bootstrap_writer_dies().await;
    let directory = tempfile::tempdir().unwrap();
    let token = new_token();
    let config = write_config(directory.path(), "transport = \"loopback\"");
    let mut core = CoreProcess::spawn(&config, Some(&token), &token);
    let endpoint = core.wait_ready();
    wait_endpoint_ready(&endpoint, IO_TIMEOUT).await;
    let plugin = wait_for_owned_plugin(core.pid(), None, IO_TIMEOUT);
    let parent = core.child.as_mut().unwrap();
    parent.kill().unwrap();
    parent.wait().unwrap();
    assert!(
        wait_for_adopted_plugin(plugin, Duration::from_secs(6)).await,
        "owned WebUI did not exit after control socket EOF"
    );
    assert_endpoint_closed(&endpoint, IO_TIMEOUT).await;
    println!("{HOST_DEATH_VERIFIED}");
}

// A synthetic host can deterministically die with a partial bootstrap in its
// private pipe. It never starts Core or authenticates this WebUI instance.
#[cfg(target_os = "linux")]
#[test]
#[ignore = "bootstrap writer owned by the dedicated subreaper fixture"]
fn managed_loopback_partial_bootstrap_writer() {
    use progressive_agent::wire::loopback as auth;
    use std::io::Write;

    if !death_fixture_requested(BOOTSTRAP_WRITER_FIXTURE) {
        return;
    }
    let mut webui = Command::new(support::ingress::executable())
        .env_clear()
        .env(auth::ENV, auth::MODE)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut stdin = webui.stdin.take().unwrap();
    stdin.write_all(b"{").unwrap();
    println!("owned-webui:{}", webui.id());
    std::io::stdout().flush().unwrap();
    // Only the parent fixture signals this test binary. The child loses its
    // writer, observes EOF before LF, and never opens its public listener.
    let _ = webui.wait();
    drop(stdin);
}

#[cfg(target_os = "linux")]
async fn assert_plugin_exits_when_bootstrap_writer_dies() {
    use tokio::io::{AsyncBufReadExt, BufReader};
    let mut writer = tokio::process::Command::from(death_fixture_command(BOOTSTRAP_WRITER_FIXTURE))
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut output = BufReader::new(writer.stdout.take().unwrap()).lines();
    let plugin = tokio::time::timeout(IO_TIMEOUT, async {
        while let Some(line) = output.next_line().await.unwrap() {
            // libtest may prefix the test status on the same line.
            if let Some((_, pid)) = line.split_once("owned-webui:") {
                return pid.parse::<u32>().unwrap();
            }
        }
        panic!("bootstrap writer ended without reporting its owned child");
    })
    .await
    .unwrap();
    assert_eq!(process_parent(plugin), writer.id());
    writer.kill().await.unwrap();
    assert!(
        wait_for_adopted_plugin(plugin, Duration::from_secs(3)).await,
        "owned WebUI did not exit promptly after bootstrap pipe EOF"
    );
}

// This can only be used in the single-test subreaper: that process owns every
// child, including WebUI processes adopted before their PID could be recorded.
#[cfg(target_os = "linux")]
struct ReapFixtureChildren;

#[cfg(target_os = "linux")]
impl Drop for ReapFixtureChildren {
    fn drop(&mut self) {
        use nix::{
            errno::Errno,
            sys::{
                signal::{Signal, kill},
                wait::{WaitPidFlag, WaitStatus, waitpid},
            },
            unistd::Pid,
        };

        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match waitpid(None, Some(WaitPidFlag::WNOHANG)) {
                Err(Errno::ECHILD) => return,
                Ok(WaitStatus::StillAlive) if Instant::now() < deadline => {
                    for pid in process_children(std::process::id()) {
                        let pid = Pid::from_raw(pid as i32);
                        // Confirm it is still our child before signalling it.
                        if matches!(
                            waitpid(pid, Some(WaitPidFlag::WNOHANG)),
                            Ok(WaitStatus::StillAlive)
                        ) {
                            let _ = kill(pid, Signal::SIGKILL);
                        }
                    }
                    std::thread::sleep(Duration::from_millis(25));
                }
                Ok(WaitStatus::StillAlive) => {
                    eprintln!("timed out reaping dedicated fixture children");
                    return;
                }
                Ok(_) | Err(Errno::EINTR) => {}
                Err(error) => {
                    eprintln!("could not reap dedicated fixture children: {error}");
                    return;
                }
            }
        }
    }
}

#[cfg(target_os = "linux")]
async fn wait_for_adopted_plugin(plugin: u32, limit: Duration) -> bool {
    use nix::{
        errno::Errno,
        sys::wait::{WaitPidFlag, WaitStatus, waitpid},
        unistd::Pid,
    };
    let pid = Pid::from_raw(plugin as i32);
    let deadline = Instant::now() + limit;
    loop {
        match waitpid(pid, Some(WaitPidFlag::WNOHANG)) {
            Ok(WaitStatus::StillAlive) if Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(25)).await
            }
            // ReapFixtureChildren owns cleanup on timeout or panic.
            Ok(WaitStatus::StillAlive) => return false,
            Ok(WaitStatus::Exited(_, _) | WaitStatus::Signaled(_, _, _)) => return true,
            Err(Errno::EINTR) => {}
            result => panic!("unexpected owned child state: {result:?}"),
        }
    }
}

async fn explicit_restart_round_trip(transport: &str) {
    let directory = tempfile::tempdir().expect("temporary directory");
    let token = new_token();
    let config = write_config(directory.path(), transport);

    let mut core = CoreProcess::spawn(&config, Some(&token), &token);
    let endpoint_before = core.wait_ready();
    assert!(
        core.is_running(),
        "core must stay alive after readiness; stderr:\n{}",
        core.logs_text()
    );
    assert!(
        !core.logs_text().contains(&token),
        "authentication token leaked into core stderr:\n{}",
        core.logs_text()
    );

    let api_before = Api::new(&endpoint_before);
    wait_endpoint_ready(&endpoint_before, IO_TIMEOUT).await;
    let cookie_before = login_cookie(&api_before, &token).await;

    let info_before = system_info(&api_before, &cookie_before).await;
    assert_eq!(info_before["ready"], true);
    let before_capabilities = capabilities(&info_before);
    assert!(
        before_capabilities.contains(&"plugin.status"),
        "system.info must advertise plugin.status: {info_before}"
    );
    assert!(
        before_capabilities.contains(&"plugin.restart"),
        "system.info must advertise plugin.restart: {info_before}"
    );

    let status_before = fetch_plugin_status(&api_before, &cookie_before).await;
    assert_eq!(status_before["state"], "running");
    assert!(
        restart_supported(&status_before),
        "a running managed ingress must report restart_supported=true: {status_before}"
    );
    assert_eq!(status_before["restart_attempt"], 0);
    assert_eq!(status_before["capacity"]["used"], 1);
    assert_eq!(status_before["capacity"]["limit"], 1);
    let old_instance = instance_id(&status_before);
    assert_eq!(status_endpoint(&status_before), endpoint_before);
    assert_eq!(plugin_entry(&status_before)["state"], "running");
    assert_eq!(plugin_entry(&status_before)["restart_attempt"], 0);

    // A live websocket represents the old client connection that must be dropped.
    let mut old_socket = ws_connect(&endpoint_before, &cookie_before, &endpoint_before).await;

    #[cfg(target_os = "linux")]
    let old_plugin_pid = {
        let core_pid = core.pid();
        let pid = wait_for_owned_plugin(core_pid, None, Duration::from_secs(10));
        assert_eq!(process_parent(pid), Some(core_pid));
        pid
    };

    // 1a. confirm:false is an error and must not restart anything.
    let refused = rpc_json(
        &api_before,
        &cookie_before,
        &rpc_request(json!(10), "plugin.restart", json!({"confirm": false})),
    )
    .await;
    assert_restart_rejected(&refused, "confirm=false");
    assert!(
        !refused.to_string().contains(&token),
        "rejected restart response leaked the token: {refused}"
    );

    // 1b. unknown fields are rejected as well.
    let unknown = rpc_json(
        &api_before,
        &cookie_before,
        &rpc_request(
            json!(11),
            "plugin.restart",
            json!({"confirm": true, "unexpected": true}),
        ),
    )
    .await;
    assert_restart_rejected(&unknown, "an unknown field");

    // Neither rejected call may publish a replacement endpoint or replace the
    // process/instance. The old endpoint must keep serving the same client.
    core.expect_no_endpoint(Duration::from_secs(2));
    let status_unchanged = fetch_plugin_status(&api_before, &cookie_before).await;
    assert_eq!(instance_id(&status_unchanged), old_instance);
    assert_eq!(status_endpoint(&status_unchanged), endpoint_before);
    assert_eq!(status_unchanged["state"], "running");
    assert_eq!(status_unchanged["restart_attempt"], 0);
    assert_eq!(status_unchanged["capacity"]["used"], 1);
    let health = api_before.get("/healthz").await;
    assert_eq!(
        health.status,
        StatusCode::OK,
        "old endpoint must keep serving after rejected restarts: {}",
        health.text()
    );
    assert_eq!(health.json()["ready"], true);
    #[cfg(target_os = "linux")]
    {
        let core_pid = core.pid();
        assert!(
            process_children(core_pid).contains(&old_plugin_pid),
            "rejected plugin.restart replaced the plugin process"
        );
        assert_eq!(process_parent(old_plugin_pid), Some(core_pid));
    }
    assert!(
        core.is_running(),
        "core must stay alive after rejected restarts; stderr:\n{}",
        core.logs_text()
    );

    // 2. The valid restart must first deliver the forwarded accepted response.
    let accepted_outcome = api_before
        .rpc(
            Some(&cookie_before),
            &rpc_request(json!(20), "plugin.restart", json!({"confirm": true})),
        )
        .await;
    assert_eq!(
        accepted_outcome.status,
        StatusCode::OK,
        "the forwarded accepted response must reach the caller before shutdown; body: {}",
        accepted_outcome.text()
    );
    let accepted = accepted_outcome.json();
    let accepted_result = ok_result(&accepted);
    assert_eq!(
        accepted_result["accepted"], true,
        "plugin.restart must forward result.accepted=true: {accepted}"
    );
    assert!(
        !accepted.to_string().contains(&token),
        "accepted restart response leaked the token: {accepted}"
    );

    // Only after the accepted response may the old connection be dropped.
    wait_ws_closed(&mut old_socket, CLOSE_TIMEOUT).await;

    // A fresh plugin process/instance must replace the old one even though the
    // automatic restart budget is zero.
    let endpoint_after = core.wait_next_endpoint(RESTART_TIMEOUT);
    assert_ne!(
        endpoint_after, endpoint_before,
        "an explicit restart must bind a new endpoint"
    );
    assert!(
        core.is_running(),
        "core must survive the explicit restart; stderr:\n{}",
        core.logs_text()
    );

    #[cfg(target_os = "linux")]
    {
        let core_pid = core.pid();
        let new_pid =
            wait_for_owned_plugin(core_pid, Some(old_plugin_pid), Duration::from_secs(15));
        assert_ne!(new_pid, old_plugin_pid, "plugin process was not replaced");
        assert_eq!(process_parent(new_pid), Some(core_pid));
        wait_for_child_reaped(core_pid, old_plugin_pid, Duration::from_secs(10));
    }

    // The old client reference/session cannot be used against the new instance.
    let api_after = Api::new(&endpoint_after);
    wait_endpoint_ready(&endpoint_after, IO_TIMEOUT).await;
    let stale = api_after
        .rpc(
            Some(&cookie_before),
            &rpc_request(json!(30), "system.info", json!({})),
        )
        .await;
    assert_eq!(
        stale.status,
        StatusCode::UNAUTHORIZED,
        "the old client must not be accepted by the new instance: {}",
        stale.text()
    );
    assert!(stale.set_cookie().is_none());

    // A fresh login succeeds because the old instance's client capacity was
    // reclaimed, and it yields a different logical client/session.
    let cookie_after = login_cookie(&api_after, &token).await;
    assert_ne!(cookie_after, cookie_before);

    let status_after =
        wait_for_running_instance(&api_after, &cookie_after, &old_instance, RESTART_TIMEOUT).await;
    let new_instance = instance_id(&status_after);
    assert_ne!(new_instance, old_instance);
    assert_eq!(status_endpoint(&status_after), endpoint_after);
    assert_eq!(status_after["state"], "running");
    assert!(
        restart_supported(&status_after),
        "the replacement instance must keep reporting restart_supported=true: {status_after}"
    );
    assert_eq!(
        status_after["restart_attempt"], 0,
        "an explicit restart must not consume or pollute the automatic retry budget: {status_after}"
    );
    assert_eq!(plugin_entry(&status_after)["restart_attempt"], 0);
    assert_eq!(status_after["capacity"]["used"], 1);
    assert_eq!(status_after["capacity"]["limit"], 1);
    assert!(
        !status_after.to_string().contains(&token),
        "plugin.status leaked the token: {status_after}"
    );

    // Management/business RPC must work again once the fresh client is open.
    let info_after = system_info(&api_after, &cookie_after).await;
    assert_eq!(info_after["ready"], true);
    let after_capabilities = capabilities(&info_after);
    assert!(after_capabilities.contains(&"plugin.restart"));
    assert!(after_capabilities.contains(&"plugin.status"));
    let created = rpc_json(
        &api_after,
        &cookie_after,
        &rpc_request(
            json!(40),
            "session.create",
            json!({"operation_id": Uuid::new_v4(), "title": "after plugin restart"}),
        ),
    )
    .await;
    assert!(
        ok_result(&created)["id"].is_string(),
        "session.create failed after restart: {created}"
    );
    let listed = rpc_json(
        &api_after,
        &cookie_after,
        &rpc_request(json!(41), "session.list", json!({})),
    )
    .await;
    assert_eq!(
        ok_result(&listed)["sessions"]
            .as_array()
            .map(|sessions| sessions.len()),
        Some(1usize)
    );

    // The old listener is gone; only the replacement endpoint serves.
    assert_endpoint_closed(&endpoint_before, Duration::from_secs(10)).await;
    assert!(
        core.is_running(),
        "core must remain alive while the replacement instance serves; stderr:\n{}",
        core.logs_text()
    );
    let logs = core.logs_text();
    assert!(
        !logs.contains(&token),
        "authentication token leaked into core stderr after restart:\n{logs}"
    );

    // 3. Cleanup and no token leak through the whole lifecycle.
    core.stop();
    core.assert_token_hidden();
    assert!(
        !core.logs_text().contains(&token),
        "authentication token leaked into core stderr after shutdown:\n{}",
        core.logs_text()
    );
    let log_directory = directory.path().join("data").join("logs");
    assert!(
        log_directory.is_dir(),
        "core log directory is missing: {}",
        log_directory.display()
    );
    let persisted_logs = read_directory_text(&log_directory);
    assert!(
        !persisted_logs.contains(&token),
        "authentication token leaked into the persisted core log"
    );
}
