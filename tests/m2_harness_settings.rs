//! M2 harness settings contract: a real Core plus its managed webui ingress,
//! a private temporary data/workspace tree, and one loopback-only mock provider.
//! No real credential or external network is used: the provider secret is a
//! per-test fake value injected into the Core child environment.
//!
//! Verified here: capabilities, get/save/reset shapes, revision conflicts, 0600
//! atomic file, hot runtime/prompt application, tools restart semantics across
//! a real process restart, reset back to TOML, and bad-file fallback warnings.
#![cfg(target_os = "linux")]

mod support;

use axum::{
    Json, Router,
    extract::State,
    http::header,
    response::{IntoResponse, Response},
    routing::post,
};
use reqwest::header::{COOKIE, SET_COOKIE};
#[path = "support/live_tool.rs"]
mod live_tool;
use live_tool::tool_arguments;
use serde_json::{Value, json};
use std::{
    fs,
    future::{Future, IntoFuture},
    io::{BufRead, BufReader},
    os::unix::fs::PermissionsExt,
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    },
    time::Duration,
};
use uuid::Uuid;

const IO: Duration = Duration::from_secs(10);
const CASE: Duration = Duration::from_secs(90);
const KEY_ENV: &str = "PA_TEST_M2_HARNESS_CONFIG_KEY";

async fn bounded<T>(future: impl Future<Output = T>) -> T {
    tokio::time::timeout(IO, future)
        .await
        .expect("M2 operation exceeded deadline")
}

async fn tick() {
    bounded(tokio::time::sleep(Duration::from_millis(20))).await;
}

#[derive(Clone)]
struct MockState {
    requests: Arc<Mutex<Vec<Value>>>,
    delay_ms: Arc<AtomicU64>,
    tool_once: Arc<AtomicBool>,
    invalid_summary: Arc<AtomicBool>,
}

struct Mock {
    url: String,
    state: MockState,
    task: tokio::task::JoinHandle<()>,
}

impl Mock {
    async fn new() -> Self {
        let listener = bounded(tokio::net::TcpListener::bind("127.0.0.1:0"))
            .await
            .unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let state = MockState {
            requests: Arc::new(Mutex::new(Vec::new())),
            delay_ms: Arc::new(AtomicU64::new(0)),
            tool_once: Arc::new(AtomicBool::new(false)),
            invalid_summary: Arc::new(AtomicBool::new(false)),
        };
        let router = Router::new()
            .route("/chat/completions", post(mock_chat))
            .with_state(state.clone());
        let task = tokio::spawn(async move {
            tokio::time::timeout(CASE + IO, axum::serve(listener, router).into_future())
                .await
                .expect("mock lifetime exceeded")
                .unwrap();
        });
        Self { url, state, task }
    }

    fn requests(&self) -> Vec<Value> {
        self.state.requests.lock().unwrap().clone()
    }

    fn set_delay(&self, delay: Duration) {
        self.state
            .delay_ms
            .store(delay.as_millis() as u64, Ordering::SeqCst);
    }

    fn tool_once(&self) {
        self.state.tool_once.store(true, Ordering::SeqCst);
    }

    fn invalid_summary(&self) {
        self.state.invalid_summary.store(true, Ordering::SeqCst);
    }
}

