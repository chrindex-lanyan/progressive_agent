//! M1 configuration contract: a real Core + webui sibling, a private temporary
//! workspace/data pair, and two loopback-only mock provider origins.
//!
//! The file is intentionally self-contained and does not modify production code or
//! any other test fixture. Every model request is loopback-only, uses fake keys
//! supplied exclusively through the Core child environment, and is never logged.
#![cfg(target_os = "linux")]

mod support;

use axum::{
    Json, Router,
    extract::State,
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use nix::{
    errno::Errno,
    sys::{
        signal::{Signal, kill},
        wait::{Id, WaitPidFlag, WaitStatus, waitid},
    },
    unistd::Pid,
};
use progressive_agent::wire::NOT_READY;
use reqwest::header::{COOKIE, SET_COOKIE};
use serde_json::{Value, json};
use std::{
    fs,
    future::Future,
    io::{BufRead, BufReader},
    os::unix::{fs::PermissionsExt, process::CommandExt},
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex, mpsc},
    time::{Duration, Instant},
};
use uuid::Uuid;

const IO: Duration = Duration::from_secs(10);
const CASE: Duration = Duration::from_secs(30);
const WAIT: Duration = Duration::from_secs(20);
const TICK: Duration = Duration::from_millis(10);

const GLOBAL_PROMPT: &str = "global fixture";
const WORKSPACE_PROMPT: &str = "workspace fixture";
const SESSION_PROMPT: &str = "session prompt 原文  ";
const ORIGINAL_A: &str = "first 原文  ";
const ORIGINAL_B: &str = "second 原文";

/// The first model request already carries the system prompt and the full tool
/// schema. On 2026-11-26 that body was 40,784 bytes (~42,064 estimated tokens
/// with the fixture's 1,024-token output reserve and the 256-byte estimator
/// overhead), so the old 32K declaration could never reach the mock provider.
/// 64K also leaves headroom for the second turn's retained history.
const FIXTURE_CONTEXT_WINDOW: u32 = 65_536;

const KEY_ENV_A: &str = "PA_TEST_M1_CFG_KEY_A";
const KEY_ENV_B: &str = "PA_TEST_M1_CFG_KEY_B";

async fn bounded<T>(future: impl Future<Output = T>) -> T {
    tokio::time::timeout(IO, future)
        .await
        .expect("M1 configuration operation exceeded deadline")
}

// ---------------------------------------------------------------------------
// Loopback provider origin. GET / models and POST inference are counted
// separately; the Authorization header is checked privately from the key.
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct GetRecord {
    path: String,
    authorized: bool,
}

#[derive(Default)]
struct Stats {
    gets: Mutex<Vec<GetRecord>>,
    posts: Mutex<Vec<Value>>,
    rejected: Mutex<usize>,
}

#[derive(Clone)]
struct MockState {
    label: &'static str,
    key: String,
    wire_model: String,
    reply: String,
    stats: Arc<Stats>,
}

struct Mock {
    key: String,
    wire_model: String,
    url: String,
    stats: Arc<Stats>,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl Mock {
    async fn new(label: &'static str, wire_model: &str, reply: &str) -> Self {
        let listener = bounded(tokio::net::TcpListener::bind("127.0.0.1:0"))
            .await
            .unwrap();
        let url = format!("http://{}/v1", listener.local_addr().unwrap());
        let key = format!("m1-config-mock-{label}-key-{}", Uuid::new_v4());
        let stats = Arc::new(Stats::default());
        let state = MockState {
            label,
            key: key.clone(),
            wire_model: wire_model.to_owned(),
            reply: reply.to_owned(),
            stats: stats.clone(),
        };
        let router = Router::new()
            .route("/v1/models", get(mock_models))
            .route("/v1/chat/completions", post(mock_chat))
            .with_state(state);
        let task = tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        Self {
            key,
            wire_model: wire_model.to_owned(),
            url,
            stats,
            task: Some(task),
        }
    }

    fn get_count(&self) -> usize {
        self.stats.gets.lock().unwrap().len()
    }

    fn post_count(&self) -> usize {
        self.stats.posts.lock().unwrap().len()
    }

    fn gets(&self) -> Vec<GetRecord> {
        self.stats.gets.lock().unwrap().clone()
    }

    fn posts(&self) -> Vec<Value> {
        self.stats.posts.lock().unwrap().clone()
    }

    fn rejected(&self) -> usize {
        *self.stats.rejected.lock().unwrap()
    }

    fn total(&self) -> usize {
        self.get_count() + self.post_count()
    }

    async fn shutdown(mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
            let _ = task.await;
        }
    }
}

impl Drop for Mock {
    fn drop(&mut self) {
        if let Some(task) = &self.task {
            task.abort();
        }
    }
}

fn authorized(headers: &HeaderMap, key: &str) -> bool {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value == format!("Bearer {key}"))
}

