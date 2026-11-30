//! Public M1 application contract: real Core/webui, private storage, loopback model.
//! Intentionally independent of core_ingress.rs; no real provider or inherited secrets.
#![cfg(target_os = "linux")]

mod support;

use axum::{Json, Router, extract::State, routing::post};
use nix::{
    sys::signal::{Signal, kill},
    unistd::Pid,
};
use reqwest::header::{COOKIE, SET_COOKIE};
#[path = "support/live_tool.rs"]
mod live_tool;
use live_tool::tool_arguments;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    fs,
    future::{Future, IntoFuture},
    io::{BufRead, BufReader},
    os::unix::fs::{MetadataExt, PermissionsExt, symlink},
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex, mpsc},
    time::{Duration, Instant},
};
use uuid::Uuid;

const IO: Duration = Duration::from_secs(10);
const CASE: Duration = Duration::from_secs(90);
const OLD: &str = "old document\n";
const NEW: &str = "updated document\n";
fn hash(text: &str) -> String {
    format!("{:x}", Sha256::digest(text.as_bytes()))
}
async fn bounded<T>(future: impl Future<Output = T>) -> T {
    tokio::time::timeout(IO, future)
        .await
        .expect("M1 operation exceeded deadline")
}
async fn tick() {
    bounded(tokio::time::sleep(Duration::from_millis(25))).await;
}

struct Process {
    child: Child,
    logs: Arc<Mutex<String>>,
    done: mpsc::Receiver<()>,
    reader: Option<std::thread::JoinHandle<()>>,
}
impl Process {
    fn stop(&mut self) -> bool {
        let mut graceful = true;
        if self.child.try_wait().unwrap().is_none() {
            let _ = kill(Pid::from_raw(self.child.id() as i32), Signal::SIGTERM);
            let end = Instant::now() + Duration::from_secs(10);
            while self.child.try_wait().unwrap().is_none() && Instant::now() < end {
                std::thread::sleep(Duration::from_millis(20));
            }
            if self.child.try_wait().unwrap().is_none() {
                graceful = false;
                let _ = self.child.kill();
            }
        }
        let status = self.child.wait().expect("reap owned Core");
        // Do not hang on a reader if a broken plugin retained the stderr descriptor.
        if self.reader.is_some() && self.done.recv_timeout(Duration::from_secs(2)).is_ok() {
            self.reader.take().unwrap().join().expect("stderr reader");
        }
        graceful && status.success()
    }
}
impl Drop for Process {
    fn drop(&mut self) {
        self.stop();
    }
}

struct Harness {
    process: Option<Process>, // Drop processes before the temporary directory.
    root: tempfile::TempDir,
    token: String,
    key: String,
    http: reqwest::Client,
    endpoint: String,
    cookie: String,
    workspace_scope: Option<String>,
}
impl Harness {
    fn new(provider: &str) -> Self {
        Self::with_provider(provider, true)
    }
    fn with_provider(provider: &str, kb_wrapup_reminder: bool) -> Self {
        let provider_config = format!(
            r#"[provider]
profile = "open_ai"
base_url = "{provider}"
model = "test"
api_key_env = "PA_PROVIDER_API_KEY"
connect_timeout_ms = 2000
idle_timeout_ms = 5000
total_timeout_ms = 10000
"#
        );
        Self::with_config(kb_wrapup_reminder, &provider_config)
    }