impl Drop for Mock {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn mock_chat(State(state): State<MockState>, Json(body): Json<Value>) -> Response {
    state.requests.lock().unwrap().push(body.clone());
    let delay = state.delay_ms.load(Ordering::SeqCst);
    if delay > 0 {
        tokio::time::sleep(Duration::from_millis(delay)).await;
    }
    let model = body["model"].as_str().unwrap_or("test").to_owned();
    let is_summary = body["messages"]
        .as_array()
        .and_then(|messages| messages.first())
        .and_then(|message| message["content"].as_str())
        .is_some_and(|content| content.starts_with("You are producing a bounded"));
    if is_summary {
        let content = if state.invalid_summary.load(Ordering::SeqCst) {
            "not a JSON object".to_owned()
        } else {
            serde_json::to_string(&json!({
                "goal": "bounded m2 summary",
                "constraints": [],
                "completed": [],
                "open": [],
                "risks": [],
                "next": []
            }))
            .unwrap()
        };
        let chunk = json!({
            "id": "m2-summary", "object": "chat.completion.chunk", "model": model,
            "choices": [{"index": 0, "delta": {"role": "assistant", "content": content}, "finish_reason": "stop"}]
        });
        return (
            [(header::CONTENT_TYPE, "text/event-stream")],
            format!(
                "data: {chunk}

data: [DONE]

"
            ),
        )
            .into_response();
    }
    let has_tool_result = body["messages"]
        .as_array()
        .is_some_and(|messages| messages.iter().any(|message| message["role"] == "tool"));
    if state.tool_once.load(Ordering::SeqCst) && !has_tool_result {
        let call = json!({
            "id": "m2-chat", "object": "chat.completion.chunk", "model": model,
            "choices": [{
                "index": 0,
                "delta": {
                    "role": "assistant",
                    "tool_calls": [{
                        "index": 0,
                        "id": "call-m2-help",
                        "type": "function",
                        "function": {
                            "name": "help",
                            "arguments": tool_arguments("help", json!({"names":["file.read"]}))
                        }
                    }]
                },
                "finish_reason": null
            }]
        });
        let end = json!({
            "id": "m2-chat", "object": "chat.completion.chunk", "model": model,
            "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}],
            "usage": {"prompt_tokens": 5, "completion_tokens": 2, "total_tokens": 7}
        });
        return (
            [(header::CONTENT_TYPE, "text/event-stream")],
            format!("data: {call}\n\ndata: {end}\n\ndata: [DONE]\n\n"),
        )
            .into_response();
    }
    let chunk = json!({
        "id": "m2-chat", "object": "chat.completion.chunk", "model": model,
        "choices": [{"index": 0, "delta": {"role": "assistant", "content": "done"}, "finish_reason": null}]
    });
    let end = json!({
        "id": "m2-chat", "object": "chat.completion.chunk", "model": model,
        "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}],
        "usage": {"prompt_tokens": 5, "completion_tokens": 2, "total_tokens": 7}
    });
    (
        [(header::CONTENT_TYPE, "text/event-stream")],
        format!("data: {chunk}\n\ndata: {end}\n\ndata: [DONE]\n\n"),
    )
        .into_response()
}

struct Process {
    child: Child,
    logs: Arc<Mutex<String>>,
    done: mpsc::Receiver<()>,
    reader: Option<std::thread::JoinHandle<()>>,
}

impl Process {
    fn stop(&mut self) -> bool {
        let _ = nix::sys::signal::kill(
            nix::unistd::Pid::from_raw(self.child.id() as i32),
            nix::sys::signal::Signal::SIGTERM,
        );
        let status = self.child.wait().expect("wait for Core");
        let _ = self.done.recv_timeout(IO);
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
        status.success()
    }
}

struct Harness {
    process: Option<Process>,
    root: tempfile::TempDir,
    token: String,
    key: String,
    http: reqwest::Client,
    endpoint: String,
    cookie: String,
    provider_url: String,
}

impl Harness {
    fn new(provider_url: &str) -> Self {
        let root = tempfile::tempdir().unwrap();
        fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).unwrap();
        fs::create_dir(root.path().join("workspace")).unwrap();
        fs::set_permissions(
            root.path().join("workspace"),
            fs::Permissions::from_mode(0o700),
        )
        .unwrap();
        let harness = Self {
            process: None,
            root,
            token: format!("m2-ui-{}", Uuid::new_v4()),
            key: format!("m2-key-{}", Uuid::new_v4()),
            http: reqwest::Client::builder()
                .no_proxy()
                .timeout(IO)
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .unwrap(),
            endpoint: String::new(),
            cookie: String::new(),
            provider_url: provider_url.to_owned(),
        };
        harness.write_config();
        harness
    }

    fn write_config(&self) {
        let binary = serde_json::to_string(&support::ingress::executable()).unwrap();
        let base_url = serde_json::to_string(&self.provider_url).unwrap();
        let config = format!(
            r#"data_dir = "data"
workspace_dir = "workspace"
log_level = "info"
max_clients = 4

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
empty_reply_limit = 32
approval_timeout_seconds = 30

[catalog]
default = {{ provider_id = "configured", model_id = "m" }}

[catalog.providers.configured]
name = "Configured provider"
enabled = true
profile = "open_ai"
base_url = {base_url}
api_key_env = "{KEY_ENV}"
connect_timeout_ms = 2000
idle_timeout_ms = 5000
total_timeout_ms = 10000

[catalog.providers.configured.models.m]
wire_model = "wire-config"
label = "Configured model"
enabled = true
context_window = 131072
max_output_tokens = 1024
tools = true
"#
        );
        fs::write(self.root.path().join("core.toml"), config).unwrap();
    }

    fn dir(&self, relative: &str) -> PathBuf {
        self.root.path().join(relative)
    }

    fn settings_path(&self) -> PathBuf {
        self.dir("data").join("harness-settings.json")
    }

    async fn start(&mut self) {
        assert!(self.process.is_none());
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_progressive-agent"));
        cmd.arg("--legacy-single-workspace")
            .arg("--config")
            .arg(self.root.path().join("core.toml"))
            .current_dir(self.root.path())
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("PA_DEBUG_UI_TOKEN", &self.token)
            .env(KEY_ENV, &self.key)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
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
        });
        self.endpoint = ready.recv_timeout(IO).unwrap_or_else(|_| {
            panic!(
                "Core readiness timeout: {}",
                self.process.as_ref().unwrap().logs.lock().unwrap()
            )
        });
        let response = bounded(
            self.http
                .post(format!("{}/api/login", self.endpoint))
                .json(&json!({"token": self.token}))
                .send(),
        )
        .await
        .unwrap();
        assert!(response.status().is_success(), "webui login failed");
        self.cookie = response.headers()[SET_COOKIE]
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_owned();
        bounded(response.bytes()).await.unwrap();
    }

    fn stop(&mut self) {
        let mut process = self.process.take().expect("running Core");
        let graceful = process.stop();
        let logs = process.logs.lock().unwrap().clone();
        self.assert_hidden(&logs);
        assert!(graceful, "Core did not exit successfully after SIGTERM");
    }

    fn assert_hidden(&self, text: &str) {
        assert!(!text.contains(&self.token), "debug UI token leaked");
        assert!(!text.contains(&self.key), "provider key leaked");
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
        value
    }

    async fn rpc(&self, method: &str, params: Value) -> Value {
        let value = self.raw(method, params).await;
        assert!(value.get("error").is_none(), "{method}: {value}");
        self.assert_hidden(&value.to_string());
        value["result"].clone()
    }

    async fn error(&self, method: &str, params: Value) -> Value {
        let value = self.raw(method, params).await;
        self.assert_hidden(&value.to_string());
        value["error"].clone()
    }

    async fn get(&self) -> Value {
        self.rpc("harness.settings.get", json!({})).await
    }

    async fn save(&self, settings: &Value, expected: Option<u64>) -> Value {
        let mut params = json!({"settings": settings});
        if let Some(expected) = expected {
            params["expected_revision"] = json!(expected);
        }
        self.rpc("harness.settings.save", params).await
    }

    async fn create(&self) -> Value {
        self.rpc(
            "session.create",
            json!({"operation_id": Uuid::new_v4(), "title": "M2 harness settings"}),
        )
        .await["id"]
            .clone()
    }

    async fn state(&self, id: &Value) -> Value {
        self.rpc("session.state", json!({"session_id": id})).await
    }

    async fn wait_state(&self, id: &Value, predicate: impl Fn(&Value) -> bool) -> Value {
        bounded(async {
            loop {
                let state = self.state(id).await;
                if predicate(&state) {
                    return state;
                }
                tick().await;
            }
        })
        .await
    }

    fn read_settings_file(&self) -> Value {
        let path = self.settings_path();
        let metadata = fs::metadata(&path).expect("settings file exists");
        assert_eq!(
            metadata.permissions().mode() & 0o777,
            0o600,
            "settings file must be private"
        );
        serde_json::from_slice(&fs::read(&path).unwrap()).unwrap()
    }
}