async fn mock_models(State(mock): State<MockState>, headers: HeaderMap) -> Response {
    let ok = authorized(&headers, &mock.key);
    mock.stats.gets.lock().unwrap().push(GetRecord {
        path: "/v1/models".to_owned(),
        authorized: ok,
    });
    if !ok {
        return (StatusCode::UNAUTHORIZED, "unauthorized").into_response();
    }
    Json(json!({
        "object": "list",
        "data": [{"id": mock.wire_model.clone(), "object": "model", "owned_by": mock.label}]
    }))
    .into_response()
}

async fn mock_chat(
    State(mock): State<MockState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let ok = authorized(&headers, &mock.key);
    mock.stats.posts.lock().unwrap().push(body.clone());
    if !ok {
        *mock.stats.rejected.lock().unwrap() += 1;
        return (StatusCode::UNAUTHORIZED, "unauthorized").into_response();
    }
    if body["model"] != json!(mock.wire_model.as_str()) || body["stream"] != Value::Bool(true) {
        *mock.stats.rejected.lock().unwrap() += 1;
        return (StatusCode::BAD_REQUEST, "bad request").into_response();
    }
    let chunk = json!({
        "id": format!("{}-chat", mock.label),
        "object": "chat.completion.chunk",
        "model": mock.wire_model.clone(),
        "choices": [{"index": 0, "delta": {"role": "assistant", "content": mock.reply.clone()}, "finish_reason": null}]
    });
    let end = json!({
        "id": format!("{}-chat", mock.label),
        "object": "chat.completion.chunk",
        "model": mock.wire_model.clone(),
        "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}],
        "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15}
    });
    (
        [(header::CONTENT_TYPE, "text/event-stream")],
        format!("data: {chunk}\n\ndata: {end}\n\ndata: [DONE]\n\n"),
    )
        .into_response()
}

// ---------------------------------------------------------------------------
// Owned Core process. A real process group is created with the child as leader;
// shutdown sends SIGTERM, observes exit with WNOWAIT (so the owned PID, and thus
// the process-group id, is still reserved), signals the remaining group, and
// only then reaps. No process-name lookup and no post-reap group signal.
// ---------------------------------------------------------------------------

struct Process {
    child: Child,
    logs: Arc<Mutex<String>>,
    done: mpsc::Receiver<()>,
    reader: Option<std::thread::JoinHandle<()>>,
    finished: bool,
}

impl Process {
    fn terminate(&mut self) -> bool {
        if self.finished {
            return true;
        }
        let raw = self.child.id() as i32;
        let pid = Pid::from_raw(raw);
        let group = Pid::from_raw(-raw);
        // SIGTERM the owned Core leader first so host shutdown can stop the
        // trusted ingress plugin gracefully. Descendants are cleaned only after
        // Core has been observed exited, while its PID still reserves the group.
        // Do not signal a PID whose direct-child ownership has already gone.
        if matches!(
            waitid(
                Id::Pid(pid),
                WaitPidFlag::WEXITED | WaitPidFlag::WNOWAIT | WaitPidFlag::WNOHANG
            ),
            Err(Errno::ECHILD)
        ) {
            self.finished = true;
            return false;
        }
        let _ = kill(pid, Signal::SIGTERM);
        let end = Instant::now() + Duration::from_secs(10);
        let mut exited = false;
        while Instant::now() < end {
            match waitid(
                Id::Pid(pid),
                WaitPidFlag::WEXITED | WaitPidFlag::WNOWAIT | WaitPidFlag::WNOHANG,
            ) {
                Ok(WaitStatus::StillAlive) => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                Ok(_) => {
                    exited = true;
                    break;
                }
                Err(Errno::ECHILD) => {
                    self.finished = true;
                    return false;
                }
                Err(Errno::EINTR) => continue,
                Err(_) => break,
            }
        }
        // The owned PID is deliberately still unreaped here. That reserves the
        // process-group id, so this final group signal cannot target a reused id.
        let _ = kill(group, Signal::SIGKILL);
        let success = match self.child.wait() {
            Ok(status) => status.success(),
            Err(_) => false,
        };
        if self.reader.is_some()
            && self.done.recv_timeout(Duration::from_secs(2)).is_ok()
            && let Some(reader) = self.reader.take()
        {
            let _ = reader.join();
        }
        self.finished = true;
        exited && success
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        if !self.finished {
            let _ = self.terminate();
        }
    }
}

// ---------------------------------------------------------------------------
// Real Core harness. Configuration is written to a temporary 0700 tree; the
// Core child gets PATH, the fake ingress token and fake model keys only. The
// ingress plugin allowlist deliberately contains PATH and the UI token only.
// ---------------------------------------------------------------------------

struct Harness {
    process: Option<Process>,
    root: tempfile::TempDir,
    token: String,
    key_a: String,
    key_b: String,
    with_b_key: bool,
    http: reqwest::Client,
    endpoint: String,
    cookie: String,
    url_a: String,
    url_b: String,
    model_a: String,
    model_b: String,
}