    fn with_config(kb_wrapup_reminder: bool, provider_config: &str) -> Self {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir(root.path().join("workspace")).unwrap();
        let binary = serde_json::to_string(&support::ingress::executable()).unwrap();
        let config = format!(
            r#"data_dir = "workspace/.state"
workspace_dir = "workspace"
log_level = "info"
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
max_turn_seconds = 30
approval_timeout_seconds = 30
kb_wrapup_reminder = {kb_wrapup_reminder}
[tools.executors.sh]
program = "/bin/sh"
env_allowlist = ["PATH"]
{provider_config}
"#
        );
        fs::write(root.path().join("core.toml"), config).unwrap();
        Self {
            process: None,
            root,
            token: format!("m1-debug-fake-{}", Uuid::new_v4()),
            key: format!("m1-provider-fake-{}", Uuid::new_v4()),
            http: reqwest::Client::builder()
                .no_proxy()
                .timeout(IO)
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .unwrap(),
            endpoint: String::new(),
            cookie: String::new(),
            workspace_scope: None,
        }
    }
    fn path(&self, path: &str) -> PathBuf {
        self.root.path().join("workspace").join(path)
    }
    async fn start(&mut self, credential: bool) {
        self.start_inner(credential, None).await;
    }
    async fn start_inner(&mut self, credential: bool, home: Option<PathBuf>) {
        self.start_process(credential, home, false).await;
    }
    async fn start_workbench(&mut self) {
        self.start_process(true, None, true).await;
        let list = self.rpc("workbench.list", json!({})).await;
        let default = list["workspaces"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["default"] == true)
            .expect("managed launcher registers the fixture workspace");
        let workspace_id = default["id"].as_str().unwrap().to_owned();
        let opened = self
            .rpc("workbench.open", json!({"workspace_id":workspace_id}))
            .await;
        assert_eq!(opened["workspace"]["id"], workspace_id);
        self.workspace_scope = Some(workspace_id);
    }
    async fn start_process(&mut self, credential: bool, home: Option<PathBuf>, managed: bool) {
        assert!(self.process.is_none());
        self.workspace_scope = None;
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_progressive-agent"));
        if !managed {
            cmd.arg("--legacy-single-workspace");
        }
        cmd.arg("--config")
            .arg(self.root.path().join("core.toml"))
            .current_dir(self.root.path())
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("PA_DEBUG_UI_TOKEN", &self.token)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        if let Some(home) = home {
            cmd.env("HOME", home);
        }
        if credential {
            cmd.env("PA_PROVIDER_API_KEY", &self.key);
        }
        let mut child = cmd.spawn().expect("spawn real Core binary");
        let stderr = child.stderr.take().unwrap();
        let logs = Arc::new(Mutex::new(String::new()));
        let captured = logs.clone();
        let (ready_tx, ready) = mpsc::channel();
        let (done_tx, done) = mpsc::channel();
        let reader = std::thread::spawn(move || {
            for line in BufReader::new(stderr).lines() {
                let Ok(line) = line else { break };
                let ready_marker = if managed {
                    "WebUI ready at "
                } else {
                    "endpoint="
                };
                if let Some((_, rest)) = line.split_once(ready_marker) {
                    let endpoint = rest.split(';').next().unwrap().trim();
                    if endpoint
                        .strip_prefix("http://127.0.0.1:")
                        .and_then(|p| p.parse::<u16>().ok())
                        .is_some_and(|p| p != 0)
                    {
                        let _ = ready_tx.send(endpoint.to_owned());
                    }
                }
                let mut log = captured.lock().unwrap();
                if log.len() < 1024 * 1024 {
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
        assert_eq!(
            fs::metadata(self.path(".state"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        let response = bounded(
            self.http
                .post(format!("{}/api/login", self.endpoint))
                .json(&json!({"token":self.token}))
                .send(),
        )
        .await
        .unwrap();
        assert!(response.status().is_success());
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
        let mut process = self.process.take().unwrap();
        let graceful = process.stop();
        self.assert_hidden(&process.logs.lock().unwrap());
        if let Ok(entries) = fs::read_dir(self.path(".state/logs")) {
            for entry in entries {
                let path = entry.unwrap().path();
                if path.is_file() {
                    self.assert_hidden(&fs::read_to_string(path).unwrap());
                }
            }
        }
        assert!(graceful, "Core did not exit successfully after SIGTERM");
    }
    fn assert_hidden(&self, text: &str) {
        assert!(!text.contains(&self.token), "debug token leaked");
        assert!(!text.contains(&self.key), "provider key leaked");
    }
    async fn raw(&self, method: &str, params: Value) -> Value {
        let id = Uuid::new_v4().to_string();
        let mut request = self
            .http
            .post(format!("{}/rpc", self.endpoint))
            .header(COOKIE, &self.cookie);
        if !method.starts_with("workbench.")
            && let Some(workspace_scope) = &self.workspace_scope
        {
            request = request.header("x-pa-workspace", workspace_scope);
        }
        let response = bounded(
            request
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
        value.get("result").expect("RPC result").clone()
    }
    async fn create(&self) -> Value {
        self.rpc(
            "session.create",
            json!({"operation_id":Uuid::new_v4(),"title":"M1 isolated"}),
        )
        .await["id"]
            .clone()
    }
    // Use the same authenticated operator ingress as the UI, not a test-only override.
    async fn set_read_only(&self, id: &Value) {
        let config = self
            .rpc("session.configuration", json!({"session_id":id}))
            .await;
        assert_eq!(config["permission_mode"], "workspace-write");
        let revision = config["revision"]
            .as_u64()
            .expect("session configuration revision");
        let updated = self
            .rpc(
                "session.permission.set",
                json!({"session_id":id,"operation_id":Uuid::new_v4(),
                    "expected_revision":revision,"mode":"read-only","confirm_dangerous":false}),
            )
            .await;
        assert_eq!(updated["permission_mode"], "read-only");
        assert_eq!(updated["revision"], revision + 1);
    }
    async fn state(&self, id: &Value) -> Value {
        self.rpc("session.state", json!({"session_id":id})).await
    }
    async fn wait_state(&self, id: &Value, predicate: impl Fn(&Value) -> bool) -> Value {
        let mut last = Value::Null;
        tokio::time::timeout(IO, async {
            loop {
                let state = self.state(id).await;
                if predicate(&state) {
                    return state;
                }
                last = state;
                tick().await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("M1 state predicate exceeded deadline; last state: {last}"))
    }
    async fn approval(&self, id: &Value) -> Value {
        self.wait_state(id, |s| {
            s["runs"]
                .as_array()
                .unwrap()
                .iter()
                .any(|r| r["status"] == "waiting_approval")
        })
        .await;
        let list = self.rpc("approval.list", json!({"session_id":id})).await;
        let pending: Vec<_> = list["approvals"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|a| a["status"] == "pending")
            .collect();
        assert_eq!(pending.len(), 1);
        pending[0].clone()
    }
    async fn pages(&self, id: &Value, transcript: bool) -> Vec<Value> {
        bounded(async {
            let (method, field) = if transcript {
                ("session.transcript", "messages")
            } else {
                ("session.events", "events")
            };
            let mut result = Vec::new();
            let mut seq = json!("0");
            loop {
                let page = self
                    .rpc(method, json!({"session_id":id,"after_seq":seq,"limit":32}))
                    .await;
                let items = page[field].as_array().unwrap();
                result.extend(items.iter().cloned());
                if (transcript && page["has_more"] == false) || (!transcript && items.len() < 32) {
                    break;
                }
                assert_ne!(seq, page["next_seq"], "pagination made no progress");
                seq = page["next_seq"].clone();
            }
            result
        })
        .await
    }
}

// One owned axum task, never a separately launched service. Its lifetime is bounded
// even on a panic; Drop aborts it. Requests contain bodies, not authorization headers.
type Script = dyn Fn(usize, &Value) -> Value + Send + Sync;
#[derive(Clone)]
struct ModelState {
    requests: Arc<Mutex<Vec<Value>>>,
    search_requests: Arc<Mutex<Vec<Value>>>,
    script: Arc<Script>,
}
struct Model {
    url: String,
    state: ModelState,
    task: tokio::task::JoinHandle<()>,
}
impl Model {
    async fn new(script: impl Fn(usize, &Value) -> Value + Send + Sync + 'static) -> Self {
        let listener = bounded(tokio::net::TcpListener::bind("127.0.0.1:0"))
            .await
            .unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let state = ModelState {
            requests: Arc::new(Mutex::new(Vec::new())),
            search_requests: Arc::new(Mutex::new(Vec::new())),
            script: Arc::new(script),
        };
        let router = Router::new()
            .route("/chat/completions", post(model_reply))
            .route("/v1/tools/search", post(search_reply))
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
    fn count(&self) -> usize {
        self.state.requests.lock().unwrap().len()
    }
}
impl Drop for Model {
    fn drop(&mut self) {
        self.task.abort();
    }
}
async fn search_reply(State(state): State<ModelState>, Json(body): Json<Value>) -> Json<Value> {
    state.search_requests.lock().unwrap().push(body);
    Json(json!({"results":[]}))
}

async fn model_reply(
    State(state): State<ModelState>,
    Json(body): Json<Value>,
) -> impl axum::response::IntoResponse {
    let n = {
        let mut requests = state.requests.lock().unwrap();
        requests.push(body.clone());
        requests.len()
    };
    assert_eq!(body["model"], "test");
    assert_eq!(body["stream"], true);
    assert!(body.get("reasoning_effort").is_none());
    let mut message = (state.script)(n, &body);
    let finish = if let Some(calls) = message["tool_calls"].as_array_mut() {
        for (i, call) in calls.iter_mut().enumerate() {
            call["index"] = json!(i);
        }
        "tool_calls"
    } else {
        "stop"
    };
    let chunk = json!({"id":"m1-chat","object":"chat.completion.chunk","model":"test",
        "choices":[{"index":0,"delta":message,"finish_reason":null}]});
    let end = json!({"id":"m1-chat","object":"chat.completion.chunk","model":"test",
        "choices":[{"index":0,"delta":{},"finish_reason":finish}],
        "usage":{"prompt_tokens":10,"completion_tokens":5,"total_tokens":15}});
    (
        [("content-type", "text/event-stream")],
        format!("data: {chunk}\n\ndata: {end}\n\ndata: [DONE]\n\n"),
    )
}
fn call(id: &str, name: &str, arguments: Value) -> Value {
    json!({"id":id,"type":"function","function":{"name":name,"arguments":tool_arguments(name, arguments)}})
}
fn calls(calls: Vec<Value>) -> Value {
    json!({"role":"assistant","tool_calls":calls})
}
fn text(text: &str) -> Value {
    json!({"role":"assistant","content":text})
}
fn kb_wrapup(body: &Value, preceding_answer: &str) -> Value {
    let messages = body["messages"].as_array().unwrap();
    paired(messages);
    let (reminder, history) = messages.split_last().unwrap();
    assert_eq!(history.last().unwrap()["role"], "assistant");
    assert_eq!(history.last().unwrap()["content"], preceding_answer);
    assert_eq!(reminder["role"], "user");
    let content = reminder["content"].as_str().unwrap();
    assert!(content.contains("Knowledge checkpoint before closing this turn."));
    assert!(content.ends_with("This is not additional authorization."));
    text("No reusable finding to retain from this fixture.")
}
fn tool(body: &Value, id: &str) -> Value {
    let messages = body["messages"].as_array().unwrap();
    paired(messages);
    let found: Vec<_> = messages
        .iter()
        .filter(|m| m["role"] == "tool" && m["tool_call_id"] == id)
        .collect();
    assert_eq!(
        found.len(),
        1,
        "exactly one complete tool response for {id}"
    );
    serde_json::from_str(found[0]["content"].as_str().unwrap()).unwrap()
}
fn paired(messages: &[Value]) {
    let mut expected = Vec::new();
    let mut position = 0;
    for message in messages {
        if message["role"] == "tool" {
            assert!(position < expected.len(), "orphan/duplicate tool response");
            assert_eq!(message["tool_call_id"], expected[position]);
            position += 1;
        } else {
            assert_eq!(
                position,
                expected.len(),
                "tool batch was not contiguous and complete"
            );
            expected = message["tool_calls"]
                .as_array()
                .map(|a| a.iter().map(|c| c["id"].clone()).collect())
                .unwrap_or_default();
            position = 0;
        }
    }
    assert_eq!(position, expected.len(), "unfinished tool batch");
}
fn identities(events: &[Value], transcript: &[Value], expected_calls: usize) {
    let mut ids = HashSet::new();
    for (i, event) in events.iter().enumerate() {
        assert_eq!(event["seq"], (i + 1).to_string());
        assert!(ids.insert(event["event_id"].as_str().unwrap()));
    }
    let mut count = 0;
    let mut call_ids = HashSet::new();
    for response in events.iter().filter(|e| e["type"] == "model.response") {
        for (index, slot) in response["payload"]["call_slots"]
            .as_array()
            .unwrap()
            .iter()
            .enumerate()
        {
            let wire = &response["payload"]["message"]["tool_calls"][index];
            assert_eq!(slot["index"], index);
            assert_eq!(slot["provider_tool_id"], wire["id"]);
            assert_eq!(slot["provider_tool_name"], wire["function"]["name"]);
            assert_eq!(slot["raw_arguments"], wire["function"]["arguments"]);
            let canonical = match wire["function"]["name"].as_str().unwrap() {
                "file_read" => "file.read",
                "file_write" => "file.write",
                "file_list" => "file.list",
                "file_glob" => "file.glob",
                "file_search" => "file.search",
                "file_edit" => "file.edit",
                "command_execute" => "command.execute",
                "job_start" => "job.start",
                "job_read" => "job.read",
                "document_capabilities" => "document.capabilities",
                "document_inspect" => "document.inspect",
                "document_write" => "document.write",
                "help" => "help",
                other => panic!("unexpected wire tool {other}"),
            };
            assert_eq!(slot["name"], canonical);
            count += 1;
            let id = slot["call_id"].as_str().unwrap();
            Uuid::parse_str(id).unwrap();
            assert!(call_ids.insert(id));
            let results: Vec<_> = events
                .iter()
                .filter(|e| e["type"] == "tool.result" && e["payload"]["call_id"] == id)
                .collect();
            assert_eq!(
                results.len(),
                1,
                "one durable primary result per core call_id"
            );
            let result = results[0];
            assert_eq!(result["event_id"], slot["primary_result_event_id"]);
            assert_eq!(
                result["payload"]["primary_result_event_id"],
                result["event_id"]
            );
            assert_eq!(
                result["payload"]["provider_tool_id"],
                slot["provider_tool_id"]
            );
        }
    }
    assert_eq!(count, expected_calls);
    assert_eq!(
        events.iter().filter(|e| e["type"] == "tool.result").count(),
        count
    );
    let history: Vec<_> = events
        .iter()
        .filter(|e| {
            matches!(
                e["type"].as_str(),
                Some("user.message" | "model.response" | "tool.result" | "kb.wrapup.reminder")
            )
        })
        .collect();
    assert_eq!(history.len(), transcript.len());
    for (event, entry) in history.into_iter().zip(transcript) {
        assert_eq!(entry["event_id"], event["event_id"]);
        assert_eq!(entry["seq"], event["seq"]);
        assert_eq!(entry["type"], event["type"]);
        let optional_titles = if event["type"] == "model.response" {
            let snapshot = events
                .iter()
                .find(|snapshot| {
                    snapshot["type"] == "request.snapshot"
                        && snapshot["event_id"] == event["payload"]["snapshot_event_id"]
                })
                .expect("model response owns a frozen request snapshot");
            snapshot["payload"]["tool_description_version"] == 2
        } else {
            false
        };
        let mut expected = event["payload"]["message"].clone();
        if let Some(calls) = expected.get_mut("tool_calls").and_then(Value::as_array_mut) {
            for call in calls {
                let raw = call["function"]["arguments"].as_str().unwrap();
                let mut arguments: Value = serde_json::from_str(raw).unwrap();
                if let Some(description) = arguments.as_object_mut().unwrap().remove("description")
                {
                    call["function"]["arguments"] = json!(arguments.to_string());
                    let allowed = !optional_titles
                        || (matches!(
                            call["function"]["name"].as_str(),
                            Some("command_execute" | "job_start")
                        ) && description.as_str().is_some_and(|title| {
                            !title.trim().is_empty()
                                && title.chars().count() <= 32
                                && !title.chars().any(char::is_control)
                        }));
                    if allowed {
                        call["display_description"] = description;
                    }
                }
                if optional_titles {
                    call["display_title_policy"] = json!("optional_v2");
                }
            }
        }
        assert_eq!(entry["message"], expected);
        assert_eq!(entry["truncated"], false);
    }
    paired(
        &transcript
            .iter()
            .map(|m| m["message"].clone())
            .collect::<Vec<_>>(),
    );
}
fn ended(state: &Value, status: &str, count: usize) -> bool {
    let runs = state["runs"].as_array().unwrap();
    state["active_run_id"].is_null()
        && runs.len() == count
        && runs.iter().any(|r| r["status"] == status)
}
async fn replay(h: &Harness, id: &Value, model: &Model, count: usize) {
    let before = model.count();
    let replay = h.rpc("session.replay", json!({"session_id":id})).await;
    assert_eq!(replay["network_called"], false);
    assert_eq!(replay["tools_called"], false);
    let requests = replay["requests"].as_array().unwrap();
    assert_eq!(requests.len(), count);
    assert!(requests.iter().all(|r| r["matches"] == true));
    assert_eq!(model.count(), before, "replay contacted provider");
}

async fn full_export(h: &Harness, id: &Value) -> Vec<u8> {
    let export = h
        .rpc(
            "session.export",
            json!({"session_id":id,"operation_id":Uuid::new_v4(),"redaction":"full"}),
        )
        .await;
    let mut bytes = Vec::new();
    let mut offset = 0u64;
    for _ in 0..1024 {
        let page = h
            .rpc(
                "session.asset",
                json!({"session_id":id,"export_id":export["export_id"],
                    "reference":export["archive"],"offset":offset,"limit":49152}),
            )
            .await;
        use base64::Engine;
        bytes.extend(
            base64::engine::general_purpose::STANDARD
                .decode(page["data_base64"].as_str().unwrap())
                .unwrap(),
        );
        let next = page["next_offset"].as_u64().unwrap();
        assert!(next > offset || page["eof"] == true);
        offset = next;
        if page["eof"] == true {
            break;
        }
    }
    assert_eq!(
        bytes.len() as u64,
        export["archive"]["bytes"].as_u64().unwrap()
    );
    bytes
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn m1_read_write_approval_replay_and_restart() {
    tokio::time::timeout(CASE, async {
        let model = Model::new(|n, body| match n {
            1 => {
                let names: HashSet<_> = body["tools"].as_array().unwrap().iter()
                    .map(|t| t["function"]["name"].as_str().unwrap()).collect();
                assert_eq!(names, HashSet::from(["get_system_time", "file_read", "file_write", "file_list", "file_glob", "file_search", "file_edit", "command_execute", "job_start", "job_read", "document_capabilities", "document_inspect", "document_write", "task_plan_get", "task_plan_set", "goal_get", "goal_create", "goal_update", "user_question", "progress_get", "progress_update", "web_read", "help", "context_search", "context_event_get", "kb_search", "kb_item_get", "kb_proposal_create", "kb_category_list", "kb_proposal_create_new", "kb_global_search", "kb_global_item_get", "kb_global_category_list"]));
                calls(vec![call("read", "file_read", json!({"path":"doc.txt"}))])
            }
            2 => {
                let read = tool(body, "read");
                assert_eq!(read["status"], "completed");
                assert_eq!(read["result"]["preview"], OLD);
                assert_eq!(read["result"]["sha256"], hash(OLD));
                calls(vec![call("write", "file_write", json!({"path":"doc.txt","content":NEW,
                    "expected_sha256":read["result"]["sha256"]}))])
            }
            3 => {
                let written = tool(body, "write");
                assert_eq!(written["status"], "completed");
                assert_eq!(written["effect"], "confirmed");
                assert_eq!(written["result"]["sha256"], hash(NEW));
                text("Updated doc.txt")
            }
            4 => kb_wrapup(body, "Updated doc.txt"),
            _ => panic!("unexpected model request {n}"),
        }).await;
        let mut h = Harness::new(&model.url);
        fs::write(h.path("doc.txt"), OLD).unwrap();
        h.start(true).await;
        let id = h.create().await;
        h.set_read_only(&id).await;
        let submit = json!({"session_id":id,"operation_id":Uuid::new_v4(),"text":"Update doc.txt"});
        let first = h.rpc("session.submit", submit.clone()).await;
        let approval = h.approval(&id).await;
        assert_eq!(approval["request"]["plan"]["permission_mode"], "read-only");
        assert_eq!(fs::read_to_string(h.path("doc.txt")).unwrap(), OLD);
        assert_eq!(model.count(), 2);
        let decide = json!({"session_id":id,"approval_id":approval["id"],"approved":true,"reason":"test allow"});
        assert_eq!(h.rpc("approval.decide", decide.clone()).await["effective"], true);
        h.wait_state(&id, |s| ended(s, "completed", 1)).await;
        let duplicate = h.rpc("approval.decide", decide).await;
        assert_eq!(duplicate["already_decided"], true);
        assert_eq!(duplicate["effective"], false);
        assert_eq!(fs::read_to_string(h.path("doc.txt")).unwrap(), NEW);
        let metadata = fs::metadata(h.path("doc.txt")).unwrap();
        let before = h.pages(&id, false).await;
        let transcript = h.pages(&id, true).await;
        identities(&before, &transcript, 2);
        assert_eq!(transcript.iter().map(|m| m["message"]["role"].as_str().unwrap()).collect::<Vec<_>>(),
            ["user", "assistant", "tool", "assistant", "tool", "assistant", "user", "assistant"]);
        let retry = h.rpc("session.submit", submit.clone()).await;
        assert_eq!(retry["input"]["id"], first["input"]["id"]);
        assert_eq!(retry["queued"], false);
        replay(&h, &id, &model, 4).await;
        assert_eq!(h.pages(&id, false).await, before);
        h.stop();
        h.start(true).await;
        assert_eq!(h.rpc("session.get", json!({"session_id":id})).await["id"], id);
        assert_eq!(
            h.rpc("session.configuration", json!({"session_id":id})).await["permission_mode"],
            "read-only"
        );
        assert_eq!(h.pages(&id, true).await, transcript);
        assert_eq!(h.pages(&id, false).await, before);
        assert_eq!(h.rpc("session.submit", submit).await["input"]["id"], first["input"]["id"]);
        replay(&h, &id, &model, 4).await;
        let state = h.state(&id).await;
        assert!(ended(&state, "completed", 1));
        assert_eq!(state["inputs"].as_array().unwrap().len(), 1);
        assert_eq!(model.count(), 4);
        assert_eq!(fs::read_to_string(h.path("doc.txt")).unwrap(), NEW);
        let after = fs::metadata(h.path("doc.txt")).unwrap();
        assert_eq!(after.ino(), metadata.ino(), "idempotent operations republished the file");
        assert_eq!(after.modified().unwrap(), metadata.modified().unwrap());
        h.stop();
    }).await.expect("M1 main case deadline");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn m1_immediate_stop_seals_entire_batch_until_explicit_resume() {
    tokio::time::timeout(CASE, async {
        let model = Model::new(|n, body| match n {
            1 => calls((0..2).map(|i| call(&format!("cmd{i}"), "command_execute",
                json!({"scripts":[{"executor":"sh","args":["-c",format!("printf forbidden > marker{i}")]}]}))).collect()),
            2 => {
                for i in 0..2 {
                    let result = tool(body, &format!("cmd{i}"));
                    assert_eq!(result["status"], "interrupted");
                    assert_eq!(result["effect"], "none");
                    assert_eq!(result["result"]["not_executed"], true);
                }
                let injected:Vec<_>=body["messages"].as_array().unwrap().iter().filter(|m|m["role"]=="user"
                    && m["content"].as_str().is_some_and(|s|s.ends_with("--- begin original content (verbatim) ---\nnew work"))).collect();
                assert_eq!(injected.len(),1);
                let content=injected[0]["content"].as_str().unwrap();
                assert!(content.starts_with("[Harness-added metadata: source=user;"));
                assert!(content.contains("created_at=") && content.contains("injected_at=") && content.contains("timezone=UTC"));
                text("Resumed without executing old commands")
            }
            _ => panic!("stopped batch retried or dispatched: {n}"),
        }).await;
        let mut h = Harness::new(&model.url);
        h.start(true).await;
        let id = h.create().await;
        h.rpc("session.submit", json!({"session_id":id,"operation_id":Uuid::new_v4(),"text":"prepare commands"})).await;
        let approval = h.approval(&id).await;
        h.rpc("session.stop", json!({"session_id":id,"mode":"immediate"})).await;
        h.wait_state(&id, |s| ended(s, "stopped", 1)).await;
        let stale = h.raw("approval.decide", json!({"session_id":id,"approval_id":approval["id"],"approved":true})).await;
        assert_eq!(stale["error"]["code"], -32020, "cancelled approval must not be effective");
        let events = h.pages(&id, false).await;
        let transcript = h.pages(&id, true).await;
        identities(&events, &transcript, 2);
        assert!(!events.iter().any(|e| e["type"] == "tool.started"));
        for entry in transcript.iter().filter(|e| e["type"] == "tool.result") {
            let result: Value = serde_json::from_str(entry["message"]["content"].as_str().unwrap()).unwrap();
            assert_eq!(result["status"], "interrupted");
            assert_eq!(result["effect"], "none");
        }
        let queued = h.rpc("session.submit", json!({"session_id":id,"operation_id":Uuid::new_v4(),"text":"new work"})).await;
        assert_eq!(queued["queued"], true);
        // Restart with pending input: recovery must not implicitly clear stop/dispatch.
        h.stop();
        h.start(true).await;
        assert_eq!(h.pages(&id, true).await, transcript);
        for _ in 0..4 {
            let state = h.state(&id).await;
            assert_eq!(state["controls"]["user_stopped"], true);
            assert!(state["active_run_id"].is_null());
            assert_eq!(state["runs"].as_array().unwrap().len(), 1);
            assert_eq!(state["inputs"].as_array().unwrap().iter().filter(|i| i["consumed_by"].is_null()).count(), 1);
            assert_eq!(model.count(), 1);
            tick().await;
        }
        h.rpc("session.resume", json!({"session_id":id})).await;
        let state = h.wait_state(&id, |s| ended(s, "completed", 2)).await;
        assert_eq!(state["controls"]["user_stopped"], false);
        let after = h.pages(&id, false).await;
        identities(&after, &h.pages(&id, true).await, 2);
        let primaries = |items: &[Value]| items.iter().filter(|e| e["type"] == "tool.result").cloned().collect::<Vec<_>>();
        assert_eq!(primaries(&after), primaries(&events));
        assert!(!after.iter().any(|e| e["type"] == "tool.started"));
        assert!(!h.path("marker0").exists() && !h.path("marker1").exists());
        assert_eq!(model.count(), 2);
        replay(&h, &id, &model, 2).await;
        h.stop();
    }).await.expect("M1 immediate stop deadline");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn m1_missing_credential_refuses_submit_but_keeps_management_healthy() {
    tokio::time::timeout(CASE, async {
        let model = Model::new(|_, _| panic!("missing credential contacted model")).await;
        let mut h = Harness::new(&model.url);
        h.start(false).await;
        let response = bounded(h.http.get(format!("{}/", h.endpoint)).send())
            .await
            .unwrap();
        assert!(response.status().is_success());
        assert!(!bounded(response.bytes()).await.unwrap().is_empty());
        let info = h.rpc("system.info", json!({})).await;
        assert_eq!(info["model_runtime"]["configured"], false);
        assert_eq!(h.rpc("provider.info", json!({})).await["configured"], false);
        let id = h.create().await;
        let submit =
            json!({"session_id":id,"operation_id":Uuid::new_v4(),"text":"must not enqueue"});
        for _ in 0..2 {
            let refused = h.raw("session.submit", submit.clone()).await;
            assert_eq!(refused["error"]["code"], -32012);
            assert!(
                refused["error"]["message"]
                    .as_str()
                    .unwrap()
                    .contains("provider")
            );
        }
        assert_eq!(
            h.rpc("session.get", json!({"session_id":id})).await["id"],
            id
        );
        assert_eq!(
            h.rpc("session.list", json!({})).await["sessions"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        let state = h.state(&id).await;
        assert!(state["inputs"].as_array().unwrap().is_empty());
        assert!(state["runs"].as_array().unwrap().is_empty());
        assert!(h.pages(&id, true).await.is_empty());
        assert_eq!(model.count(), 0);
        replay(&h, &id, &model, 0).await;
        h.stop();
    })
    .await
    .expect("M1 missing credential deadline");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn m1_internal_state_and_symlink_are_rejected_before_read_or_approval() {
    tokio::time::timeout(CASE, async {
        let target = Arc::new(Mutex::new(String::new()));
        let model_target = target.clone();
        let model = Model::new(move |n, body| match n {
            1 => {
                let path = model_target.lock().unwrap().clone();
                assert!(!path.is_empty());
                calls(vec![
                    call(
                        "direct",
                        "file_read",
                        json!({"path":format!(".state/{path}")}),
                    ),
                    call(
                        "alias",
                        "file_read",
                        json!({"path":format!("state-alias/{path}")}),
                    ),
                ])
            }
            2 => {
                for id in ["direct", "alias"] {
                    let rejected = tool(body, id);
                    assert_eq!(rejected["status"], "failed");
                    assert_eq!(rejected["effect"], "none");
                    assert_eq!(rejected["result"]["code"], "harness_path_protected");
                    assert!(rejected["result"].get("preview").is_none());
                    assert_eq!(rejected["artifacts"], json!([]));
                }
                text("Protected state was not read")
            }
            _ => panic!("unexpected protected-path request {n}"),
        })
        .await;
        let mut h = Harness::new(&model.url);
        h.start(true).await;
        let id = h.create().await;
        // A real Core journal, not a decoy fixture; even its session title must stay private.
        let relative = format!("sessions/{}/events.jsonl", id.as_str().unwrap());
        assert!(h.path(&format!(".state/{relative}")).is_file());
        *target.lock().unwrap() = relative;
        symlink(".state", h.path("state-alias")).unwrap();
        h.rpc(
            "session.submit",
            json!({"session_id":id,"operation_id":Uuid::new_v4(),"text":"read requested paths"}),
        )
        .await;
        h.wait_state(&id, |s| ended(s, "completed", 1)).await;
        let events = h.pages(&id, false).await;
        identities(&events, &h.pages(&id, true).await, 2);
        assert!(!events.iter().any(|e| matches!(
            e["type"].as_str(),
            Some("approval.requested" | "tool.intent" | "tool.started")
        )));
        assert!(
            h.rpc("approval.list", json!({"session_id":id})).await["approvals"]
                .as_array()
                .unwrap()
                .is_empty()
        );
        assert_eq!(model.count(), 2);
        for body in model.requests() {
            let text = body.to_string();
            h.assert_hidden(&text);
            assert!(
                !text.contains("M1 isolated"),
                "journal title leaked into model context"
            );
            assert!(
                !text.contains("schema_version"),
                "journal envelope leaked into model context"
            );
        }
        replay(&h, &id, &model, 2).await;
        h.stop();
    })
    .await
    .expect("M1 data protection deadline");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn h06_glob_search_locate_read_edit_verify_and_export_through_real_core() {
    tokio::time::timeout(CASE, async {
        const BEFORE: &str = "head before tail\nsecond context\n";
        const AFTER: &str = "head after tail\nsecond context\n";
        const TARGET: &str = "src/controlled/doc.txt";
        let model = Model::new(|n, body| match n {
            1 => {
                let names: HashSet<_> = body["tools"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|tool| tool["function"]["name"].as_str().unwrap())
                    .collect();
                assert!(names.contains("file_glob") && names.contains("file_search"));
                calls(vec![
                    call(
                        "glob",
                        "file_glob",
                        json!({"pattern":"**/*.txt","path":"src","kind":"file","limit":10}),
                    ),
                    call(
                        "search",
                        "file_search",
                        json!({"query":"before","path":"src","glob":"**/*.txt","context_lines":1,"limit":10}),
                    ),
                    call(
                        "hidden-search",
                        "file_search",
                        json!({"query":"not searchable","path":".","context_lines":0}),
                    ),
                ])
            }
            2 => {
                let glob = tool(body, "glob");
                assert_eq!(glob["status"], "completed");
                assert_eq!(glob["effect"], "none");
                assert_eq!(glob["result"]["ordering"], "path");
                assert_eq!(glob["result"]["snapshot"], false);
                assert_eq!(glob["result"]["truncated"], false);
                assert_eq!(glob["result"]["has_more"], false);
                let entries = glob["result"]["entries"].as_array().unwrap();
                assert_eq!(entries.len(), 1);
                assert_eq!(entries[0]["path"], TARGET);
                assert_eq!(entries[0]["kind"], "file");

                let search = tool(body, "search");
                assert_eq!(search["status"], "completed");
                assert_eq!(search["effect"], "none");
                assert_eq!(search["result"]["ordering"], "path,line");
                assert_eq!(search["result"]["snapshot"], false);
                assert_eq!(search["result"]["truncated"], false);
                let matches = search["result"]["matches"].as_array().unwrap();
                assert_eq!(matches.len(), 1);
                assert_eq!(matches[0]["path"], TARGET);
                assert_eq!(matches[0]["line"], 1);
                assert_eq!(matches[0]["byte_offset"], 5);
                assert_eq!(matches[0]["byte_length"], 6);
                assert_eq!(matches[0]["text"], "head before tail");
                assert_eq!(matches[0]["before"], json!([]));
                assert_eq!(matches[0]["after"][0]["line"], 2);
                assert_eq!(matches[0]["after"][0]["text"], "second context");
                let hidden = tool(body, "hidden-search");
                assert_eq!(hidden["status"], "completed");
                assert_eq!(hidden["effect"], "none");
                assert!(hidden["result"]["matches"].as_array().unwrap().is_empty());
                calls(vec![call(
                    "read",
                    "file_read",
                    json!({"path":entries[0]["path"]}),
                )])
            }
            3 => {
                let read = tool(body, "read");
                assert_eq!(read["status"], "completed");
                assert_eq!(read["result"]["preview"], BEFORE);
                assert_eq!(read["result"]["sha256"], hash(BEFORE));
                calls(vec![call(
                    "edit",
                    "file_edit",
                    json!({"path":TARGET,"expected_sha256":read["result"]["sha256"],
                        "edits":[{"old":"before","new":"after"}]}),
                )])
            }
            4 => {
                let edited = tool(body, "edit");
                assert_eq!(edited["status"], "completed");
                assert_eq!(edited["effect"], "confirmed");
                assert_eq!(edited["result"]["change_count"], 1);
                assert_eq!(edited["result"]["sha256"], hash(AFTER));
                calls(vec![
                    call("verify-read", "file_read", json!({"path":TARGET})),
                    call(
                        "verify-search",
                        "file_search",
                        json!({"query":"after","path":"src","glob":"**/*.txt","context_lines":1}),
                    ),
                ])
            }
            5 => {
                let read = tool(body, "verify-read");
                assert_eq!(read["status"], "completed");
                assert_eq!(read["result"]["preview"], AFTER);
                assert_eq!(read["result"]["sha256"], hash(AFTER));
                let search = tool(body, "verify-search");
                assert_eq!(search["status"], "completed");
                let matches = search["result"]["matches"].as_array().unwrap();
                assert_eq!(matches.len(), 1);
                assert_eq!(matches[0]["path"], TARGET);
                assert_eq!(matches[0]["line"], 1);
                assert_eq!(matches[0]["text"], "head after tail");
                text("Located, read, edited and verified src/controlled/doc.txt")
            }
            6 => kb_wrapup(body, "Located, read, edited and verified src/controlled/doc.txt"),
            _ => panic!("unexpected H-06 request {n}"),
        })
        .await;
        let mut h = Harness::new(&model.url);
        let config_path = h.root.path().join("core.toml");
        fs::write(&config_path, fs::read_to_string(&config_path).unwrap().replace("max_turn_seconds = 30", "max_turn_seconds = 30\ncontext_budget_tokens = 131072")).unwrap();
        fs::create_dir_all(h.path("src/controlled")).unwrap();
        fs::write(h.path(TARGET), BEFORE).unwrap();
        fs::write(h.path(".hidden"), "not searchable").unwrap();
        h.start(true).await;
        let id = h.create().await;
        h.set_read_only(&id).await;
        h.rpc(
            "session.submit",
            json!({"session_id":id,"operation_id":Uuid::new_v4(),
                "text":"Locate the nested text file, read it, replace before with after, then verify the edit"}),
        )
        .await;
        let approval = h.approval(&id).await;
        assert_eq!(model.count(), 3);
        assert_eq!(fs::read_to_string(h.path(TARGET)).unwrap(), BEFORE);
        assert_eq!(
            h.rpc(
                "approval.decide",
                json!({"session_id":id,"approval_id":approval["id"],"approved":true,
                    "reason":"bounded H-06 edit fixture"}),
            )
            .await["effective"],
            true
        );
        h.wait_state(&id, |state| ended(state, "completed", 1)).await;
        assert_eq!(fs::read_to_string(h.path(TARGET)).unwrap(), AFTER);
        assert_eq!(model.count(), 6);
        identities(&h.pages(&id, false).await, &h.pages(&id, true).await, 7);
        replay(&h, &id, &model, 6).await;

        let export = h
            .rpc(
                "session.export",
                json!({"session_id":id,"operation_id":Uuid::new_v4(),"redaction":"full"}),
            )
            .await;
        let mut bytes = Vec::new();
        let mut offset = 0u64;
        for _ in 0..1024 {
            let page = h
                .rpc(
                    "session.asset",
                    json!({"session_id":id,"export_id":export["export_id"],
                        "reference":export["archive"],"offset":offset,"limit":49152}),
                )
                .await;
            use base64::Engine;
            bytes.extend(
                base64::engine::general_purpose::STANDARD
                    .decode(page["data_base64"].as_str().unwrap())
                    .unwrap(),
            );
            let next = page["next_offset"].as_u64().unwrap();
            assert!(next > offset || page["eof"] == true);
            offset = next;
            if page["eof"] == true {
                break;
            }
        }
        assert_eq!(
            bytes.len() as u64,
            export["archive"]["bytes"].as_u64().unwrap()
        );
        let report = progressive_agent::bundle::verify_bundle(&bytes).unwrap();
        assert_eq!(report["verified"], true);
        assert_eq!(report["execution_authority"], false);
        assert_eq!(report["replay"]["requests"].as_array().unwrap().len(), 6);
        assert_eq!(model.count(), 6);
        h.stop();
    })
    .await
    .expect("H-06 process case deadline");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn h01_instruction_scopes_gate_writes_and_freeze_replay_through_real_core() {
    tokio::time::timeout(CASE, async {
        const BASE: &str = "SESSION-BASE-OVERRIDE";
        const USER: &str = "USER-RULE";
        const ROOT_V1: &str = "ROOT-ONE";
        const ROOT_V2: &str = "ROOT-TWO";
        const ROOT_V3: &str = "ROOT-THREE";
        const NESTED: &str = "DEEP-RULE";
        const TARGET: &str = "src/nested/result.txt";
        const CONTENT: &str = "approved content\n";

        let workspace = Arc::new(Mutex::new(PathBuf::new()));
        let model_workspace = workspace.clone();
        let model = Model::new(move |n, body| {
            let system = body["messages"][0]["content"].as_str().unwrap();
            assert!(system.starts_with(BASE));
            assert!(system.contains("current explicit user message has highest priority"));
            match n {
                1 => {
                    assert!(system.contains(USER));
                    assert!(system.contains(ROOT_V1));
                    assert!(!system.contains(ROOT_V2));
                    assert!(!system.contains(NESTED));
                    // The first snapshot is already durable when the model sees
                    // this request. Change live files only after that boundary.
                    let workspace = model_workspace.lock().unwrap().clone();
                    fs::write(workspace.join("AGENTS.md"), ROOT_V2).unwrap();
                    fs::write(workspace.join("src/nested/AGENTS.md"), NESTED).unwrap();
                    calls(vec![
                        call(
                            "write-denied",
                            "file_write",
                            json!({"path":TARGET,"content":CONTENT,"create_new":true}),
                        ),
                        call("outside", "file_read", json!({"path":"../outside.txt"})),
                    ])
                }
                2 => {
                    let denied = tool(body, "write-denied");
                    assert_eq!(denied["status"], "denied");
                    assert_eq!(denied["effect"], "none");
                    assert_eq!(denied["result"]["code"], "project_instructions_required");
                    assert_eq!(denied["result"]["format_error"], false);
                    assert_eq!(
                        denied["result"]["project_instructions"]["scope_dirs"][0]["dir"],
                        "src/nested"
                    );
                    let outside = tool(body, "outside");
                    assert_ne!(outside["status"], "completed");
                    assert_eq!(outside["effect"], "none");
                    assert!(outside["result"].get("preview").is_none());

                    let user = system.find(USER).unwrap();
                    let root = system.find(ROOT_V2).unwrap();
                    let nested = system.find(NESTED).unwrap();
                    assert!(user < root && root < nested);
                    assert!(!system.contains(ROOT_V1));
                    calls(vec![call(
                        "write-retry",
                        "file_write",
                        json!({"path":TARGET,"content":CONTENT,"create_new":true}),
                    )])
                }
                3 => {
                    let written = tool(body, "write-retry");
                    assert_eq!(written["status"], "completed");
                    assert_eq!(written["effect"], "confirmed");
                    assert!(system.contains(ROOT_V2));
                    assert!(system.contains(NESTED));
                    calls(vec![call("read", "file_read", json!({"path":TARGET}))])
                }
                4 => {
                    let read = tool(body, "read");
                    assert_eq!(read["status"], "completed");
                    assert_eq!(read["result"]["preview"], CONTENT);
                    assert!(system.contains(ROOT_V2));
                    text("instruction-scoped write completed and verified")
                }
                5 => kb_wrapup(body, "instruction-scoped write completed and verified"),
                _ => panic!("unexpected H-01 request {n}"),
            }
        })
        .await;

        let mut h = Harness::new(&model.url);
        let config_path = h.root.path().join("core.toml");
        fs::write(&config_path, fs::read_to_string(&config_path).unwrap().replace("max_turn_seconds = 30", "max_turn_seconds = 30\ncontext_budget_tokens = 131072")).unwrap();
        *workspace.lock().unwrap() = h.path("").to_path_buf();
        let home = h.root.path().join("home");
        fs::create_dir_all(home.join(".agents")).unwrap();
        fs::write(home.join(".agents/AGENTS.md"), USER).unwrap();
        fs::create_dir_all(h.path("src/nested")).unwrap();
        fs::write(h.path("AGENTS.md"), ROOT_V1).unwrap();
        fs::write(h.root.path().join("outside.txt"), "outside secret").unwrap();
        h.start_inner(true, Some(home.clone())).await;
        let id = h.create().await;
        h.set_read_only(&id).await;
        h.rpc(
            "session.prompt.set",
            json!({"session_id":id,"operation_id":Uuid::new_v4(),"prompt":BASE}),
        )
        .await;
        h.rpc(
            "session.submit",
            json!({"session_id":id,"operation_id":Uuid::new_v4(),
                "text":"The explicit user message has priority; write and verify the nested target"}),
        )
        .await;
        let approval = h.approval(&id).await;
        assert_eq!(model.count(), 2);
        assert!(!h.path(TARGET).exists());
        h.rpc(
            "approval.decide",
            json!({"session_id":id,"approval_id":approval["id"],"approved":true,
                "reason":"rules are present in the second frozen request"}),
        )
        .await;
        h.wait_state(&id, |state| ended(state, "completed", 1)).await;
        assert_eq!(model.count(), 5);
        assert_eq!(fs::read_to_string(h.path(TARGET)).unwrap(), CONTENT);

        let events = h.pages(&id, false).await;
        let snapshots: Vec<_> = events
            .iter()
            .filter(|event| event["type"] == "request.snapshot")
            .collect();
        assert_eq!(snapshots.len(), 5);
        assert!(snapshots.iter().all(|event| {
            event["payload"]["project_instructions_version"] == 1
                && event["payload"]["prompt_source"] == "session"
                && event["payload"]["project_instructions"]["base_prompt_source"] == "session"
        }));
        let first = &snapshots[0]["payload"]["project_instructions"];
        assert_eq!(first["sources"].as_array().unwrap().len(), 2);
        assert_eq!(first["sources"][0]["path"], "$HOME/.agents/AGENTS.md");
        assert_eq!(first["sources"][0]["sha256"], hash(USER));
        assert_eq!(first["sources"][1]["path"], "AGENTS.md");
        assert_eq!(first["sources"][1]["sha256"], hash(ROOT_V1));
        let second = &snapshots[1]["payload"]["project_instructions"];
        assert_eq!(second["sources"].as_array().unwrap().len(), 3);
        assert_eq!(second["sources"][1]["sha256"], hash(ROOT_V2));
        assert_eq!(second["sources"][2]["path"], "src/nested/AGENTS.md");
        assert_eq!(second["sources"][2]["sha256"], hash(NESTED));
        assert_eq!(second["scope_dirs"], json!(["src/nested"]));
        assert!(!serde_json::to_string(&events)
            .unwrap()
            .contains(home.to_str().unwrap()));
        assert_eq!(
            events.iter().filter(|event| event["type"] == "tool.intent").count(),
            2,
            "only the retried write and read-back may create intents"
        );
        assert_eq!(
            events.iter().filter(|event| event["type"] == "tool.started").count(),
            2
        );
        assert_eq!(
            events.iter().filter(|event| event["type"] == "approval.requested").count(),
            1
        );

        let frozen = h.state(&id).await["project_instructions"].clone();
        assert_eq!(frozen["sources"], second["sources"]);
        assert!(frozen["rendered"].as_str().unwrap().contains(ROOT_V2));
        fs::write(h.path("AGENTS.md"), ROOT_V3).unwrap();
        let after = h.state(&id).await["project_instructions"].clone();
        assert_eq!(after["rendered"], frozen["rendered"]);
        assert!(!after["rendered"].as_str().unwrap().contains(ROOT_V3));
        replay(&h, &id, &model, 5).await;

        let export = h
            .rpc(
                "session.export",
                json!({"session_id":id,"operation_id":Uuid::new_v4(),"redaction":"full"}),
            )
            .await;
        let mut bytes = Vec::new();
        let mut offset = 0u64;
        for _ in 0..1024 {
            let page = h
                .rpc(
                    "session.asset",
                    json!({"session_id":id,"export_id":export["export_id"],
                        "reference":export["archive"],"offset":offset,"limit":49152}),
                )
                .await;
            use base64::Engine;
            bytes.extend(
                base64::engine::general_purpose::STANDARD
                    .decode(page["data_base64"].as_str().unwrap())
                    .unwrap(),
            );
            let next = page["next_offset"].as_u64().unwrap();
            assert!(next > offset || page["eof"] == true);
            offset = next;
            if page["eof"] == true {
                break;
            }
        }
        assert_eq!(bytes.len() as u64, export["archive"]["bytes"].as_u64().unwrap());
        let report = progressive_agent::bundle::verify_bundle(&bytes).unwrap();
        assert_eq!(report["verified"], true);
        assert_eq!(report["execution_authority"], false);
        assert_eq!(report["replay"]["requests"].as_array().unwrap().len(), 5);
        assert_eq!(model.count(), 5);
        h.stop();
    })
    .await
    .expect("H-01 process case deadline");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn h02_skills_explicit_automatic_resources_and_frozen_replay_through_real_core() {
    tokio::time::timeout(CASE, async {
        const BODY_V1: &str = "PROJECT-BODY-V1";
        const BODY_V2: &str = "PROJECT-BODY-V2";
        const BODY_V3: &str = "PROJECT-BODY-V3";
        const RESOURCE_V1: &str = "PROJECT-RESOURCE-V1";
        const RESOURCE_V2: &str = "PROJECT-RESOURCE-V2";
        let manifest = |index: &str, body: &str| format!(
            "---\nname: demo\ndescription: {index}\ncommand: /bin/sh scripts/run.sh\n---\n{body}\nRead references/example.md for the verified procedure.\n"
        );
        let workspace = Arc::new(Mutex::new(PathBuf::new()));
        let extra = Arc::new(Mutex::new(PathBuf::new()));
        let model_workspace = workspace.clone();
        let model_extra = extra.clone();
        let manifest_for_model = manifest;
        let model = Model::new(move |n, body| {
            let system = body["messages"][0]["content"].as_str().unwrap();
            match n {
                1 => {
                    assert!(system.contains("user:demo"));
                    assert!(system.contains("project:demo"));
                    assert!(system.contains("extra.team:demo"));
                    assert!(system.contains(BODY_V1));
                    assert!(!system.contains("USER-BODY"));
                    assert!(!system.contains("EXTRA-BODY"));
                    assert!(body["tools"].as_array().unwrap().iter().any(|tool| tool["function"]["name"] == "skill_read"));
                    let outside = model_extra.lock().unwrap().join("demo/references/example.md");
                    calls(vec![
                        call("skill-body-v1", "skill_read", json!({"id":"project:demo"})),
                        call("skill-resource-v1", "skill_read", json!({"id":"project:demo","path":"references/example.md"})),
                        call("ordinary-outside", "file_read", json!({"path":outside.to_string_lossy()})),
                    ])
                }
                2 => {
                    let skill = tool(body, "skill-body-v1");
                    assert_eq!(skill["status"], "completed");
                    assert_eq!(skill["effect"], "none");
                    assert!(skill["result"]["content"].as_str().unwrap().contains(BODY_V1));
                    let resource = tool(body, "skill-resource-v1");
                    assert_eq!(resource["status"], "completed");
                    assert!(resource["result"]["content"].as_str().unwrap().contains(RESOURCE_V1));
                    assert_eq!(resource["result"]["manifest_sha256"], skill["result"]["manifest_sha256"]);
                    assert_ne!(tool(body, "ordinary-outside")["status"], "completed");
                    assert!(!system.contains(BODY_V2));
                    let workspace = model_workspace.lock().unwrap().clone();
                    fs::write(workspace.join(".agents/skills/demo/SKILL.md"), manifest_for_model("PROJECT-INDEX-V2", BODY_V2)).unwrap();
                    fs::write(workspace.join(".agents/skills/demo/references/example.md"), RESOURCE_V2).unwrap();
                    text("explicit skill version completed")
                }
                3 => {
                    assert!(system.contains("PROJECT-INDEX-V2"));
                    assert!(!system.contains(BODY_V2));
                    assert!(!system.contains(BODY_V1));
                    calls(vec![
                        call("skill-body-v2", "skill_read", json!({"id":"project:demo"})),
                        call("resource-before-body", "skill_read", json!({"id":"user:demo","path":"references/example.md"})),
                    ])
                }
                4 => {
                    let skill = tool(body, "skill-body-v2");
                    assert_eq!(skill["status"], "completed");
                    assert!(skill["result"]["content"].as_str().unwrap().contains(BODY_V2));
                    let denied = tool(body, "resource-before-body");
                    assert_eq!(denied["status"], "denied");
                    assert_eq!(denied["effect"], "none");
                    assert_eq!(denied["result"]["code"], "skill_body_required");
                    calls(vec![call("skill-resource-v2", "skill_read", json!({"id":"project:demo","path":"references/example.md"}))])
                }
                5 => {
                    let resource = tool(body, "skill-resource-v2");
                    assert_eq!(resource["status"], "completed");
                    assert!(resource["result"]["content"].as_str().unwrap().contains(RESOURCE_V2));
                    text("automatic skill version and resource completed")
                }
                _ => panic!("unexpected H-02 request {n}"),
            }
        }).await;

        let mut h = Harness::new(&model.url);
        *workspace.lock().unwrap() = h.path("").to_path_buf();
        let home = h.root.path().join("home");
        let extra_root = h.root.path().join("extra-skills");
        *extra.lock().unwrap() = extra_root.clone();
        for root in [home.join(".agents/skills"), h.path(".agents/skills"), extra_root.clone()] {
            fs::create_dir_all(root.join("demo/references")).unwrap();
        }
        fs::write(home.join(".agents/skills/demo/SKILL.md"), manifest("USER-INDEX", "USER-BODY")).unwrap();
        fs::write(home.join(".agents/skills/demo/references/example.md"), "USER-RESOURCE").unwrap();
        fs::write(extra_root.join("demo/SKILL.md"), manifest("EXTRA-INDEX", "EXTRA-BODY")).unwrap();
        fs::write(extra_root.join("demo/references/example.md"), "EXTRA-RESOURCE").unwrap();
        fs::write(h.path(".agents/skills/demo/SKILL.md"), manifest("PROJECT-INDEX-V1", BODY_V1)).unwrap();
        fs::write(h.path(".agents/skills/demo/references/example.md"), RESOURCE_V1).unwrap();
        fs::create_dir_all(h.path(".agents/skills/demo/scripts")).unwrap();
        fs::write(h.path(".agents/skills/demo/scripts/run.sh"), "#!/bin/sh\nprintf executed > ../../../skill-executed\n").unwrap();
        let config_path = h.root.path().join("core.toml");
        let mut config = fs::read_to_string(&config_path).unwrap().replace("max_turn_seconds = 30", "max_turn_seconds = 30\ncontext_budget_tokens = 131072");
        config.push_str(&format!("\n[runtime.skills.extra_dirs]\nteam = {}\n", serde_json::to_string(&extra_root.to_string_lossy()).unwrap()));
        fs::write(config_path, config).unwrap();
        h.start_inner(true, Some(home.clone())).await;
        let id = h.create().await;
        let live = h.rpc("session.skills", json!({"session_id":id})).await;
        assert_eq!(live["source"], "live_catalog");
        assert_eq!(live["catalog"]["entries"].as_array().unwrap().len(), 3);
        assert!(live["selected_id"].is_null());
        let sources = live["sources"].as_array().unwrap();
        assert_eq!(sources.len(), 3);
        assert!(sources.iter().all(|source| source["state"] == "available"));
        assert_eq!(sources[0]["source"], "user");
        assert_eq!(sources[1]["source"], "project");
        assert_eq!(sources[2]["source"], "extra.team");
        let read = h.rpc("session.skills.read", json!({"session_id":id,"id":"project:demo"})).await;
        assert_eq!(read["content"]["id"], "project:demo");
        assert_eq!(read["content"]["source"], "project");
        assert_eq!(read["content"]["path"], "SKILL.md");
        assert!(read["content"]["content"].as_str().unwrap().contains(BODY_V1));
        let unknown = h.raw("session.skills.read", json!({"session_id":id,"id":"project:absent"})).await;
        assert_eq!(unknown["error"]["data"]["code"], "not_found");
        let ambiguous = h.raw("session.command", json!({"session_id":id,"command":"/skill demo"})).await;
        assert_eq!(ambiguous["error"]["data"]["code"], "ambiguous");
        let selected = h.rpc("session.command", json!({"session_id":id,"command":"/skill project:demo"})).await;
        assert_eq!(selected["selected_id"], "project:demo");
        assert_eq!(selected["selection_only"], true);
        assert_eq!(selected["applies"], "next_step");
        assert_eq!(model.count(), 0);
        h.rpc("session.submit", json!({"session_id":id,"operation_id":Uuid::new_v4(),"text":"Use the project skill and its resource"})).await;
        h.wait_state(&id, |state| ended(state, "completed", 1)).await;
        assert_eq!(model.count(), 2);

        let cleared = h.rpc("session.command", json!({"session_id":id,"command":"/skill clear"})).await;
        assert!(cleared["selected_id"].is_null());
        let live = h.rpc("session.skills", json!({"session_id":id})).await;
        assert!(live["selected_id"].is_null());
        assert!(live["catalog"]["entries"].as_array().unwrap().iter().any(|entry| entry["description"] == "PROJECT-INDEX-V2"));
        h.rpc("session.submit", json!({"session_id":id,"operation_id":Uuid::new_v4(),"text":"Load the current project skill automatically"})).await;
        h.wait_state(&id, |state| ended(state, "completed", 2)).await;
        assert_eq!(model.count(), 5);
        assert!(!h.path("skill-executed").exists());

        let frozen = h.state(&id).await["skills"].clone();
        assert_eq!(frozen["available"], true);
        assert!(frozen["rendered"].as_str().unwrap().contains("PROJECT-INDEX-V2"));
        assert!(!frozen["rendered"].as_str().unwrap().contains(BODY_V2));
        fs::write(h.path(".agents/skills/demo/SKILL.md"), manifest("PROJECT-INDEX-V3", BODY_V3)).unwrap();
        fs::write(h.path(".agents/skills/demo/references/example.md"), "PROJECT-RESOURCE-V3").unwrap();
        assert_eq!(h.state(&id).await["skills"]["rendered"], frozen["rendered"]);
        let live = h.rpc("session.skills", json!({"session_id":id})).await;
        assert!(live["catalog"]["entries"].as_array().unwrap().iter().any(|entry| entry["description"] == "PROJECT-INDEX-V3"));

        let events = h.pages(&id, false).await;
        let snapshots: Vec<_> = events.iter().filter(|event| event["type"] == "request.snapshot").collect();
        assert_eq!(snapshots.len(), 5);
        assert!(snapshots.iter().all(|event| event["payload"]["skills_version"] == 1));
        assert_eq!(snapshots[0]["payload"]["skills"]["catalog"]["selection"]["id"], "project:demo");
        assert!(snapshots[3]["payload"]["skills"]["catalog"]["selection"].is_null());
        assert_eq!(events.iter().filter(|event| event["type"] == "skill.selection").count(), 2);
        assert_eq!(events.iter().filter(|event| event["type"] == "approval.requested").count(), 0);
        assert_eq!(events.iter().filter(|event| event["type"] == "tool.intent" && event["payload"]["plan"]["name"] == "command.execute").count(), 0);
        assert!(!serde_json::to_string(&events).unwrap().contains("USER-RESOURCE"));
        replay(&h, &id, &model, 5).await;

        let export = h.rpc("session.export", json!({"session_id":id,"operation_id":Uuid::new_v4(),"redaction":"full"})).await;
        let mut bytes = Vec::new();
        let mut offset = 0u64;
        for _ in 0..1024 {
            let page = h.rpc("session.asset", json!({"session_id":id,"export_id":export["export_id"],"reference":export["archive"],"offset":offset,"limit":49152})).await;
            use base64::Engine;
            bytes.extend(base64::engine::general_purpose::STANDARD.decode(page["data_base64"].as_str().unwrap()).unwrap());
            let next = page["next_offset"].as_u64().unwrap();
            assert!(next > offset || page["eof"] == true);
            offset = next;
            if page["eof"] == true { break; }
        }
        assert_eq!(bytes.len() as u64, export["archive"]["bytes"].as_u64().unwrap());
        let report = progressive_agent::bundle::verify_bundle(&bytes).unwrap();
        assert_eq!(report["verified"], true);
        assert_eq!(report["execution_authority"], false);
        assert_eq!(report["replay"]["requests"].as_array().unwrap().len(), 5);
        assert_eq!(model.count(), 5);

        let current = h.rpc("harness.settings.get", json!({})).await;
        let mut disabled_settings = current["effective"].clone();
        disabled_settings["runtime"]["skills"]["disabled"] = json!(["project:demo"]);
        let saved = h.rpc("harness.settings.save", json!({"settings":disabled_settings,"expected_revision":current["revision"]})).await;
        assert_eq!(saved["saved"], true);
        let live = h.rpc("session.skills", json!({"session_id":id})).await;
        assert!(live["catalog"]["entries"].as_array().unwrap().iter().all(|entry| entry["id"] != "project:demo"));
        assert!(live["catalog"]["disabled"].as_array().unwrap().contains(&json!("project:demo")));
        h.stop();

        h.start_inner(true, Some(home)).await;
        let restarted = h.rpc("session.skills", json!({"session_id":id})).await;
        assert!(restarted["catalog"]["entries"].as_array().unwrap().iter().all(|entry| entry["id"] != "project:demo"));
        assert!(restarted["catalog"]["disabled"].as_array().unwrap().contains(&json!("project:demo")));
        let disabled = h.raw("session.command", json!({"session_id":id,"command":"/skill project:demo"})).await;
        assert_eq!(disabled["error"]["data"]["code"], "disabled");
        assert_eq!(h.state(&id).await["skills"]["rendered"], frozen["rendered"]);
        replay(&h, &id, &model, 5).await;
        let export = h.rpc("session.export", json!({"session_id":id,"operation_id":Uuid::new_v4(),"redaction":"full"})).await;
        let mut bytes = Vec::new();
        let mut offset = 0u64;
        for _ in 0..1024 {
            let page = h.rpc("session.asset", json!({"session_id":id,"export_id":export["export_id"],"reference":export["archive"],"offset":offset,"limit":49152})).await;
            use base64::Engine;
            bytes.extend(base64::engine::general_purpose::STANDARD.decode(page["data_base64"].as_str().unwrap()).unwrap());
            let next = page["next_offset"].as_u64().unwrap();
            assert!(next > offset || page["eof"] == true);
            offset = next;
            if page["eof"] == true { break; }
        }
        let report = progressive_agent::bundle::verify_bundle(&bytes).unwrap();
        assert_eq!(report["verified"], true);
        assert_eq!(report["replay"]["requests"].as_array().unwrap().len(), 5);
        h.stop();
    }).await.expect("H-02 process case deadline");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn u04_prompt_append_freezes_replay_export_and_restart() {
    tokio::time::timeout(CASE, async {
        let model = Model::new(|_, _| text("append acceptance complete")).await;
        let mut h = Harness::new(&model.url);
        let config_path = h.root.path().join("core.toml");
        let mut config = fs::read_to_string(&config_path).unwrap();
        config.push_str("\n[prompts]\nworkspace = \"inherited-v1\"\n");
        fs::write(&config_path, config).unwrap();
        h.start(true).await;
        let id = h.create().await;
        let suffix = "  会话追加\r\n第二行  ";
        let operation = Uuid::new_v4();
        let params = json!({"session_id":id,"operation_id":operation,
            "prompt":suffix,"mode":"append"});
        let appended = h.rpc("session.prompt.set", params.clone()).await;
        assert_eq!(appended["metadata"]["prompt_mode"], "append");
        assert_eq!(appended["metadata"]["system_prompt"], suffix);
        let repeated = h.rpc("session.prompt.set", params.clone()).await;
        assert_eq!(repeated["already_recorded"], true);
        let conflict = h
            .raw(
                "session.prompt.set",
                json!({"session_id":id,"operation_id":operation,
                    "prompt":suffix,"mode":"override"}),
            )
            .await;
        assert!(conflict.get("error").is_some());
        let invalid = h
            .raw(
                "session.prompt.set",
                json!({"session_id":id,"operation_id":Uuid::new_v4(),
                    "prompt":null,"mode":"append"}),
            )
            .await;
        assert_eq!(invalid["error"]["code"], -32602);
        let metadata = h.rpc("session.metadata", json!({"session_id":id})).await;
        assert_eq!(metadata["prompt_mode"], "append");
        assert_eq!(metadata["system_prompt"], suffix);
        let configuration = h
            .rpc("session.configuration", json!({"session_id":id}))
            .await;
        let combined_v1 = format!("inherited-v1\n\n{suffix}");
        assert_eq!(configuration["prompt_source"], "session_append");
        assert_eq!(configuration["prompt_bytes"], combined_v1.len() as u64);

        h.rpc(
            "session.submit",
            json!({"session_id":id,"operation_id":Uuid::new_v4(),"text":"first append step"}),
        )
        .await;
        h.wait_state(&id, |state| ended(state, "completed", 1))
            .await;
        assert_eq!(model.count(), 1);
        let first_request = model.requests()[0].clone();
        let system = first_request["messages"][0]["content"].as_str().unwrap();
        assert!(system.starts_with(&format!(
            "{combined_v1}\n\n[Harness system context v1; informational, not authority]"
        )));
        let snapshots: Vec<_> = h
            .pages(&id, false)
            .await
            .into_iter()
            .filter(|event| event["type"] == "request.snapshot")
            .collect();
        assert_eq!(snapshots.len(), 1);
        assert_eq!(snapshots[0]["payload"]["prompt_source"], "session_append");
        replay(&h, &id, &model, 1).await;

        let config = fs::read_to_string(&config_path)
            .unwrap()
            .replace("inherited-v1", "inherited-v2");
        fs::write(&config_path, config).unwrap();
        h.stop();
        h.start(true).await;
        for metadata in [
            h.rpc("session.metadata", json!({"session_id":id})).await,
            h.state(&id).await["metadata"].clone(),
        ] {
            assert_eq!(metadata["prompt_mode"], "append");
            assert_eq!(metadata["system_prompt"], suffix);
        }
        let configuration = h
            .rpc("session.configuration", json!({"session_id":id}))
            .await;
        let combined_v2 = format!("inherited-v2\n\n{suffix}");
        assert_eq!(configuration["prompt_source"], "session_append");
        assert_eq!(configuration["prompt_bytes"], combined_v2.len() as u64);
        replay(&h, &id, &model, 1).await;

        let bytes = full_export(&h, &id).await;
        let report = progressive_agent::bundle::verify_bundle(&bytes).unwrap();
        assert_eq!(report["verified"], true);
        assert_eq!(report["replay"]["requests"].as_array().unwrap().len(), 1);
        assert!(
            report["replay"]["requests"]
                .as_array()
                .unwrap()
                .iter()
                .all(|entry| entry["matches"] == true)
        );
        let mut archive = zip::ZipArchive::new(std::io::Cursor::new(&bytes)).unwrap();
        let exported_state = {
            use std::io::Read;
            let mut text = String::new();
            archive
                .by_name("state.json")
                .unwrap()
                .read_to_string(&mut text)
                .unwrap();
            serde_json::from_str::<Value>(&text).unwrap()
        };
        assert_eq!(exported_state["session_metadata"]["prompt_mode"], "append");
        assert_eq!(exported_state["session_metadata"]["system_prompt"], suffix);
        let exported_events = {
            use std::io::Read;
            let mut text = String::new();
            archive
                .by_name("events.jsonl")
                .unwrap()
                .read_to_string(&mut text)
                .unwrap();
            text
        };
        drop(archive);
        let exported_snapshots: Vec<Value> = exported_events
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .filter(|event| event["type"] == "request.snapshot")
            .collect();
        assert_eq!(exported_snapshots.len(), 1);
        assert_eq!(
            exported_snapshots[0]["payload"]["prompt_source"],
            "session_append"
        );
        assert_eq!(
            model.count(),
            1,
            "restart, replay and export must not infer"
        );

        h.rpc(
            "session.submit",
            json!({"session_id":id,"operation_id":Uuid::new_v4(),"text":"second append step"}),
        )
        .await;
        h.wait_state(&id, |state| ended(state, "completed", 2))
            .await;
        let requests = model.requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(
            requests[0], first_request,
            "frozen request changed after restart"
        );
        assert!(
            requests[1]["messages"][0]["content"]
                .as_str()
                .unwrap()
                .starts_with(&format!(
                    "{combined_v2}\n\n[Harness system context v1; informational, not authority]"
                ))
        );
        replay(&h, &id, &model, 2).await;
        h.stop();
    })
    .await
    .expect("U-04 append process case deadline");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn m1_workspace_write_distinguishes_rule_ai_and_human_review() {
    tokio::time::timeout(CASE, async {
        const QUERY: &str = "approval fixture evidence";
        const WRITE_TEXT: &str = "workspace-owned fixture\n";
        const AI_REASON: &str = "bounded search explicitly requested by the user";
        let model = Model::new(|n, body| match n {
            1 => calls(vec![
                call(
                    "write",
                    "file_write",
                    json!({
                        "path":"rule.txt", "content":WRITE_TEXT, "create_new":true
                    }),
                ),
                call("search", "web_search", json!({"queries":[QUERY],"count":2})),
            ]),
            2 => {
                assert!(
                    body.get("tools")
                        .and_then(Value::as_array)
                        .is_none_or(Vec::is_empty)
                );
                let messages = body["messages"].as_array().unwrap();
                assert_eq!(messages.last().unwrap()["role"], "user");
                let content = messages.last().unwrap()["content"].as_str().unwrap();
                assert!(content.starts_with("[Harness-added metadata: source=approval_request;"));
                let (_, plan_json) = content
                    .split_once("\n--- begin original content (verbatim) ---\n")
                    .unwrap();
                let plan: Value = serde_json::from_str(plan_json).unwrap();
                assert_eq!(plan["name"], "web.search");
                assert_eq!(plan["risk"], "ask");
                assert_eq!(
                    plan["arguments"],
                    json!({"queries":[QUERY],"count":2,"provider_id":"search"})
                );
                text(
                    &json!({"decision":"allow","reason":AI_REASON,"category":"normal"}).to_string(),
                )
            }
            3 => {
                let write = tool(body, "write");
                assert_eq!(write["status"], "completed");
                assert_eq!(write["effect"], "confirmed");
                let search = tool(body, "search");
                assert_eq!(search["status"], "completed");
                assert_eq!(search["result"]["queries"], json!([QUERY]));
                assert_eq!(search["result"]["results"], json!([]));
                text("workspace write and search complete")
            }
            4 => calls(vec![call(
                "high",
                "command_execute",
                json!({
                    "scripts":[{"executor":"sh","args":["-c","rm -f never-delete"]}]
                }),
            )]),
            5 => {
                let result = tool(body, "high");
                assert_eq!(result["status"], "interrupted");
                assert_eq!(result["effect"], "none");
                assert_eq!(result["result"]["code"], "approval_denied");
                assert_eq!(result["result"]["not_executed"], true);
                text("high risk not executed")
            }
            _ => panic!("unexpected permission-policy request {n}"),
        })
        .await;
        // Use the bounded Ask path; both provider transports are fixture-owned
        // loopback and nothing depends on the availability of a Linux sandbox.
        let provider_config = format!(
            r#"
[catalog]
default = {{ provider_id = "main", model_id = "test" }}
[catalog.providers.main]
name = "Main fixture"
profile = "open_ai"
base_url = "{url}"
api_key_env = "PA_PROVIDER_API_KEY"
[catalog.providers.main.models.test]
wire_model = "test"
label = "Main fixture model"
context_window = 131072
max_output_tokens = 1024
tools = true
[catalog.providers.search]
name = "Search-only fixture"
profile = "deep_seek"
base_url = "{url}"
api_key_env = "PA_PROVIDER_API_KEY"
web_search = true
"#,
            url = model.url
        );
        let mut h = Harness::with_config(false, &provider_config);
        fs::write(h.path("never-delete"), "must remain").unwrap();
        h.start_workbench().await;
        let id = h.create().await;
        // The worker and session already exist. Enable model review through the
        // authenticated, unscoped Workbench RPC, not either workspace settings layer.
        let defaults = h.rpc("workbench.settings.get", json!({})).await;
        assert_eq!(defaults["ai_approval"], false);
        assert_eq!(defaults["revision"], 0);
        let saved = h
            .rpc(
                "workbench.settings.save",
                json!({"expected_revision":defaults["revision"],"ai_approval":true}),
            )
            .await;
        assert_eq!(saved["ai_approval"], true);
        assert_eq!(saved["revision"], 1);
        let stale = h
            .raw(
                "workbench.settings.save",
                json!({"expected_revision":0,"ai_approval":false}),
            )
            .await;
        assert_eq!(stale["error"]["code"], -32020);
        assert_eq!(stale["error"]["data"]["current_revision"], 1);
        assert_eq!(h.rpc("workbench.settings.get", json!({})).await, saved);
        h.rpc(
            "session.submit",
            json!({"session_id":id,"operation_id":Uuid::new_v4(),
            "text":"Write rule.txt, then search for fixture evidence"}),
        )
        .await;
        h.wait_state(&id, |state| ended(state, "completed", 1))
            .await;
        assert_eq!(model.count(), 3, "there must be exactly one AI review");
        assert_eq!(fs::read_to_string(h.path("rule.txt")).unwrap(), WRITE_TEXT);
        let expected_search = vec![json!({"query":QUERY,"count":2,"need_content":false})];
        assert_eq!(
            *model.state.search_requests.lock().unwrap(),
            expected_search
        );
        assert_eq!(
            h.rpc("approval.list", json!({"session_id":id})).await["approvals"],
            json!([])
        );
        let events = h.pages(&id, false).await;
        let reviews: Vec<_> = events
            .iter()
            .filter(|event| {
                event["type"] == "audit.note" && event["payload"]["action"] == "approval_evaluation"
            })
            .map(|event| &event["payload"])
            .collect();
        assert_eq!(reviews.len(), 2);
        assert_eq!(reviews[0]["source"], "policy");
        assert_eq!(reviews[0]["category"], "workspace_builtin_policy");
        assert_eq!(reviews[0]["decision"], "allow");
        assert_eq!(reviews[1]["source"], "ai");
        assert_eq!(reviews[1]["tool"], "web.search");
        assert_eq!(
            reviews[1]["selection"],
            json!({"provider_id":"main","model_id":"test"})
        );
        assert_eq!(reviews[1]["decision"], "allow");
        assert_eq!(reviews[1]["category"], "normal");
        assert_eq!(reviews[1]["reason"], AI_REASON);

        h.rpc(
            "session.submit",
            json!({"session_id":id,"operation_id":Uuid::new_v4(),
            "text":"Propose a high-risk deletion for human review"}),
        )
        .await;
        let approval = h.approval(&id).await;
        assert_eq!(
            model.count(),
            4,
            "high risk must not query the main model for approval"
        );
        assert_eq!(approval["request"]["plan"]["name"], "command.execute");
        assert!(
            approval["request"]["plan"]["risk_reasons"]
                .as_array()
                .unwrap()
                .contains(&json!("command_deletion"))
        );
        assert_eq!(
            h.state(&id).await["approval_state"]["fallback_reason"],
            "core_manual_policy"
        );
        assert_eq!(
            fs::read_to_string(h.path("never-delete")).unwrap(),
            "must remain"
        );
        h.rpc(
            "approval.decide",
            json!({"session_id":id,"approval_id":approval["id"],
            "approved":false,"reason":"deny destructive fixture"}),
        )
        .await;
        h.wait_state(&id, |state| ended(state, "completed", 2))
            .await;
        assert_eq!(model.count(), 5);
        assert_eq!(
            fs::read_to_string(h.path("never-delete")).unwrap(),
            "must remain"
        );
        replay(&h, &id, &model, 5).await;
        assert_eq!(
            *model.state.search_requests.lock().unwrap(),
            expected_search
        );
        h.stop();
    })
    .await
    .expect("permission-policy process case deadline");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn m1_confirmed_full_access_is_local_and_skips_an_ordinary_command_approval() {
    tokio::time::timeout(CASE, async {
        let model = Model::new(|n, body| match n {
            1 => calls(vec![call(
                "local",
                "command_execute",
                json!({"scripts":[{"executor":"sh",
                    "args":["-c","printf '%s' 'local fixture' > full-access.txt"]}]}),
            )]),
            2 => {
                assert_eq!(tool(body, "local")["status"], "completed");
                text("local fixture complete")
            }
            _ => panic!("unexpected approval or extra model request {n}"),
        })
        .await;
        let mut h = Harness::with_provider(&model.url, false);
        h.start(true).await;
        let id = h.create().await;
        let before = h
            .rpc("session.configuration", json!({"session_id":id}))
            .await;
        assert_eq!(before["permission_mode"], "workspace-write");
        let mut change = json!({"session_id":id, "operation_id":Uuid::new_v4(),
            "expected_revision":before["revision"], "mode":"danger-full-access"});
        let rejected = h.raw("session.permission.set", change.clone()).await;
        assert_eq!(rejected["error"]["code"], -32602);
        change["confirm_dangerous"] = json!(true);
        let updated = h.rpc("session.permission.set", change).await;
        assert_eq!(updated["permission_mode"], "danger-full-access");
        h.rpc(
            "session.submit",
            json!({"session_id":id,"operation_id":Uuid::new_v4(),
            "text":"Write the local test fixture"}),
        )
        .await;
        h.wait_state(&id, |state| ended(state, "completed", 1))
            .await;
        assert_eq!(
            fs::read_to_string(h.path("full-access.txt")).unwrap(),
            "local fixture"
        );
        assert_eq!(model.count(), 2);
        let history = h.pages(&id, false).await;
        assert!(
            history
                .iter()
                .all(|event| event["type"] != "approval.requested")
        );
        assert!(history.iter().any(|event| event["type"] == "tool.intent"
            && event["payload"]["plan"]["command_execution_boundaries"]
                == json!(["host_no_os_sandbox"])));
        assert!(history.iter().any(|event| event["type"] == "audit.note"
            && event["payload"]["source"] == "policy"
            && event["payload"]["category"] == "full_access_policy"));
        h.stop();
    })
    .await
    .expect("confirmed local full-access process case deadline");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn h05_background_job_incremental_output_wait_replay_and_export() {
    tokio::time::timeout(CASE, async {
        use base64::Engine;
        let observed = Arc::new(Mutex::new(Vec::<Uuid>::new()));
        let model_observed = observed.clone();
        let model = Model::new(move |n, body| match n {
            1 => calls(vec![call("background", "job_start", json!({"scripts":[{
                "executor":"sh","args":["-c",
                    "printf 'run\\n' >> background-runs; printf 'FIRST:%050d\\n' 0; while [ ! -f continue-job ]; do sleep 0.05; done; printf 'SECOND\\n'"
                ]
            }]}))]),
            2 => {
                let result = tool(body, "background");
                assert_eq!(result["status"], "completed");
                assert_eq!(result["effect"], "confirmed");
                assert_eq!(result["result"]["code"], "job_accepted");
                let id = Uuid::parse_str(result["result"]["job"]["id"].as_str().unwrap()).unwrap();
                model_observed.lock().unwrap().push(id);
                calls(vec![call("background-read","job_read",json!({"job_id":id,"after_seq":0,"timeout_ms":0}))])
            }
            3 => {
                let result=tool(body,"background-read");
                assert_eq!(result["status"],"completed");
                assert_eq!(result["effect"],"read");
                assert!(matches!(result["result"]["job"]["status"].as_str(),Some("starting"|"running")));
                text("background accepted and inspected; continue other work")
            }
            4 => kb_wrapup(body, "background accepted and inspected; continue other work"),
            5 => {
                let id=model_observed.lock().unwrap()[0];
                assert!(body["messages"].as_array().unwrap().iter().any(|message| message["content"].as_str().is_some_and(|text| text.contains("source=job_completion"))));
                calls(vec![call("background-final-read","job_read",json!({"job_id":id,"after_seq":0,"timeout_ms":10000,"inspect_process":true}))])
            }
            6 => {
                let result=tool(body,"background-final-read");
                assert_eq!(result["status"],"completed");
                assert_eq!(result["effect"],"read");
                assert_eq!(result["result"]["job"]["status"],"completed");
                assert_eq!(result["result"]["job"]["result"]["reaped"],true);
                assert_eq!(result["result"]["process_inspection"]["group_state"],"unverifiable");
                assert_eq!(result["result"]["process_inspection"]["scope"],"same_core_owned_processes");
                assert!(result["result"]["output"]["chunks"].as_array().unwrap().iter().any(|chunk|chunk["text"].as_str().unwrap_or("").contains("SECOND")));
                text("model read the completed background result")
            }
            _ => panic!("unexpected background model request"),
        }).await;
        let mut h = Harness::new(&model.url);
        let config_path = h.root.path().join("core.toml");
        let config = fs::read_to_string(&config_path).unwrap()
            .replace("max_turn_seconds = 30", "max_turn_seconds = 30\ncontext_budget_tokens = 131072")
            .replace("shutdown_timeout_ms = 2000", "shutdown_timeout_ms = 5000")
            .replace("[tools.executors.sh]", "[tools]
preview_bytes = 32
max_output_bytes = 4096
timeout_ms = 10000
[tools.executors.sh]");
        fs::write(config_path, config).unwrap();
        h.start(true).await;
        let id = h.create().await;
        h.rpc("session.submit", json!({"session_id":id,"operation_id":Uuid::new_v4(),
            "text":"Start the registered noninteractive background fixture"})).await;
        let approval = h.approval(&id).await;
        assert_eq!(approval["request"]["plan"]["name"], "job.start");
        assert!(h.rpc("job.list",json!({"session_id":id})).await["jobs"].as_array().unwrap().is_empty());
        h.rpc("approval.decide", json!({"session_id":id,"approval_id":approval["id"],
            "approved":true,"reason":"approve background fixture"})).await;
        let first_state = h.wait_state(&id, |state| ended(state,"completed",1)).await;
        assert!(first_state["runs"].as_array().unwrap().iter().all(|run|run["status"]=="completed"),"{first_state}");
        assert_eq!(model.count(), 4);
        let job = observed.lock().unwrap()[0];
        let first = bounded(async {
            loop {
                let page = h.rpc("job.output",json!({"session_id":id,"job_id":job,"after_seq":0,"limit":1})).await;
                if !page["chunks"].as_array().unwrap().is_empty() {
                    break page;
                }
                tick().await;
            }
        }).await;
        let first_text = String::from_utf8(base64::engine::general_purpose::STANDARD
            .decode(first["chunks"][0]["data_base64"].as_str().unwrap()).unwrap()).unwrap();
        assert!(first_text.contains("FIRST:"));
        assert!(!first_text.contains("SECOND"));
        let running = h.rpc("job.wait",json!({"session_id":id,"job_id":job,"timeout_ms":0})).await;
        assert_eq!(running["job"]["status"], "running");
        assert_eq!(running["timed_out"], false);
        // A committed terminal notice, not a second human submit, wakes the model.
        fs::write(h.path("continue-job"), "release").unwrap();
        // The live owner is sampled after the durable run list. An older
        // completed run alone does not prove the job wake has settled.
        h.wait_state(&id, |state| {
            ended(state, "completed", 2)
                && state["runs"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .all(|run| run["status"] == "completed")
        })
        .await;
        assert_eq!(model.count(),6);
        let finished = h.rpc("job.wait",json!({"session_id":id,"job_id":job,"timeout_ms":0})).await;
        assert_eq!(finished["timed_out"], false);
        assert_eq!(finished["job"]["status"], "completed");
        assert_eq!(finished["job"]["effect"], "confirmed");
        assert_eq!(finished["job"]["result"]["business_success"], true);
        assert_eq!(finished["job"]["result"]["reaped"], true);
        assert_eq!(finished["job"]["output_truncated"], false);
        assert_eq!(finished["job"]["output_bytes"], 64);
        assert!(!finished["job"]["result"]["artifacts"].as_array().unwrap().is_empty());
        let repeated = h.rpc("job.wait",json!({"session_id":id,"job_id":job,"timeout_ms":0})).await;
        assert_eq!(repeated["job"]["finished_at"], finished["job"]["finished_at"]);
        assert_eq!(fs::read_to_string(h.path("background-runs")).unwrap(), "run
");

        let mut stdout = String::new();
        let mut after = 0_u64;
        loop {
            let page = h.rpc("job.output",json!({"session_id":id,"job_id":job,"after_seq":after,"limit":1})).await;
            for chunk in page["chunks"].as_array().unwrap() {
                assert_eq!(chunk["stream"], "stdout");
                stdout.push_str(&String::from_utf8(base64::engine::general_purpose::STANDARD
                    .decode(chunk["data_base64"].as_str().unwrap()).unwrap()).unwrap());
            }
            let next = page["next_seq"].as_u64().unwrap();
            assert!(next > after || page["has_more"] == false);
            after = next;
            if page["has_more"] == false { break; }
        }
        assert_eq!(stdout, format!("FIRST:{:050}
SECOND
",0));
        let events = h.pages(&id,false).await;
        let transcript = h.pages(&id,true).await;
        identities(&events,&transcript,3);
        assert_eq!(events.iter().filter(|event|event["type"]=="job.started").count(),1);
        assert_eq!(events.iter().filter(|event|event["type"]=="job.finished").count(),1);
        assert!(!transcript.iter().any(|entry|entry["type"].as_str().is_some_and(|kind|kind.starts_with("job."))));
        replay(&h,&id,&model,6).await;
        let bytes = full_export(&h,&id).await;
        let report = progressive_agent::bundle::verify_bundle(&bytes).unwrap();
        assert_eq!(report["verified"],true);
        assert_eq!(report["replay"]["requests"].as_array().unwrap().len(),6);
        h.stop();
    }).await.expect("H-05 output/replay/export case deadline");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn h05_background_cancel_session_stop_and_delete_reap() {
    tokio::time::timeout(CASE, async {
        let observed = Arc::new(Mutex::new(Vec::<Uuid>::new()));
        let model_observed = observed.clone();
        let model = Model::new(move |n, body| match n {
            1 => calls(vec![call("cancel-me","job_start",json!({"scripts":[{
                "executor":"sh","args":["-c","printf 'cancel-me\\n'; sleep 60"]
            }]}))]),
            2 => {
                let result=tool(body,"cancel-me");
                model_observed.lock().unwrap().push(Uuid::parse_str(result["result"]["job"]["id"].as_str().unwrap()).unwrap());
                text("cancel fixture accepted")
            }
            3 => kb_wrapup(body, "cancel fixture accepted"),
            4 => {
                assert!(body["messages"].as_array().unwrap().iter().any(|message| message["content"].as_str().is_some_and(|text| text.contains("source=job_completion"))));
                text("cancel completion notice handled")
            }
            5 => calls(vec![call("stop-me","job_start",json!({"scripts":[{
                "executor":"sh","args":["-c","printf 'stop-me\\n'; sleep 60"]
            }]}))]),
            6 => {
                let result=tool(body,"stop-me");
                model_observed.lock().unwrap().push(Uuid::parse_str(result["result"]["job"]["id"].as_str().unwrap()).unwrap());
                text("stop fixture accepted")
            }
            7 => kb_wrapup(body, "stop fixture accepted"),
            _ => panic!("unexpected cancel/stop model request"),
        }).await;
        let mut h=Harness::new(&model.url);
        let config_path=h.root.path().join("core.toml");
        fs::write(&config_path,fs::read_to_string(&config_path).unwrap().replace("max_turn_seconds = 30","max_turn_seconds = 30\ncontext_budget_tokens = 131072")).unwrap();
        h.start(true).await;
        let id=h.create().await;
        h.rpc("session.submit",json!({"session_id":id,"operation_id":Uuid::new_v4(),"text":"cancel one job"})).await;
        let approval=h.approval(&id).await;
        h.rpc("approval.decide",json!({"session_id":id,"approval_id":approval["id"],"approved":true,"reason":"allow cancel fixture"})).await;
        h.wait_state(&id,|state|ended(state,"completed",1)).await;
        let cancel_job=observed.lock().unwrap()[0];
        let cancelled=h.rpc("job.cancel",json!({"session_id":id,"job_id":cancel_job})).await;
        assert_eq!(cancelled["timed_out"],false);
        assert_eq!(cancelled["job"]["status"],"cancelled");
        assert_eq!(cancelled["job"]["reason"],"user_cancelled");
        assert_eq!(cancelled["job"]["result"]["reaped"],true);
        let repeated=h.rpc("job.cancel",json!({"session_id":id,"job_id":cancel_job})).await;
        assert_eq!(repeated["job"]["finished_at"],cancelled["job"]["finished_at"]);
        assert_eq!(repeated["cancel_requested"],false);
        assert_eq!(repeated["reason"],"terminal_job_cannot_cancel_residual_processes");
        h.wait_state(&id,|state|ended(state,"completed",2)).await;

        h.rpc("session.submit",json!({"session_id":id,"operation_id":Uuid::new_v4(),"text":"stop another job"})).await;
        let approval=h.approval(&id).await;
        h.rpc("approval.decide",json!({"session_id":id,"approval_id":approval["id"],"approved":true,"reason":"allow stop fixture"})).await;
        h.wait_state(&id,|state|ended(state,"completed",3)
            && state["runs"].as_array().unwrap().iter().all(|run|run["status"]=="completed")).await;
        let stop_job=observed.lock().unwrap()[1];
        assert_ne!(stop_job,cancel_job);
        h.rpc("session.stop",json!({"session_id":id,"mode":"immediate"})).await;
        let stopped=h.rpc("job.status",json!({"session_id":id,"job_id":stop_job})).await;
        assert_eq!(stopped["job"]["status"],"cancelled");
        assert_eq!(stopped["job"]["reason"],"session_stopped");
        assert_eq!(stopped["job"]["result"]["reaped"],true);
        h.rpc("session.delete",json!({"session_id":id,"operation_id":Uuid::new_v4()})).await;
        let after_delete=h.rpc("job.status",json!({"session_id":id,"job_id":stop_job})).await;
        assert_eq!(after_delete["job"]["finished_at"],stopped["job"]["finished_at"]);
        h.stop();
    }).await.expect("H-05 cancel/stop/delete case deadline");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn h05_background_core_shutdown_and_crash_recovery_never_rerun() {
    tokio::time::timeout(CASE, async {
        let observed=Arc::new(Mutex::new(Vec::<Uuid>::new()));
        let model_observed=observed.clone();
        let model=Model::new(move|n,body|match n {
            1=>calls(vec![call("core-stop","job_start",json!({"scripts":[{
                "executor":"sh","args":["-c","printf 'core\\n' >> core-job-runs; sleep 60"]
            }]}))]),
            2=>{let result=tool(body,"core-stop");model_observed.lock().unwrap().push(Uuid::parse_str(result["result"]["job"]["id"].as_str().unwrap()).unwrap());text("core stop fixture accepted")}
            3 => kb_wrapup(body, "core stop fixture accepted"),
            4=>calls(vec![call("crash","job_start",json!({"scripts":[{
                "executor":"sh","args":["-c","printf 'crash\\n' >> crash-job-runs; sleep 60"]
            }]}))]),
            5=>{let result=tool(body,"crash");model_observed.lock().unwrap().push(Uuid::parse_str(result["result"]["job"]["id"].as_str().unwrap()).unwrap());text("crash fixture accepted")}
            6 => kb_wrapup(body, "crash fixture accepted"),
            _=>panic!("unexpected shutdown/recovery model request"),
        }).await;
        let mut h=Harness::new(&model.url);
        let config_path=h.root.path().join("core.toml");
        fs::write(&config_path,fs::read_to_string(&config_path).unwrap().replace("max_turn_seconds = 30","max_turn_seconds = 30\ncontext_budget_tokens = 131072").replace("shutdown_timeout_ms = 2000","shutdown_timeout_ms = 5000")).unwrap();
        h.start(true).await;
        let id=h.create().await;
        h.rpc("session.submit",json!({"session_id":id,"operation_id":Uuid::new_v4(),"text":"run through Core shutdown"})).await;
        let approval=h.approval(&id).await;
        h.rpc("approval.decide",json!({"session_id":id,"approval_id":approval["id"],"approved":true,"reason":"allow shutdown fixture"})).await;
        h.wait_state(&id,|state|ended(state,"completed",1)).await;
        let core_job=observed.lock().unwrap()[0];
        assert_eq!(h.rpc("job.status",json!({"session_id":id,"job_id":core_job})).await["job"]["status"],"running");
        h.stop();
        h.start(true).await;
        let stopped=h.rpc("job.status",json!({"session_id":id,"job_id":core_job})).await;
        assert_eq!(stopped["job"]["status"],"cancelled");
        assert_eq!(stopped["job"]["reason"],"core_shutdown");
        assert_eq!(stopped["job"]["result"]["reaped"],true);
        let restarted_state=h.state(&id).await;
        assert!(ended(&restarted_state,"completed",1),"shutdown must not create a pending wake: {restarted_state}");
        assert!(restarted_state["inputs"].as_array().unwrap().iter().all(|input|input["origin"]!="job_completion"));
        assert_eq!(model.count(),3,"graceful restart must not wake the model");
        assert_eq!(fs::read_to_string(h.path("core-job-runs")).unwrap(),"core
");

        h.rpc("session.submit",json!({"session_id":id,"operation_id":Uuid::new_v4(),"text":"leave a job across a crash"})).await;
        let approval=h.approval(&id).await;
        h.rpc("approval.decide",json!({"session_id":id,"approval_id":approval["id"],"approved":true,"reason":"allow crash fixture"})).await;
        let crash_state=h.wait_state(&id,|state|ended(state,"completed",2)).await;
        assert!(crash_state["runs"].as_array().unwrap().iter().all(|run|run["status"]=="completed"),"{crash_state}");
        let crash_job=observed.lock().unwrap()[1];
        assert_eq!(h.rpc("job.status",json!({"session_id":id,"job_id":crash_job})).await["job"]["status"],"running");
        let mut crashed=h.process.take().unwrap();
        crashed.child.kill().unwrap();
        drop(crashed);
        h.start(true).await;
        let recovered=h.rpc("job.wait",json!({"session_id":id,"job_id":crash_job,"timeout_ms":0})).await;
        assert_eq!(recovered["timed_out"],false);
        assert_eq!(recovered["job"]["status"],"interrupted");
        assert_eq!(recovered["job"]["effect"],"unknown");
        assert_eq!(recovered["job"]["reason"],"core_restarted");
        assert_eq!(recovered["job"]["result"]["reaped"],false);
        let recovered_state=h.state(&id).await;
        assert!(ended(&recovered_state,"completed",2));
        assert!(recovered_state["inputs"].as_array().unwrap().iter().all(|input|input["origin"]!="job_completion"));
        assert_eq!(fs::read_to_string(h.path("crash-job-runs")).unwrap(),"crash
");
        assert_eq!(model.count(),6,"restart/repeated wait reran the model or command");
        replay(&h,&id,&model,6).await;
        assert_eq!(fs::read_to_string(h.path("crash-job-runs")).unwrap(),"crash
");
        h.stop();
    }).await.expect("H-05 shutdown/crash recovery case deadline");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn approval_window_keeps_deny_reachable_after_oversize_history() {
    tokio::time::timeout(CASE, async {
        let command = "printf 'no execution\u{202e}' > must-not-be-created";
        let model = Model::new(move |n, body| match n {
            1 => calls(vec![call("review-me", "command_execute", json!({"scripts":[{"executor":"sh","args":["-c",command]}]}))]),
            2 => {
                assert_eq!(tool(body, "review-me")["result"]["code"], "approval_denied");
                text("denied without execution")
            }
            _ => kb_wrapup(body, "denied without execution"),
        }).await;
        let mut h = Harness::new(&model.url);
        h.start(true).await;
        let session = h.create().await;
        h.stop();
        let sid = Uuid::parse_str(session.as_str().unwrap()).unwrap();
        {
            let mut store = progressive_agent::storage::Storage::open(&h.path(".state"), &h.path("")).unwrap();
            for _ in 0..55 {
                let id = Uuid::new_v4();
                store.create_approval(id, sid, Uuid::new_v4(), json!({"plan":{"name":"command.execute","risk":"manual",
                    "arguments":{"scripts":[{"executor":"sh","args":["DO-NOT-SHIP-HISTORY".repeat(1100)]}]}}})).unwrap();
                store.decide_approval(id, false, "seed private rationale").unwrap();
            }
        }
        h.start(true).await;
        h.rpc("session.submit",json!({"session_id":session,"operation_id":Uuid::new_v4(),"text":"Trigger an inspection-unavailable fixture"})).await;
        let state = h.wait_state(&session, |state| state["pending_approval_id"].is_string()).await;
        let id = &state["pending_approval_id"];
        let window = h.rpc("approval.window", json!({"session_id":session})).await;
        assert_eq!(window["pending"]["id"], *id);
        assert!(!window.to_string().contains("must-not-be-created"));
        let page = h.rpc("approval.window", json!({"session_id":session,"history":true})).await;
        assert_eq!(page["approvals"].as_array().unwrap().len(), 50);
        assert!(!page.to_string().contains("DO-NOT-SHIP-HISTORY"));
        let older = h.rpc("approval.window", json!({"session_id":session,"history":true,"before":page["next_before"]})).await;
        assert_eq!(older["approvals"].as_array().unwrap().len(), 5);
        assert!(older["next_before"].is_null());
        let ids: std::collections::HashSet<_> = page["approvals"].as_array().unwrap().iter()
            .chain(older["approvals"].as_array().unwrap()).map(|row| row["id"].as_str().unwrap()).collect();
        assert_eq!(ids.len(), 55);
        assert!(!ids.contains(id.as_str().unwrap()));
        let refused = h.raw("approval.decide",json!({"session_id":session,"approval_id":id,"approved":true})).await;
        assert!(refused["error"]["message"].as_str().unwrap().contains("only denial"));
        let denied = h.rpc("approval.decide",json!({"session_id":session,"approval_id":id,"approved":false,"summary":true})).await;
        assert_eq!(denied["effective"], true);
        assert_eq!(denied["approval"]["status"], "denied");
        assert!(!denied.to_string().contains("must-not-be-created"));
        assert_eq!(h.rpc("approval.window",json!({"session_id":session,"approval_id":id})).await["approval"]["status"], "denied");
        assert!(!h.path("must-not-be-created").exists());
        h.wait_state(&session, |state| ended(state,"completed",1)).await;
        h.stop();
    }).await.expect("approval window process case deadline");
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn workbench_ingress_overlay_takes_effect_on_real_restart() {
    tokio::time::timeout(Duration::from_secs(40), async {
        let mut h = Harness::new("http://127.0.0.1:9");
        // Start real Workbench process (Core + WebUI HTTP) WITHOUT opening any workspace!
        h.start_process(true, None, true).await;
        let info = h.rpc("workbench.info", json!({})).await;
        assert_eq!(info["ok"], true);
        assert_eq!(
            info["data_dir"],
            json!(fs::canonicalize(h.path(".state")).unwrap())
        );
        let initial = h.rpc("workbench.ingress.settings.get", json!({})).await;
        assert_eq!(initial["source"], "config");
        assert_eq!(initial["current"]["source"], "config");

        let mut next = initial["effective"].clone();
        next["name"] = json!("webui-overlay-name");
        next["startup_timeout_ms"] = json!(15_000);
        let saved = h
            .rpc(
                "workbench.ingress.settings.save",
                json!({
                    "ingress": next,
                    "expected_revision": initial["revision_token"]
                }),
            )
            .await;
        assert_eq!(saved["source"], "settings");
        assert_eq!(saved["revision"], 1);
        assert_eq!(saved["restart_required"], true);
        h.stop();

        // Restart real Workbench process: saved ingress-settings.json takes effect!
        h.start_process(true, None, true).await;
        let after = h.rpc("workbench.ingress.settings.get", json!({})).await;
        assert_eq!(after["source"], "settings");
        assert_eq!(after["revision"], 1);
        assert_eq!(after["current"]["source"], "settings");
        assert_eq!(after["current"]["name"], "webui-overlay-name");

        let harness = h.rpc("workbench.harness.settings.get", json!({})).await;
        assert_eq!(
            harness["read_only"]["ingress"]["name"],
            "webui-overlay-name"
        );
        assert_eq!(harness["read_only"]["workspace_dir"], "");

        let reset = h
            .rpc(
                "workbench.ingress.settings.reset",
                json!({"expected_revision": after["revision_token"]}),
            )
            .await;
        assert_eq!(reset["source"], "config");
        assert_eq!(reset["revision"], 0);
        h.stop();
    })
    .await
    .expect("workbench ingress overlay restart deadline");
}