fn ended(state: &Value, status: &str, count: usize) -> bool {
    let runs = state["runs"].as_array().unwrap();
    state["active_run_id"].is_null()
        && runs.len() == count
        // A compaction request may temporarily leave no active run while the
        // newest run is still in progress. Never accept an older terminal run.
        && runs.last().is_some_and(|run| run["status"] == status)
}

fn capabilities(info: &Value) -> Vec<&str> {
    info["capabilities"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect()
}

fn edited(initial: &Value) -> Value {
    let mut next = initial.clone();
    next["runtime"]["empty_reply_limit"] = json!(7);
    // The current job.start/job.read registry is larger than the historical
    // fixture allowance. This case tests hot settings, not low-budget refusal.
    next["runtime"]["context_budget_tokens"] = json!(131_072);
    next["prompts"]["global"] = json!("M2 HOT HARNESS PROMPT");
    next["tools"]["timeout_ms"] = json!(31_000);
    next
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn m2_harness_settings_roundtrip_hot_restart_and_reset() {
    tokio::time::timeout(CASE, async {
        let mock = Mock::new().await;
        let mut h = Harness::new(&mock.url);
        h.start().await;

        let info = h.rpc("system.info", json!({})).await;
        let capabilities = capabilities(&info);
        for capability in [
            "harness.settings.get",
            "harness.settings.save",
            "harness.settings.reset",
        ] {
            assert!(capabilities.contains(&capability), "missing {capability}");
        }

        let initial = h.get().await;
        assert_eq!(initial["source"], "config");
        assert_eq!(initial["file"], "harness-settings.json");
        assert_eq!(initial["revision"], 0);
        assert_eq!(initial["version"], 1);
        assert_eq!(initial["restart_required"], json!([]));
        assert_eq!(initial["warnings"], json!([]));
        assert_eq!(initial["effective"]["runtime"]["empty_reply_limit"], 32);
        assert_eq!(initial["effective"]["tools"]["timeout_ms"], 30_000);
        assert!(initial["effective"]["prompts"]["global"].is_null());
        assert_eq!(initial["baseline"], initial["effective"]);
        assert_eq!(initial["defaults"]["runtime"]["empty_reply_limit"], 5);
        assert_eq!(
            initial["defaults"]["runtime"]["compaction"]["enabled"],
            true
        );
        for view in ["defaults", "baseline", "effective", "active"] {
            assert!(
                initial[view]["runtime"].get("ai_approval").is_none(),
                "{view}"
            );
        }
        assert!(initial["defaults"]["prompts"]["global"].is_null());
        assert!(initial["defaults"]["prompts"]["workspace"].is_null());
        assert_eq!(initial["defaults"]["tools"]["timeout_ms"], 30_000);
        assert_eq!(initial["defaults"]["tools"]["executors"], json!({}));
        assert_eq!(
            initial["builtin_prompt"],
            progressive_agent::prompts::DEFAULT_SYSTEM_PROMPT
        );
        assert_eq!(
            initial["prompt_capabilities"],
            json!(["system_context_v1", "tool_schemas", "current_visible_tools"])
        );
        assert_eq!(initial["overridden"], json!([]));
        assert_eq!(
            initial["semantics"],
            json!({
                "save": "full_replace",
                "reset": "restore_startup_baseline",
                "prompts_null": "builtin_default",
            })
        );
        assert_eq!(initial["schema"]["version"], 1);
        assert!(
            initial["schema"]["fields"]
                .get("runtime.ai_approval")
                .is_none()
        );
        assert_eq!(
            initial["schema"]["fields"]["runtime.empty_reply_limit"]["max"],
            100
        );
        assert_eq!(
            initial["schema"]["fields"]["runtime.compaction.enabled"]["type"],
            "boolean"
        );
        assert_eq!(
            initial["schema"]["fields"]["runtime.compaction.l2_enabled"]["type"],
            "boolean"
        );
        assert_eq!(
            initial["effective"]["runtime"]["compaction"]["l2_enabled"],
            true
        );
        assert_eq!(
            initial["schema"]["fields"]["prompts.global"]["null_means"],
            "builtin_default"
        );
        assert!(
            initial["schema"]["fields"]
                .get("tools.executors.*.env_allowlist")
                .is_some()
        );
        assert!(initial["schema"]["cross_field"].as_array().unwrap().len() >= 2);
        assert_eq!(initial["read_only"]["max_clients"], 4);
        assert_eq!(initial["read_only"]["ingress"]["name"], "webui");
        assert!(
            initial["read_only"]["data_dir"]
                .as_str()
                .unwrap()
                .ends_with("/data")
        );
        assert!(
            initial["read_only"]["workspace_dir"]
                .as_str()
                .unwrap()
                .ends_with("/workspace")
        );
        assert!(!h.settings_path().exists());

        let next = edited(&initial["effective"]);
        for name in ["PYTHONPATH", "PA_PROVIDER_API_KEY", "JAVA_TOOL_OPTIONS"] {
            let mut unsafe_next = next.clone();
            unsafe_next["tools"]["executors"] = json!({
                "sh": {"program": "/bin/sh", "env_allowlist": [name]}
            });
            let error = h
                .error(
                    "harness.settings.save",
                    json!({"settings": unsafe_next, "expected_revision": 0}),
                )
                .await;
            assert_eq!(error["code"], -32602, "unsafe env {name}");
            assert!(!error.to_string().contains(name));
            assert!(!h.settings_path().exists(), "rejected save persisted");
        }
        let saved = h.save(&next, Some(0)).await;
        assert_eq!(saved["saved"], true);
        assert_eq!(saved["source"], "settings");
        assert_eq!(saved["revision"], 1);
        assert_eq!(saved["restart_required"], json!(["tools"]));
        assert_eq!(saved["warnings"], json!(["tools_restart_pending"]));
        assert_eq!(saved["effective"]["runtime"]["empty_reply_limit"], 7);
        assert_eq!(
            saved["effective"]["prompts"]["global"],
            "M2 HOT HARNESS PROMPT"
        );
        assert_eq!(saved["effective"]["tools"]["timeout_ms"], 31_000);
        assert_eq!(saved["baseline"]["runtime"]["empty_reply_limit"], 32);
        assert_eq!(saved["baseline"]["tools"]["timeout_ms"], 30_000);
        assert_eq!(saved["overridden"], json!(["runtime", "prompts", "tools"]));

        let file = h.read_settings_file();
        assert_eq!(file["version"], 1);
        assert_eq!(file["revision"], 1);
        assert_eq!(file["runtime"]["empty_reply_limit"], 7);
        assert!(file["runtime"].get("ai_approval").is_none());
        let raw = fs::read_to_string(h.settings_path()).unwrap();
        for forbidden in [
            "provider",
            "catalog",
            "data_dir",
            "workspace_dir",
            "api_key",
            "ingress",
            &h.token,
            &h.key,
        ] {
            assert!(!raw.contains(forbidden), "file leaked {forbidden}");
        }

        // Rejected unsafe environment names never overwrite the valid file.
        let mut unsafe_after_save = next.clone();
        unsafe_after_save["tools"]["executors"] = json!({
            "sh": {"program": "/bin/sh", "env_allowlist": ["PYTHONPATH"]}
        });
        let unsafe_error = h
            .error(
                "harness.settings.save",
                json!({"settings": unsafe_after_save, "expected_revision": 1}),
            )
            .await;
        assert_eq!(unsafe_error["code"], -32602);
        assert_eq!(h.read_settings_file()["revision"], 1);

        let conflict = h
            .error(
                "harness.settings.save",
                json!({"settings": next, "expected_revision": 0}),
            )
            .await;
        assert_eq!(conflict["code"], -32020);
        assert_eq!(conflict["data"]["code"], "settings_revision_mismatch");
        assert_eq!(conflict["data"]["current_revision"], 1);
        assert_eq!(h.get().await["revision"], 1);

        for (field, value) in [
            ("ai_approval", json!(true)),
            ("auto_approve", json!(true)),
            (
                "approval_model",
                json!({"provider_id":"do-not-echo","model_id":"former-model"}),
            ),
        ] {
            let mut invalid = next.clone();
            invalid["runtime"][field] = value;
            let error = h
                .error(
                    "harness.settings.save",
                    json!({"settings": invalid, "expected_revision": 1}),
                )
                .await;
            assert_eq!(error["code"], -32602, "{field}: {error}");
            assert_eq!(
                error["data"],
                json!({"section": "settings", "code": "unknown_field"})
            );
            assert!(!error.to_string().contains("do-not-echo"));
            assert_eq!(h.read_settings_file(), file);
        }

        // Range and unknown-field failures carry static field metadata and
        // never change the durable revision.
        let mut out_of_range = next.clone();
        out_of_range["runtime"]["empty_reply_limit"] = json!(101);
        let error = h
            .error(
                "harness.settings.save",
                json!({"settings": out_of_range, "expected_revision": 1}),
            )
            .await;
        assert_eq!(error["code"], -32602);
        assert_eq!(
            error["data"],
            json!({"section": "runtime", "field": "empty_reply_limit", "code": "out_of_range"})
        );
        assert_eq!(h.read_settings_file()["revision"], 1);

        let error = h
            .error(
                "harness.settings.save",
                json!({"settings": next, "expected_revision": 1, "unknown": true}),
            )
            .await;
        assert_eq!(error["code"], -32602);
        assert_eq!(
            error["data"],
            json!({"section": "settings", "code": "unknown_field"})
        );
        assert_eq!(h.read_settings_file()["revision"], 1);

        // A new turn reads the hot runtime/prompt values without any restart.
        let id = h.create().await;
        h.rpc(
            "session.submit",
            json!({"session_id": id, "operation_id": Uuid::new_v4(), "text": "hello"}),
        )
        .await;
        h.wait_state(&id, |state| ended(state, "completed", 1))
            .await;
        let requests = mock.requests();
        assert!(!requests.is_empty());
        let system = requests[0]["messages"][0]["content"].as_str().unwrap_or("");
        assert!(system.contains("M2 HOT HARNESS PROMPT"));

        // Restart: the overlay now builds ToolHost, so no restart remains.
        h.stop();
        h.start().await;
        let restarted = h.get().await;
        assert_eq!(restarted["source"], "settings");
        assert_eq!(restarted["revision"], 1);
        assert_eq!(restarted["restart_required"], json!([]));
        assert_eq!(restarted["warnings"], json!([]));
        assert_eq!(restarted["effective"]["tools"]["timeout_ms"], 31_000);
        assert_eq!(restarted["effective"]["runtime"]["empty_reply_limit"], 7);
        assert_eq!(
            restarted["effective"]["prompts"]["global"],
            "M2 HOT HARNESS PROMPT"
        );

        // Reset is CAS-guarded like save.
        let reset_conflict = h
            .error("harness.settings.reset", json!({"expected_revision": 0}))
            .await;
        assert_eq!(reset_conflict["code"], -32020);
        assert_eq!(reset_conflict["data"]["current_revision"], 1);
        assert!(h.settings_path().exists());

        // Reset returns runtime/prompts immediately, but tools must restart.
        let reset = h
            .rpc("harness.settings.reset", json!({"expected_revision": 1}))
            .await;
        assert_eq!(reset["source"], "config");
        assert_eq!(reset["revision"], 0);
        assert_eq!(reset["restart_required"], json!(["tools"]));
        assert_eq!(reset["warnings"], json!(["tools_restart_pending"]));
        assert_eq!(reset["effective"]["tools"]["timeout_ms"], 30_000);
        assert_eq!(reset["effective"]["runtime"]["empty_reply_limit"], 32);
        assert!(reset["effective"]["prompts"]["global"].is_null());
        assert_eq!(reset["overridden"], json!([]));
        assert_eq!(reset["baseline"], reset["effective"]);
        assert!(!h.settings_path().exists());

        h.stop();
        h.start().await;
        let after = h.get().await;
        assert_eq!(after["source"], "config");
        assert_eq!(after["revision"], 0);
        assert_eq!(after["restart_required"], json!([]));
        assert_eq!(after["effective"]["tools"]["timeout_ms"], 30_000);
        h.stop();
    })
    .await
    .expect("M2 harness settings deadline");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn m2_harness_settings_bad_file_kept_and_reported_with_static_warning() {
    tokio::time::timeout(CASE, async {
        let mock = Mock::new().await;
        let mut h = Harness::new(&mock.url);
        // Seed an invalid private file before startup.
        let data = h.dir("data");
        fs::create_dir(&data).unwrap();
        fs::set_permissions(&data, fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(h.settings_path(), b"{ not valid json").unwrap();
        fs::set_permissions(h.settings_path(), fs::Permissions::from_mode(0o600)).unwrap();
        h.start().await;
        let fallback = h.get().await;
        assert_eq!(fallback["source"], "config");
        assert_eq!(fallback["revision"], 0);
        assert_eq!(fallback["warnings"], json!(["settings_file_invalid"]));
        assert_eq!(fallback["effective"]["runtime"]["empty_reply_limit"], 32);
        // A bad file is reported but never deleted.
        assert!(h.settings_path().exists());
        assert_eq!(
            fs::read(h.settings_path()).unwrap(),
            b"{ not valid json".to_vec()
        );
        // A valid save replaces it and clears the warning.
        let next = edited(&fallback["effective"]);
        let saved = h.save(&next, Some(0)).await;
        assert_eq!(saved["warnings"], json!(["tools_restart_pending"]));
        assert_eq!(saved["revision"], 1);
        h.stop();

        // A non-private file is rejected as insecure, not parsed as content.
        fs::set_permissions(h.settings_path(), fs::Permissions::from_mode(0o644)).unwrap();
        h.start().await;
        let insecure = h.get().await;
        assert_eq!(insecure["source"], "config");
        assert_eq!(insecure["revision"], 0);
        assert_eq!(insecure["warnings"], json!(["settings_file_insecure"]));
        assert!(h.settings_path().exists());
        h.stop();

        // An older-policy overlay with an unsafe environment name must not
        // stop startup: it is reported and the configured tools stay effective.
        let mut unsafe_overlay = fallback["effective"].clone();
        unsafe_overlay["tools"]["executors"] = json!({
            "sh": {"program": "/bin/sh", "env_allowlist": ["PYTHONPATH"]}
        });
        let overlay = json!({
            "version": 1,
            "revision": 5,
            "runtime": unsafe_overlay["runtime"],
            "prompts": unsafe_overlay["prompts"],
            "tools": unsafe_overlay["tools"],
        });
        fs::write(h.settings_path(), serde_json::to_vec(&overlay).unwrap()).unwrap();
        fs::set_permissions(h.settings_path(), fs::Permissions::from_mode(0o600)).unwrap();
        h.start().await;
        let stale = h.get().await;
        assert_eq!(stale["source"], "config");
        assert_eq!(stale["revision"], 0);
        assert_eq!(stale["warnings"], json!(["settings_file_invalid"]));
        assert_eq!(stale["effective"]["tools"]["timeout_ms"], 30_000);
        assert!(h.settings_path().exists());
        h.stop();
    })
    .await
    .expect("M2 harness bad-file deadline");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn m2_active_turn_keeps_one_generation_and_next_step_observes_save() {
    tokio::time::timeout(CASE, async {
        let mock = Mock::new().await;
        mock.tool_once();
        mock.set_delay(Duration::from_millis(600));
        let mut h = Harness::new(&mock.url);
        h.start().await;
        let initial = h.get().await;
        let initial_revision = initial["revision"].as_u64().unwrap();
        let session = h.create().await;
        h.rpc(
            "session.submit",
            json!({"session_id":session,"operation_id":Uuid::new_v4(),"text":"two step atomic turn"}),
        )
        .await;
        // The first request is recorded and the mock is deliberately delayed, so
        // the save lands while step one is frozen and in flight.
        bounded(async {
            while mock.requests().is_empty() {
                tick().await;
            }
        })
        .await;
        let mut next = initial["effective"].clone();
        next["runtime"]["empty_reply_limit"] = json!(7);
        next["prompts"]["global"] = json!("M2 ATOMIC HOT PROMPT");
        let saved = h.save(&next, Some(initial_revision)).await;
        assert_eq!(saved["source"], "settings");
        let state = h
            .wait_state(&session, |state| ended(state, "completed", 1))
            .await;
        assert_eq!(state["runs"][0]["status"], "completed");
        assert_eq!(state["controls"]["user_stopped"], false);
        let requests = mock.requests();
        assert_eq!(requests.len(), 2);
        let system = |request: &Value| {
            request["messages"][0]["content"]
                .as_str()
                .unwrap_or("")
                .to_owned()
        };
        assert!(!system(&requests[0]).contains("M2 ATOMIC HOT PROMPT"));
        assert!(system(&requests[1]).contains("M2 ATOMIC HOT PROMPT"));
        // The observation surface reports live configuration, while the running
        // step above kept its frozen generation.
        let live = h.state(&session).await;
        assert_eq!(live["configuration"]["settings"]["empty_reply_limit"], 7);
        h.stop();
    })
    .await
    .expect("M2 atomic generation deadline");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn m2_l2_summary_writes_a_replayable_v4_request_in_a_real_process() {
    tokio::time::timeout(CASE, async {
        let mock = Mock::new().await;
        let mut h = Harness::new(&mock.url);
        h.start().await;

        // Seed four large historical turns under a generous budget; the L2
        // step later gets a smaller hot-saved budget.
        let initial = h.get().await;
        let mut seed = initial["effective"].clone();
        seed["runtime"]["context_budget_tokens"] = json!(64_000);
        seed["runtime"]["compaction"]["enabled"] = json!(false);
        h.save(&seed, Some(initial["revision"].as_u64().unwrap()))
            .await;
        let session = h.create().await;
        for count in 1..=4 {
            h.rpc(
                "session.submit",
                json!({
                    "session_id": session,
                    "operation_id": Uuid::new_v4(),
                    "text": "old".repeat(2500),
                }),
            )
            .await;
            h.wait_state(&session, |state| ended(state, "completed", count))
                .await;
        }
        assert_eq!(mock.requests().len(), 4);

        // Hot-save a smaller budget and L2-capable compaction for the next step.
        let initial = h.get().await;
        let revision = initial["revision"].as_u64().unwrap();
        let mut next = initial["effective"].clone();
        // Keep the raw request gated (~54.4 KB), but allow the compacted v4
        // request (~41 KB), including the main tool schemas and gate overhead.
        next["runtime"]["context_budget_tokens"] = json!(14_000);
        next["runtime"]["compaction"]["enabled"] = json!(true);
        next["runtime"]["compaction"]["l1_enabled"] = json!(true);
        next["runtime"]["compaction"]["l2_enabled"] = json!(true);
        next["runtime"]["compaction"]["l1_keep_recent_messages"] = json!(2);
        let saved = h.save(&next, Some(revision)).await;
        assert_eq!(saved["saved"], true);

        h.rpc(
            "session.submit",
            json!({
                "session_id": session,
                "operation_id": Uuid::new_v4(),
                "text": "newest small",
            }),
        )
        .await;
        let terminal = h
            .wait_state(&session, |state| {
                ended(state, "completed", 5) || ended(state, "failed", 5)
            })
            .await;
        if !ended(&terminal, "completed", 5) {
            let events = h
                .rpc(
                    "session.events",
                    json!({"session_id":session,"after_seq":"0","limit":100}),
                )
                .await;
            let blocked = events["events"]
                .as_array()
                .unwrap()
                .iter()
                .find(|event| event["payload"]["action"] == "context_blocked");
            panic!(
                "requests={}, run={}, context_blocked={blocked:?}",
                mock.requests().len(),
                terminal["runs"][4]
            );
        }

        let requests = mock.requests();
        assert_eq!(requests.len(), 6, "4 seeded + summary + main");
        let summary_request = &requests[4];
        assert!(
            summary_request.get("tools").is_none()
                || summary_request["tools"]
                    .as_array()
                    .is_some_and(Vec::is_empty),
            "L2 summary request must not expose tools"
        );
        assert!(
            summary_request["messages"][0]["content"]
                .as_str()
                .unwrap()
                .starts_with("You are producing a bounded")
        );
        let main_request = &requests[5];
        let summary_message = main_request["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|message| {
                message["role"] == "assistant"
                    && message["content"]
                        .as_str()
                        .is_some_and(|content| content.starts_with("[Harness L2 context summary;"))
            })
            .expect("v4 summary assistant message");
        assert!(summary_message.get("tool_calls").is_none());

        let events = h
            .rpc(
                "session.events",
                json!({"session_id": session, "limit": 1000}),
            )
            .await;
        let snapshots: Vec<&Value> = events["events"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e["type"] == "request.snapshot")
            .collect();
        assert_eq!(snapshots.len(), 6);
        assert_eq!(
            snapshots.last().unwrap()["payload"]["projection_version"],
            json!(4)
        );

        let state = h.state(&session).await;
        assert_eq!(state["configuration"]["available"], true);
        h.stop();
    })
    .await
    .expect("m2 L2 case exceeded deadline");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn m2_l2_invalid_summary_blocks_without_publishing_a_v4_request() {
    tokio::time::timeout(CASE, async {
        let mock = Mock::new().await;
        let mut h = Harness::new(&mock.url);
        h.start().await;
        let initial = h.get().await;
        let mut seed = initial["effective"].clone();
        seed["runtime"]["compaction"]["enabled"] = json!(false);
        seed["runtime"]["context_budget_tokens"] = json!(64_000);
        h.save(&seed, Some(initial["revision"].as_u64().unwrap()))
            .await;
        let session = h.create().await;
        for count in 1..=4 {
            h.rpc(
                "session.submit",
                json!({
                    "session_id": session,
                    "operation_id": Uuid::new_v4(),
                    "text": "old".repeat(2500),
                }),
            )
            .await;
            h.wait_state(&session, |state| ended(state, "completed", count))
                .await;
        }

        let before = h.get().await;
        let revision = before["revision"].as_u64().unwrap();
        let mut next = before["effective"].clone();
        next["runtime"]["context_budget_tokens"] = json!(14_000);
        next["runtime"]["compaction"]["enabled"] = json!(true);
        next["runtime"]["compaction"]["l1_enabled"] = json!(true);
        next["runtime"]["compaction"]["l1_keep_recent_messages"] = json!(2);
        h.save(&next, Some(revision)).await;
        mock.invalid_summary();

        h.rpc(
            "session.submit",
            json!({
                "session_id": session,
                "operation_id": Uuid::new_v4(),
                "text": "newest small",
            }),
        )
        .await;
        h.wait_state(&session, |state| ended(state, "failed", 5))
            .await;

        let requests = mock.requests();
        assert_eq!(
            requests.len(),
            6,
            "four seeded requests and one format retry"
        );
        assert!(
            requests[4]["messages"][0]["content"]
                .as_str()
                .unwrap()
                .starts_with("You are producing a bounded")
        );
        assert_eq!(requests[4]["messages"], requests[5]["messages"]);
        let events = h
            .rpc(
                "session.events",
                json!({"session_id": session, "limit": 1000}),
            )
            .await;
        let snapshots: Vec<&Value> = events["events"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e["type"] == "request.snapshot")
            .collect();
        assert_eq!(snapshots.len(), 6);
        assert!(
            snapshots[4..]
                .iter()
                .all(|s| s["payload"]["purpose"] == "context_summary")
        );
        assert!(
            snapshots
                .iter()
                .all(|s| s["payload"]["projection_version"] != json!(4)),
            "an invalid summary must not publish a v4 main request"
        );
        h.stop();
    })
    .await
    .expect("m2 L2 invalid-summary case exceeded deadline");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn m2_workspace_overlay_applies_before_storage_and_requires_restart() {
    tokio::time::timeout(CASE, async {
        let mock = Mock::new().await;
        let mut h = Harness::new(&mock.url);
        let root = h.root.path().to_path_buf();
        let first = fs::canonicalize(root.join("workspace")).unwrap();
        let second = root.join("second-workspace");
        let third = root.join("third-workspace");
        for path in [&second, &third] {
            fs::create_dir(path).unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let second = fs::canonicalize(&second).unwrap();
        let third = fs::canonicalize(&third).unwrap();
        let config_before = fs::read(root.join("core.toml")).unwrap();

        // The first workspace owns a session. Switching to another path must
        // not migrate or delete it; switching back must make it visible again.
        h.start().await;
        let old_session = h.create().await;
        let listed = h.rpc("session.list", json!({})).await;
        assert!(
            listed["sessions"]
                .as_array()
                .unwrap()
                .iter()
                .any(|session| session["id"] == old_session)
        );
        h.stop();

        let data = root.join("data");
        assert!(data.is_dir());
        let overlay = json!({
            "version": 1,
            "revision": 5,
            "workspace_dir": second.to_str().unwrap()
        });
        let overlay_path = data.join("workspace-settings.json");
        fs::write(&overlay_path, serde_json::to_vec_pretty(&overlay).unwrap()).unwrap();
        fs::set_permissions(&overlay_path, fs::Permissions::from_mode(0o600)).unwrap();
        h.start().await;
        assert!(
            h.rpc("session.list", json!({})).await["sessions"]
                .as_array()
                .unwrap()
                .is_empty(),
            "another workspace must not see the old workspace sessions"
        );

        let info = h.rpc("system.info", json!({})).await;
        assert!(capabilities(&info).contains(&"workspace.settings.get"));
        let get = h.rpc("workspace.settings.get", json!({})).await;
        assert_eq!(get["source"], "settings");
        assert_eq!(get["revision"], 5);
        assert_eq!(get["restart_required"], true);
        assert_eq!(
            get["effective"]["workspace_dir"],
            second.to_string_lossy().into_owned()
        );
        assert_eq!(
            get["current"]["workspace_dir"],
            second.to_string_lossy().into_owned()
        );
        assert_eq!(
            h.rpc("harness.settings.get", json!({})).await["read_only"]["workspace_dir"],
            second.to_string_lossy().into_owned()
        );

        let saved = h
            .rpc(
                "workspace.settings.save",
                json!({
                    "workspace_dir": third.to_string_lossy(),
                    "expected_revision": 5,
                }),
            )
            .await;
        assert_eq!(saved["source"], "settings");
        assert_eq!(saved["revision"], 6);
        assert_eq!(saved["restart_required"], true);
        assert_eq!(
            saved["effective"]["workspace_dir"],
            third.to_string_lossy().into_owned()
        );
        assert_eq!(
            saved["current"]["workspace_dir"],
            second.to_string_lossy().into_owned()
        );
        assert_eq!(
            h.rpc("harness.settings.get", json!({})).await["read_only"]["workspace_dir"],
            second.to_string_lossy().into_owned(),
            "saving must not hot-change the live workspace"
        );
        assert_eq!(fs::read(root.join("core.toml")).unwrap(), config_before);
        assert_eq!(
            fs::metadata(&overlay_path).unwrap().permissions().mode() & 0o777,
            0o600
        );

        h.stop();
        h.start().await;
        let after_restart = h.rpc("workspace.settings.get", json!({})).await;
        assert_eq!(after_restart["source"], "settings");
        assert_eq!(
            after_restart["effective"]["workspace_dir"],
            third.to_string_lossy().into_owned()
        );
        assert_eq!(
            after_restart["current"]["workspace_dir"],
            third.to_string_lossy().into_owned()
        );
        assert_eq!(
            h.rpc("harness.settings.get", json!({})).await["read_only"]["workspace_dir"],
            third.to_string_lossy().into_owned()
        );

        let reset = h
            .rpc("workspace.settings.reset", json!({"expected_revision": 6}))
            .await;
        assert_eq!(reset["source"], "config");
        assert_eq!(reset["revision"], 0);
        assert_eq!(
            reset["effective"]["workspace_dir"],
            first.to_string_lossy().into_owned()
        );
        assert_eq!(
            reset["current"]["workspace_dir"],
            third.to_string_lossy().into_owned(),
            "reset is also restart-only"
        );
        assert!(!overlay_path.exists());

        h.stop();
        h.start().await;
        let restored = h.rpc("workspace.settings.get", json!({})).await;
        assert_eq!(restored["source"], "config");
        assert_eq!(
            restored["current"]["workspace_dir"],
            first.to_string_lossy().into_owned()
        );
        assert!(
            h.rpc("session.list", json!({})).await["sessions"]
                .as_array()
                .unwrap()
                .iter()
                .any(|session| session["id"] == old_session),
            "switching back to the original canonical path must restore its session view"
        );
        assert_eq!(fs::read(root.join("core.toml")).unwrap(), config_before);
        h.stop();
    })
    .await
    .expect("M2 workspace settings deadline");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn m2_invalid_workspace_overlay_falls_back_and_can_be_repaired() {
    tokio::time::timeout(CASE, async {
        let mock = Mock::new().await;
        let mut h = Harness::new(&mock.url);
        let root = h.root.path().to_path_buf();
        let first = fs::canonicalize(root.join("workspace")).unwrap();
        let second = root.join("second-workspace");
        fs::create_dir(&second).unwrap();
        fs::set_permissions(&second, fs::Permissions::from_mode(0o700)).unwrap();
        let second = fs::canonicalize(&second).unwrap();
        let data = root.join("data");
        fs::create_dir(&data).unwrap();
        fs::set_permissions(&data, fs::Permissions::from_mode(0o700)).unwrap();
        let overlay = data.join("workspace-settings.json");
        fs::write(&overlay, b"not-json").unwrap();
        fs::set_permissions(&overlay, fs::Permissions::from_mode(0o600)).unwrap();
        let config_before = fs::read(root.join("core.toml")).unwrap();
        h.start().await;

        let get = h.rpc("workspace.settings.get", json!({})).await;
        assert_eq!(get["source"], "config");
        assert_eq!(
            get["effective"]["workspace_dir"],
            first.to_string_lossy().into_owned()
        );
        assert!(
            get["warnings"]
                .as_array()
                .unwrap()
                .iter()
                .any(|warning| warning == "workspace_settings_file_invalid")
        );
        assert_eq!(
            h.rpc("harness.settings.get", json!({})).await["read_only"]["workspace_dir"],
            first.to_string_lossy().into_owned()
        );

        let reset = h.rpc("workspace.settings.reset", json!({})).await;
        assert_eq!(reset["source"], "config");
        assert_eq!(reset["revision"], 0);
        assert!(!overlay.exists());
        let saved = h
            .rpc(
                "workspace.settings.save",
                json!({"workspace_dir": second.to_string_lossy(), "expected_revision": 0}),
            )
            .await;
        assert_eq!(
            saved["effective"]["workspace_dir"],
            second.to_string_lossy().into_owned()
        );
        h.stop();
        h.start().await;
        assert_eq!(
            h.rpc("harness.settings.get", json!({})).await["read_only"]["workspace_dir"],
            second.to_string_lossy().into_owned()
        );
        assert_eq!(fs::read(root.join("core.toml")).unwrap(), config_before);
        h.stop();
    })
    .await
    .expect("M2 invalid workspace settings deadline");
}