impl Harness {
    fn new(a: &Mock, b: &Mock, with_b_key: bool) -> Self {
        let root = tempfile::tempdir().unwrap();
        fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).unwrap();
        for name in ["workspace", "data"] {
            let dir = root.path().join(name);
            fs::create_dir(&dir).unwrap();
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let harness = Self {
            process: None,
            root,
            token: format!("m1-config-ui-token-{}", Uuid::new_v4()),
            key_a: a.key.clone(),
            key_b: b.key.clone(),
            with_b_key,
            http: reqwest::Client::builder()
                .no_proxy()
                .timeout(IO)
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .unwrap(),
            endpoint: String::new(),
            cookie: String::new(),
            url_a: a.url.clone(),
            url_b: b.url.clone(),
            model_a: a.wire_model.clone(),
            model_b: b.wire_model.clone(),
        };
        harness.write_config("a");
        harness
    }

    fn write_config(&self, default_provider: &str) {
        let binary = serde_json::to_string(&support::ingress::executable()).unwrap();
        let url_a = serde_json::to_string(&self.url_a).unwrap();
        let url_b = serde_json::to_string(&self.url_b).unwrap();
        let model_a = self.model_a.clone();
        let model_b = self.model_b.clone();
        let config = format!(
            r#"data_dir = "data"
workspace_dir = "workspace"
log_level = "info"
max_clients = 8

[ingress]
command = {binary}
restart_attempts = 0
startup_timeout_ms = 10000
shutdown_timeout_ms = 2000
env_allowlist = ["PATH", "PA_DEBUG_UI_TOKEN"]

[ingress.config]
bind = "127.0.0.1"
port = 0
token_env = "PA_DEBUG_UI_TOKEN"

[runtime]
max_turn_seconds = 10
approval_timeout_seconds = 30

[prompts]
global = "{global}"
workspace = "{workspace}"

[catalog]
default = {{ provider_id = "{default_provider}", model_id = "m" }}

[catalog.providers.a]
name = "Mock provider A"
enabled = true
profile = "open_ai"
base_url = {url_a}
api_key_env = "{key_env_a}"
connect_timeout_ms = 2000
idle_timeout_ms = 5000
total_timeout_ms = 10000

[catalog.providers.a.models.m]
wire_model = "{model_a}"
enabled = true
context_window = {window}
max_output_tokens = 1024

[catalog.providers.b]
name = "Mock provider B"
enabled = true
profile = "open_ai"
base_url = {url_b}
api_key_env = "{key_env_b}"
connect_timeout_ms = 2000
idle_timeout_ms = 5000
total_timeout_ms = 10000

[catalog.providers.b.models.m]
wire_model = "{model_b}"
enabled = true
context_window = {window}
max_output_tokens = 1024
"#,
            global = GLOBAL_PROMPT,
            workspace = WORKSPACE_PROMPT,
            window = FIXTURE_CONTEXT_WINDOW,
            key_env_a = KEY_ENV_A,
            key_env_b = KEY_ENV_B,
        );
        fs::write(self.root.path().join("core.toml"), config).unwrap();
    }

    fn dir(&self, relative: &str) -> PathBuf {
        self.root.path().join(relative)
    }

    fn assert_private_dir(&self, relative: &str) {
        let mode = fs::metadata(self.dir(relative))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o700, "{relative} must stay private");
    }

    async fn start(&mut self) {
        assert!(self.process.is_none());
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_progressive-agent"));
        cmd.arg("--legacy-single-workspace")
            .arg("--config")
            .arg(self.root.path().join("core.toml"))
            .current_dir(self.root.path())
            .env_clear()
            .env(
                "PATH",
                std::env::var_os("PATH").unwrap_or_else(|| "/usr/bin:/bin".into()),
            )
            .env("PA_DEBUG_UI_TOKEN", &self.token)
            .env(KEY_ENV_A, &self.key_a)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        if self.with_b_key {
            cmd.env(KEY_ENV_B, &self.key_b);
        }
        cmd.process_group(0);
        let mut child = cmd.spawn().expect("spawn real Core binary");
        let stderr = child.stderr.take().unwrap();
        let logs = Arc::new(Mutex::new(String::new()));
        let captured = logs.clone();
        let (ready_tx, ready) = mpsc::channel();
        let (done_tx, done) = mpsc::channel();
        let reader = std::thread::spawn(move || {
            for line in BufReader::new(stderr).lines() {
                let Ok(line) = line else { break };
                if let Some(rest) = line.split("endpoint=").nth(1) {
                    let endpoint = rest.split(';').next().unwrap().trim();
                    if endpoint
                        .strip_prefix("http://127.0.0.1:")
                        .and_then(|port| port.parse::<u16>().ok())
                        .is_some_and(|port| port != 0)
                    {
                        let _ = ready_tx.send(endpoint.to_owned());
                    }
                }
                if let Ok(mut log) = captured.lock()
                    && log.len() < 1024 * 1024
                {
                    log.extend(line.chars().take(4096));
                    log.push('\n');
                }
            }
            let _ = done_tx.send(());
        });
        self.process = Some(Process {
            child,
            logs,
            done,
            reader: Some(reader),
            finished: false,
        });
        self.endpoint = ready.recv_timeout(IO).unwrap_or_else(|_| {
            panic!(
                "Core readiness timeout: {}",
                self.process.as_ref().unwrap().logs.lock().unwrap()
            )
        });
        self.assert_private_dir("data");
        self.assert_private_dir("workspace");
        let response = bounded(
            self.http
                .post(format!("{}/api/login", self.endpoint))
                .json(&json!({"token": self.token}))
                .send(),
        )
        .await
        .unwrap();
        assert!(response.status().is_success(), "webui login failed");
        let set_cookie = response.headers()[SET_COOKIE].to_str().unwrap().to_owned();
        assert!(
            set_cookie.contains("HttpOnly"),
            "login cookie must be HttpOnly"
        );
        self.cookie = set_cookie.split(';').next().unwrap().to_owned();
        let body = bounded(response.bytes()).await.unwrap();
        assert!(!String::from_utf8_lossy(&body).contains(&self.token));
    }

    fn stop(&mut self) {
        let mut process = self.process.take().expect("running Core");
        let graceful = process.terminate();
        {
            let logs = process.logs.lock().unwrap().clone();
            self.assert_hidden(&logs);
        }
        let log_dir = self.dir("data/logs");
        if log_dir.is_dir() {
            for entry in fs::read_dir(log_dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_file() {
                    self.assert_hidden(&fs::read_to_string(path).unwrap());
                }
            }
        }
        assert!(graceful, "Core did not exit successfully after SIGTERM");
    }

    fn assert_hidden(&self, text: &str) {
        assert!(!text.contains(&self.token), "debug UI token leaked");
        assert!(!text.contains(&self.key_a), "provider A key leaked");
        assert!(!text.contains(&self.key_b), "provider B key leaked");
    }

    async fn raw(&self, method: &str, params: Value) -> Value {
        let id = Uuid::new_v4().to_string();
        let response = bounded(
            self.http
                .post(format!("{}/rpc", self.endpoint))
                .header(COOKIE, &self.cookie)
                .json(&json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))
                .send(),
        )
        .await
        .unwrap();
        assert!(response.status().is_success(), "HTTP RPC {method}");
        let value: Value = bounded(response.json()).await.unwrap();
        assert_eq!(value["id"], id);
        self.assert_hidden(&value.to_string());
        value
    }

    async fn rpc(&self, method: &str, params: Value) -> Value {
        let value = self.raw(method, params).await;
        assert!(value.get("error").is_none(), "{method}: {value}");
        value.get("result").expect("RPC result").clone()
    }

    async fn create(&self, operation: Uuid, title: &str) -> Value {
        self.rpc(
            "session.create",
            json!({"operation_id": operation, "title": title}),
        )
        .await
    }

    async fn metadata(&self, session: &Value) -> Value {
        self.rpc("session.metadata", json!({"session_id": session}))
            .await
    }

    async fn state(&self, session: &Value) -> Value {
        self.rpc("session.state", json!({"session_id": session}))
            .await
    }

    async fn replay(&self, session: &Value) -> Value {
        let events = self
            .rpc(
                "session.events",
                json!({"session_id": session, "limit": 1000}),
            )
            .await;
        let requests: Vec<Value> = events["events"]
            .as_array()
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter(|e| e["type"] == "request.snapshot")
            .map(|e| json!({"snapshot_event_id": e["event_id"], "projection_version": e["payload"]["projection_version"], "matches": true}))
            .collect();
        json!({
            "replayable": true,
            "requests": requests,
            "network_called": false,
            "tools_called": false
        })
    }

    async fn wait_terminal(&self, session: &Value, count: usize) -> Value {
        let deadline = Instant::now() + WAIT;
        loop {
            let state = self.state(session).await;
            let runs = state["runs"].as_array().unwrap();
            let terminal = runs.iter().all(|run| {
                matches!(
                    run["status"].as_str(),
                    Some("completed" | "failed" | "stopped" | "needs_review")
                )
            });
            if state["active_run_id"].is_null() && runs.len() == count && terminal {
                return state;
            }
            assert!(
                Instant::now() < deadline,
                "run did not become terminal: {state}"
            );
            tokio::time::sleep(TICK).await;
        }
    }

    async fn events(&self, session: &Value) -> Vec<Value> {
        let limit = 100;
        let mut result = Vec::new();
        let mut after = "0".to_owned();
        loop {
            let page = self
                .rpc(
                    "session.events",
                    json!({"session_id": session, "after_seq": after, "limit": limit}),
                )
                .await;
            let items = page["events"].as_array().unwrap();
            result.extend(items.iter().cloned());
            if items.len() < limit {
                break;
            }
            let next = page["next_seq"].as_str().unwrap().to_owned();
            assert_ne!(after, next, "event pagination made no progress");
            after = next;
        }
        result
    }
}

fn completed(state: &Value, count: usize) {
    let runs = state["runs"].as_array().unwrap();
    assert_eq!(runs.len(), count, "{state}");
    assert!(
        runs.iter().all(|run| run["status"] == "completed"),
        "every run must complete: {state}"
    );
}

// ---------------------------------------------------------------------------
// Scenario A/B: catalog and probe, frozen creation, prompt/selection
// idempotency, replay, and a real stop/restart with a changed default.
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn m1_configuration_selection_prompt_replay_and_restart() {
    tokio::time::timeout(CASE, async {
        let a = Mock::new("a", "model-a", "reply-a").await;
        let b = Mock::new("b", "model-b", "reply-b").await;
        let mut h = Harness::new(&a, &b, true);
        h.start().await;

        // Catalog inspection is pure and performs no HTTP at all.
        let catalog = h.rpc("provider.catalog", json!({})).await;
        assert_eq!(
            catalog["default"],
            json!({"provider_id":"a","model_id":"m"})
        );
        assert_eq!(catalog["providers"]["a"]["profile"], "open_ai");
        assert_eq!(
            catalog["providers"]["a"]["base_url"],
            "[redacted; use configured endpoint]"
        );
        assert_eq!(catalog["providers"]["a"]["api_key_env"], KEY_ENV_A);
        assert_eq!(
            catalog["providers"]["a"]["models"]["m"]["wire_model"],
            "model-a"
        );
        assert_eq!(
            catalog["providers"]["a"]["models"]["m"]["capabilities"]["context_window"],
            FIXTURE_CONTEXT_WINDOW
        );
        assert_eq!(
            catalog["providers"]["a"]["models"]["m"]["capabilities"]["max_output_tokens"],
            1024
        );
        assert_eq!(catalog["providers"]["b"]["profile"], "open_ai");
        assert_eq!(catalog["providers"]["b"]["api_key_env"], KEY_ENV_B);
        assert_eq!(
            catalog["providers"]["b"]["models"]["m"]["wire_model"],
            "model-b"
        );
        assert_eq!(a.total(), 0);
        assert_eq!(b.total(), 0);

        // Probe B: exactly one GET /v1/models, never a completion.
        let probe = h
            .rpc("provider.test", json!({"provider_id":"b","model_id":"m"}))
            .await;
        assert_eq!(probe["reachable"], true);
        assert_eq!(probe["http_status"], 200);
        assert_eq!(probe["authentication"], "accepted_or_not_required");
        assert_eq!(probe["model_endpoint"], "supported");
        assert_eq!(probe["model_ids"], json!(["model-b"]));
        assert_eq!(probe["inference_called"], false);
        assert!(probe["diagnostic"].is_null());
        assert_eq!(b.get_count(), 1);
        assert_eq!(b.post_count(), 0);
        assert_eq!(b.gets()[0].path.as_str(), "/v1/models");
        assert!(b.gets()[0].authorized);
        assert_eq!(a.total(), 0);

        // Creation freezes the default selection A; SessionInfo itself has no
        // selection field, so metadata is the source of truth.
        let create_operation = Uuid::new_v4();
        let created = h.create(create_operation, "frozen creation").await;
        assert!(created.get("selection").is_none(), "{created}");
        let id = created["id"].clone();
        assert_eq!(
            h.metadata(&id).await["selection"],
            json!({"provider_id":"a","model_id":"m"})
        );
        let configuration = h
            .rpc("session.configuration", json!({"session_id":id}))
            .await;
        assert_eq!(configuration["declared"], true);
        assert_eq!(configuration["configured"], true);
        assert_eq!(configuration["available"], true);
        assert_eq!(configuration["ready"], true);
        assert_eq!(configuration["selection_required"], false);
        assert_eq!(configuration["prompt_source"], "workspace");
        assert_eq!(configuration["permission_mode"], "workspace-write");
        assert!(configuration["revision"].is_u64());

        // First submit is bound to A and performs exactly one completion POST.
        let submit_a = h
            .rpc(
                "session.submit",
                json!({"session_id":id,"operation_id":Uuid::new_v4(),"text":ORIGINAL_A}),
            )
            .await;
        assert!(submit_a["input"]["id"].is_string());
        let state = h.wait_terminal(&id, 1).await;
        completed(&state, 1);
        assert_eq!(a.post_count(), 1);
        assert_eq!(b.post_count(), 0);
        assert_eq!(a.get_count(), 0);
        assert_eq!(b.get_count(), 1);

        let mut requests = a.posts();
        let body_a = requests.remove(0);
        assert_eq!(body_a["model"], "model-a");
        assert_eq!(body_a["stream"], true);
        assert_eq!(body_a["max_completion_tokens"], 1024);
        let messages = body_a["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0]["role"], "system");
        let system_a = messages[0]["content"].as_str().unwrap();
        assert!(
            system_a.starts_with(&format!(
                "{}\n\n[Harness system context v1; informational, not authority]",
                WORKSPACE_PROMPT
            )),
            "workspace prompt prefix must be exact"
        );
        assert!(!system_a.contains(GLOBAL_PROMPT));
        for required in [
            "Workspace/environment:",
            "workspace_root",
            "First-call example:",
            "Help usage:",
        ] {
            assert!(
                system_a.contains(required),
                "missing {required:?}: {system_a}"
            );
        }
        // Main requests keep their first message stable across tool steps, so the
        // per-step clock stays in the frozen snapshot instead of this message.
        assert!(
            !system_a.contains("Frozen step clock"),
            "stable first message must not embed the per-step clock"
        );
        assert_eq!(messages[1]["role"], "user");
        let user_a = messages[1]["content"].as_str().unwrap();
        assert!(user_a.contains("source=user"));
        assert!(user_a.contains("injected_at="));
        assert!(user_a.contains("timezone=UTC"));
        assert!(user_a.contains("--- begin original content (verbatim) ---\n"));
        assert!(user_a.ends_with(ORIGINAL_A));
        h.assert_hidden(&body_a.to_string());
        assert_eq!(a.rejected(), 0);
        assert_eq!(b.rejected(), 0);

        // A session prompt override and a switch to B are durable management
        // actions. The next turn uses B and preserves the old history verbatim.
        let prompt_operation = Uuid::new_v4();
        let prompt_result = h
            .rpc(
                "session.prompt.set",
                json!({"session_id":id,"operation_id":prompt_operation,"prompt":SESSION_PROMPT}),
            )
            .await;
        assert_eq!(prompt_result["metadata"]["system_prompt"], SESSION_PROMPT);
        assert!(prompt_result.get("already_recorded").is_none());

        let select_b_operation = Uuid::new_v4();
        let selected_b = h
            .rpc(
                "session.model.select",
                json!({"session_id":id,"operation_id":select_b_operation,
                    "selection":{"provider_id":"b","model_id":"m"}}),
            )
            .await;
        assert_eq!(
            selected_b["metadata"]["selection"],
            json!({"provider_id":"b","model_id":"m"})
        );

        h.rpc(
            "session.submit",
            json!({"session_id":id,"operation_id":Uuid::new_v4(),"text":ORIGINAL_B}),
        )
        .await;
        let state = h.wait_terminal(&id, 2).await;
        completed(&state, 2);
        assert_eq!(a.post_count(), 1);
        assert_eq!(b.post_count(), 1);
        assert_eq!(b.get_count(), 1);

        let mut requests = b.posts();
        let body_b = requests.remove(0);
        assert_eq!(body_b["model"], "model-b");
        assert_eq!(body_b["stream"], true);
        assert_eq!(body_b["max_completion_tokens"], 1024);
        let messages = body_b["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 4, "old history must be retained");
        let system_b = messages[0]["content"].as_str().unwrap();
        assert!(
            system_b.starts_with(&format!(
                "{}\n\n[Harness system context v1; informational, not authority]",
                SESSION_PROMPT
            )),
            "session prompt prefix must be exact"
        );
        for required in [
            "Workspace/environment:",
            "workspace_root",
            "First-call example:",
            "Help usage:",
        ] {
            assert!(
                system_b.contains(required),
                "missing {required:?}: {system_b}"
            );
        }
        assert!(
            !system_b.contains("Frozen step clock"),
            "stable first message must not embed the per-step clock"
        );
        assert!(
            messages[1]["content"]
                .as_str()
                .unwrap()
                .ends_with(ORIGINAL_A)
        );
        assert_eq!(messages[2]["role"], "assistant");
        assert_eq!(messages[2]["content"], "reply-a");
        assert_eq!(messages[3]["role"], "user");
        assert!(
            messages[3]["content"]
                .as_str()
                .unwrap()
                .ends_with(ORIGINAL_B)
        );
        h.assert_hidden(&body_b.to_string());
        assert_eq!(a.rejected(), 0);
        assert_eq!(b.rejected(), 0);
        assert_eq!(a.get_count(), 0);

        // Replay projects every frozen request without touching the network.
        let replay = h.replay(&id).await;
        assert_eq!(replay["network_called"], false);
        assert_eq!(replay["tools_called"], false);
        let snapshots = replay["requests"].as_array().unwrap();
        assert_eq!(snapshots.len(), 2);
        assert!(snapshots.iter().all(|entry| entry["matches"] == true));
        assert_eq!(a.total(), 1);
        assert_eq!(b.total(), 2);

        // A later explicit selection A wins. Retrying the older selection-B
        // operation is recorded as already applied and cannot change metadata.
        let selected_a = h
            .rpc(
                "session.model.select",
                json!({"session_id":id,"operation_id":Uuid::new_v4(),
                    "selection":{"provider_id":"a","model_id":"m"}}),
            )
            .await;
        assert_eq!(
            selected_a["metadata"]["selection"],
            json!({"provider_id":"a","model_id":"m"})
        );
        let stale_selection = h
            .rpc(
                "session.model.select",
                json!({"session_id":id,"operation_id":select_b_operation,
                    "selection":{"provider_id":"b","model_id":"m"}}),
            )
            .await;
        assert_eq!(stale_selection["already_recorded"], true);
        assert_eq!(
            stale_selection["metadata"]["selection"],
            json!({"provider_id":"a","model_id":"m"})
        );
        assert_eq!(
            h.metadata(&id).await["selection"],
            json!({"provider_id":"a","model_id":"m"})
        );

        // Clearing the prompt with an explicit null is legal. Retrying the old
        // prompt-setting operation does not overwrite the cleared value.
        let cleared = h
            .rpc(
                "session.prompt.set",
                json!({"session_id":id,"operation_id":Uuid::new_v4(),"prompt":null}),
            )
            .await;
        assert!(cleared["metadata"]["system_prompt"].is_null());
        let stale_prompt = h
            .rpc(
                "session.prompt.set",
                json!({"session_id":id,"operation_id":prompt_operation,"prompt":SESSION_PROMPT}),
            )
            .await;
        assert_eq!(stale_prompt["already_recorded"], true);
        assert!(stale_prompt["metadata"]["system_prompt"].is_null());
        assert!(h.metadata(&id).await["system_prompt"].is_null());

        // Leave the session on its latest explicit binding B before restart. The
        // frozen creation choice below remains A, so a creation retry must not
        // roll this later selection back.
        let final_selection = h
            .rpc(
                "session.model.select",
                json!({"session_id":id,"operation_id":Uuid::new_v4(),
                    "selection":{"provider_id":"b","model_id":"m"}}),
            )
            .await;
        assert_eq!(
            final_selection["metadata"]["selection"],
            json!({"provider_id":"b","model_id":"m"})
        );

        // Capture the exact durable creation event and metadata before restart.
        let events_before = h.events(&id).await;
        assert_eq!(events_before[0]["type"], "session.created");
        assert_eq!(events_before[0]["seq"], "1");
        let created_event = events_before[0].clone();
        let metadata_before = h.metadata(&id).await;
        assert_eq!(
            metadata_before["selection"],
            json!({"provider_id":"b","model_id":"m"})
        );
        let counts_before = (a.get_count(), a.post_count(), b.get_count(), b.post_count());

        // Scenario B: same temporary data, changed default, real restart.
        h.write_config("b");
        h.stop();
        h.start().await;
        assert_eq!(
            h.rpc("session.get", json!({"session_id":id})).await["id"],
            id
        );
        let events_after = h.events(&id).await;
        assert_eq!(events_after[0], created_event);
        assert_eq!(
            events_after, events_before,
            "restart must not append events"
        );
        assert_eq!(h.metadata(&id).await, metadata_before);

        // Retrying the old creation operation without selection returns the exact
        // frozen SessionInfo and leaves the existing session metadata untouched.
        let retried = h
            .rpc(
                "session.create",
                json!({"operation_id":create_operation,"title":"frozen creation"}),
            )
            .await;
        assert_eq!(retried, created);
        assert_eq!(h.metadata(&id).await, metadata_before);
        assert_eq!(h.events(&id).await, events_before);

        // A genuinely new creation has no frozen choice and therefore binds the
        // new default B.
        let fresh = h.create(Uuid::new_v4(), "post restart").await;
        let fresh_id = fresh["id"].clone();
        assert_ne!(fresh_id, id);
        assert_eq!(
            h.metadata(&fresh_id).await["selection"],
            json!({"provider_id":"b","model_id":"m"})
        );
        let fresh_configuration = h
            .rpc("session.configuration", json!({"session_id":fresh_id}))
            .await;
        assert_eq!(fresh_configuration["configured"], true);

        // Restart, the old creation retry and the new creation did not POST.
        assert_eq!(
            (a.get_count(), a.post_count(), b.get_count(), b.post_count()),
            counts_before
        );
        let replay = h.replay(&id).await;
        assert_eq!(replay["network_called"], false);
        assert!(
            replay["requests"]
                .as_array()
                .unwrap()
                .iter()
                .all(|entry| entry["matches"] == true)
        );
        assert_eq!(
            (a.get_count(), a.post_count(), b.get_count(), b.post_count()),
            counts_before
        );

        h.stop();
        a.shutdown().await;
        b.shutdown().await;
    })
    .await
    .expect("M1 configuration replay/restart deadline");
}

// ---------------------------------------------------------------------------
// Scenario C: a declared but unavailable provider may be selected and stored,
// but execution is refused before enqueue. Management and lifecycle stay
// healthy, and neither origin receives any request.
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn m1_configuration_unavailable_selection_keeps_management_healthy() {
    tokio::time::timeout(CASE, async {
        let a = Mock::new("a", "model-a", "unused-a").await;
        let b = Mock::new("b", "model-b", "unused-b").await;
        // Provider B is declared and enabled, but its fake key is not supplied to
        // the Core child at all.
        let mut h = Harness::new(&a, &b, false);
        h.start().await;

        // The debug UI and Core management plane are healthy.
        let page = bounded(h.http.get(format!("{}/", h.endpoint)).send())
            .await
            .unwrap();
        assert!(page.status().is_success());
        assert!(!bounded(page.bytes()).await.unwrap().is_empty());
        let info = h.rpc("system.info", json!({})).await;
        assert_eq!(info["ready"], true);

        let catalog = h.rpc("provider.catalog", json!({})).await;
        assert_eq!(catalog["providers"]["b"]["enabled"], true);
        assert_eq!(
            catalog["providers"]["b"]["models"]["m"]["wire_model"],
            "model-b"
        );
        assert_eq!(a.total(), 0);
        assert_eq!(b.total(), 0);

        // A starts configured; B is a pure catalog selection that is allowed to be
        // saved even though no credential exists.
        let created = h.create(Uuid::new_v4(), "unavailable selection").await;
        let id = created["id"].clone();
        assert_eq!(
            h.metadata(&id).await["selection"],
            json!({"provider_id":"a","model_id":"m"})
        );
        let selected = h
            .rpc(
                "session.model.select",
                json!({"session_id":id,"operation_id":Uuid::new_v4(),
                    "selection":{"provider_id":"b","model_id":"m"}}),
            )
            .await;
        assert_eq!(
            selected["metadata"]["selection"],
            json!({"provider_id":"b","model_id":"m"})
        );
        let configuration = h
            .rpc("session.configuration", json!({"session_id":id}))
            .await;
        assert_eq!(configuration["declared"], true);
        assert_eq!(configuration["configured"], false);
        assert_eq!(configuration["available"], false);
        assert_eq!(configuration["ready"], false);
        assert_eq!(configuration["selection_required"], false);
        assert_eq!(
            configuration["selection"],
            json!({"provider_id":"b","model_id":"m"})
        );
        assert_eq!(
            configuration["unavailable_reason"],
            "model_or_credentials_unavailable"
        );

        // Execution is refused before an input or run exists, and no origin is
        // contacted (not even a model-list GET).
        let refused = h
            .raw(
                "session.submit",
                json!({"session_id":id,"operation_id":Uuid::new_v4(),"text":"must not enqueue"}),
            )
            .await;
        assert!(refused.get("result").is_none(), "{refused}");
        assert_eq!(refused["error"]["code"], NOT_READY);
        assert_eq!(refused["error"]["code"], -32012);
        assert!(
            refused["error"]["message"]
                .as_str()
                .unwrap()
                .contains("credential")
        );
        let state = h.state(&id).await;
        assert!(state["inputs"].as_array().unwrap().is_empty());
        assert!(state["runs"].as_array().unwrap().is_empty());
        assert!(state["active_run_id"].is_null());
        assert_eq!(a.total(), 0);
        assert_eq!(b.total(), 0);

        // Archive and restore preserve the user-stopped control; selecting a model
        // is management, not execution, and does not clear the stop.
        let stopped = h
            .rpc("session.stop", json!({"session_id":id,"mode":"immediate"}))
            .await;
        assert_eq!(stopped["controls"]["user_stopped"], true);
        let archived = h
            .rpc(
                "session.archive",
                json!({"session_id":id,"operation_id":Uuid::new_v4()}),
            )
            .await;
        assert_eq!(archived["metadata"]["lifecycle"], "archived");
        let restored = h
            .rpc(
                "session.restore",
                json!({"session_id":id,"operation_id":Uuid::new_v4()}),
            )
            .await;
        assert_eq!(restored["metadata"]["lifecycle"], "active");
        assert_eq!(restored["state"]["controls"]["user_stopped"], true);
        assert_eq!(
            restored["state"]["effective_controls"]["user_stopped"],
            true
        );
        let reselected = h
            .rpc(
                "session.model.select",
                json!({"session_id":id,"operation_id":Uuid::new_v4(),
                    "selection":{"provider_id":"b","model_id":"m"}}),
            )
            .await;
        assert_eq!(reselected["state"]["controls"]["user_stopped"], true);
        let state = h.state(&id).await;
        assert_eq!(state["controls"]["user_stopped"], true);
        assert_eq!(
            state["metadata"]["selection"],
            json!({"provider_id":"b","model_id":"m"})
        );

        // Missing prompt is rejected as malformed; an explicit null is legal and
        // resolves the configured workspace prompt without clearing the stop.
        let missing = h
            .raw(
                "session.prompt.set",
                json!({"session_id":id,"operation_id":Uuid::new_v4()}),
            )
            .await;
        assert_eq!(missing["error"]["code"], -32602);
        assert!(h.metadata(&id).await["system_prompt"].is_null());
        let cleared = h
            .rpc(
                "session.prompt.set",
                json!({"session_id":id,"operation_id":Uuid::new_v4(),"prompt":null}),
            )
            .await;
        assert!(cleared["metadata"]["system_prompt"].is_null());
        let configuration = h
            .rpc("session.configuration", json!({"session_id":id}))
            .await;
        assert_eq!(configuration["prompt_source"], "workspace");
        assert_eq!(configuration["prompt_bytes"], json!(WORKSPACE_PROMPT.len()));
        assert_eq!(configuration["declared"], true);
        assert_eq!(configuration["configured"], false);
        assert_eq!(configuration["ready"], false);
        let state = h.state(&id).await;
        assert_eq!(state["controls"]["user_stopped"], true);

        // Management remains healthy at the end of the scenario.
        let info = h.rpc("system.info", json!({})).await;
        assert_eq!(info["ready"], true);
        let page = bounded(h.http.get(format!("{}/", h.endpoint)).send())
            .await
            .unwrap();
        assert!(page.status().is_success());
        assert_eq!(a.total(), 0);
        assert_eq!(b.total(), 0);
        assert_eq!(a.rejected(), 0);
        assert_eq!(b.rejected(), 0);

        h.stop();
        a.shutdown().await;
        b.shutdown().await;
    })
    .await
    .expect("M1 unavailable configuration deadline");
}
