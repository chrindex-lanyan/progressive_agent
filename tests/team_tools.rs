#![cfg(target_os = "linux")]
//! End-to-end acceptance coverage for the opt-in team member tool loop. These
//! tests use the real Core RPC path, loopback Chat Completions/Responses/Anthropic
//! Messages mocks, and direct read-only SQLite inspection of the durable
//! evidence. They do not modify storage through the inspection connection.

use axum::{
    Json, Router,
    extract::State,
    http::header,
    response::{IntoResponse, Response},
    routing::post,
};
use progressive_agent::core::Core;
use progressive_agent::journal::ModelSelection;
use progressive_agent::prompts::PromptSettings;
use progressive_agent::providers::catalog::{ModelDefinition, ProviderCatalog, ProviderDefinition};
use progressive_agent::providers::chat::Profile;
use progressive_agent::runtime::RuntimeSettings;
use progressive_agent::storage::Storage;
use progressive_agent::tools::{ExecutorSpec, ToolHost, ToolSettings};
use progressive_agent::wire::{self, RpcError};
use rusqlite::{Connection, OpenFlags};
#[path = "support/live_tool.rs"]
mod live_tool;
use live_tool::tool_arguments;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, VecDeque};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use uuid::Uuid;

const KEY: &str = "fake-team-tools-key";

#[tokio::test]
async fn cumulative_budget_is_shared_by_tool_and_plain_member_rpc_and_resume() {
    let mut settings = RuntimeSettings::default();
    settings.cumulative.max_requests = Some(3);
    let f = fixture_with(settings).await;
    f.start_team().await;
    let session = f.session().await;
    let member = f.member(session, "budget worker", "tools", "").await;
    f.mock.push(calls_message(vec![call(
        "read-budget",
        "file_read",
        json!({"path":"note.txt"}),
    )]));
    f.mock.push(text_message("read done"));
    let first = f
        .call(
            "team.member.invoke",
            json!({"session_id":session,"member_id":member,"input":"read note","tools":true}),
        )
        .await
        .unwrap();
    assert_eq!(first["run"]["requests_used"], 2);
    f.mock.push(text_message("plain done"));
    f.call(
        "team.member.invoke",
        json!({"session_id":session,"member_id":member,"input":"one more"}),
    )
    .await
    .unwrap();
    assert_eq!(f.mock.count(), 3);
    let state = f
        .call("session.state", json!({"session_id":session}))
        .await
        .unwrap();
    assert_eq!(state["usage"]["cumulative"]["requests"], 3);
    assert_eq!(state["usage"]["cumulative"]["by_purpose"]["member"], 3);
    assert_eq!(state["usage"]["cumulative"]["reported_tokens"], 6);
    assert!(
        f.call(
            "team.member.invoke",
            json!({"session_id":session,"member_id":member,"input":"over budget","tools":true})
        )
        .await
        .is_err()
    );
    f.call(
        "session.resume",
        json!({"session_id":session,"reset_budget":true}),
    )
    .await
    .unwrap();
    assert!(
        f.call(
            "team.member.invoke",
            json!({"session_id":session,"member_id":member,"input":"still over budget"})
        )
        .await
        .is_err()
    );
    assert_eq!(f.mock.count(), 3);
}
type RunEvidenceRow = (
    i64,
    i64,
    i64,
    i64,
    Option<String>,
    String,
    Option<String>,
    Option<String>,
);

#[derive(Clone)]
enum Reply {
    Chat(Value),
    ChatDelay(Value, Duration),
    /// Records the request, then blocks until the test releases it. This pins a
    /// real inter-step window without a timing guess.
    ChatGated(Value, Arc<tokio::sync::Semaphore>),
    WaitForSentMessage,
    Raw(Vec<u8>),
    Status(u16),
}

#[derive(Clone)]
struct MockState {
    requests: Arc<Mutex<Vec<Value>>>,
    replies: Arc<Mutex<VecDeque<Reply>>>,
    plain_replies: Arc<Mutex<VecDeque<Reply>>>,
}

struct Mock {
    url: String,
    state: MockState,
    task: tokio::task::JoinHandle<()>,
}

impl Mock {
    async fn new() -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let state = MockState {
            requests: Arc::new(Mutex::new(Vec::new())),
            replies: Arc::new(Mutex::new(VecDeque::new())),
            plain_replies: Arc::new(Mutex::new(VecDeque::new())),
        };
        let router = Router::new()
            .route("/chat/completions", post(mock_chat))
            .route("/responses", post(mock_responses))
            .route("/v1/messages", post(mock_anthropic))
            .with_state(state.clone());
        let task = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        Self { url, state, task }
    }

    fn push(&self, message: Value) {
        self.state
            .replies
            .lock()
            .unwrap()
            .push_back(Reply::Chat(message));
    }

    fn gate_plain_reply(&self, content: &str) -> Arc<tokio::sync::Semaphore> {
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        self.state
            .plain_replies
            .lock()
            .unwrap()
            .push_back(Reply::ChatGated(text_message(content), gate.clone()));
        gate
    }

    fn wait_for_sent_message(&self) {
        self.state
            .replies
            .lock()
            .unwrap()
            .push_back(Reply::WaitForSentMessage);
    }

    fn push_raw(&self, frame: Vec<u8>) {
        self.state
            .replies
            .lock()
            .unwrap()
            .push_back(Reply::Raw(frame));
    }

    fn push_delayed(&self, message: Value, delay: Duration) {
        self.state
            .replies
            .lock()
            .unwrap()
            .push_back(Reply::ChatDelay(message, delay));
    }

    /// Queue a reply that stays held open until the caller adds a permit, so a
    /// test can act while the member is between two steps.
    fn push_gated(&self, message: Value) -> Arc<tokio::sync::Semaphore> {
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        self.state
            .replies
            .lock()
            .unwrap()
            .push_back(Reply::ChatGated(message, gate.clone()));
        gate
    }

    fn push_status(&self, status: u16) {
        self.state
            .replies
            .lock()
            .unwrap()
            .push_back(Reply::Status(status));
    }

    fn count(&self) -> usize {
        self.state.requests.lock().unwrap().len()
    }

    fn request(&self, index: usize) -> Value {
        self.state.requests.lock().unwrap()[index].clone()
    }
}

impl Drop for Mock {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl MockState {
    fn take_reply(&self) -> Option<Reply> {
        self.replies.lock().unwrap().pop_front()
    }
}

fn raw_response(frame: Vec<u8>) -> Response {
    ([(header::CONTENT_TYPE, "text/event-stream")], frame).into_response()
}

fn status_response(status: u16) -> Response {
    (
        axum::http::StatusCode::from_u16(status).unwrap(),
        "mock provider error",
    )
        .into_response()
}

fn chat_frame(mut delta: Value) -> Response {
    let finish = if let Some(calls) = delta.get_mut("tool_calls").and_then(Value::as_array_mut) {
        for (index, call) in calls.iter_mut().enumerate() {
            call["index"] = json!(index);
        }
        "tool_calls"
    } else {
        "stop"
    };
    let event = json!({
        "id": "mock",
        "model": "team-tools-wire",
        "choices": [{"index":0,"delta":delta,"finish_reason":finish}],
        "usage": {"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}
    });
    raw_response(format!("data: {event}\n\ndata: [DONE]\n\n").into_bytes())
}

async fn mock_chat(State(state): State<MockState>, Json(body): Json<Value>) -> Response {
    let plain = if body["model"] == "team-plain-wire" {
        state.plain_replies.lock().unwrap().pop_front()
    } else {
        None
    };
    let reply = plain
        .or_else(|| state.take_reply())
        .unwrap_or_else(|| Reply::Chat(json!({"role":"assistant","content":"done"})));
    state.requests.lock().unwrap().push(body.clone());
    match reply {
        Reply::Chat(message) => chat_frame(message),
        Reply::ChatDelay(message, delay) => {
            tokio::time::sleep(delay).await;
            chat_frame(message)
        }
        Reply::ChatGated(message, gate) => {
            let _ = gate.acquire().await;
            chat_frame(message)
        }
        Reply::WaitForSentMessage => {
            let sent = chat_tool_result(&body, "send-first");
            chat_frame(calls_message(vec![call(
                "wait-next",
                "team_wait",
                json!({
                    "member_ids":[sent["result"]["member_id"]], "mode":"all", "timeout_ms":4000,
                }),
            )]))
        }
        Reply::Raw(frame) => raw_response(frame),
        Reply::Status(status) => status_response(status),
    }
}

async fn mock_responses(State(state): State<MockState>, Json(body): Json<Value>) -> Response {
    state.requests.lock().unwrap().push(body);
    match state.take_reply() {
        Some(Reply::Raw(frame)) => raw_response(frame),
        Some(Reply::Status(status)) => status_response(status),
        _ => status_response(500),
    }
}

async fn mock_anthropic(State(state): State<MockState>, Json(body): Json<Value>) -> Response {
    state.requests.lock().unwrap().push(body);
    match state.take_reply() {
        Some(Reply::Raw(frame)) => raw_response(frame),
        Some(Reply::Status(status)) => status_response(status),
        _ => status_response(500),
    }
}

fn text_message(content: &str) -> Value {
    json!({"role":"assistant","content":content})
}

fn call(id: &str, name: &str, arguments: Value) -> Value {
    json!({
        "id": id,
        "type": "function",
        "function": {"name": name, "arguments": tool_arguments(name, arguments)}
    })
}

fn calls_message(calls: Vec<Value>) -> Value {
    json!({"role":"assistant","content":null,"tool_calls":calls})
}

struct Fixture {
    _temp: tempfile::TempDir,
    core: Arc<Core>,
    owner: Uuid,
    client: Value,
    mock: Mock,
    data: PathBuf,
    workspace: PathBuf,
    settings: RuntimeSettings,
}

async fn fixture() -> Fixture {
    fixture_with(RuntimeSettings::default()).await
}

async fn fixture_with(settings: RuntimeSettings) -> Fixture {
    fixture_profile(Profile::OpenAi, settings).await
}

async fn fixture_with_large_context() -> Fixture {
    let settings = RuntimeSettings {
        context_budget_tokens: Some(1_000_000),
        ..RuntimeSettings::default()
    };
    fixture_profile_context(Profile::OpenAi, settings, 1_000_000).await
}

async fn fixture_profile(profile: Profile, settings: RuntimeSettings) -> Fixture {
    fixture_profile_context(profile, settings, 32768).await
}

async fn fixture_profile_context(
    profile: Profile,
    settings: RuntimeSettings,
    context_window: u32,
) -> Fixture {
    fixture_profile_effort(profile, settings, context_window, None).await
}

async fn fixture_profile_effort(
    profile: Profile,
    settings: RuntimeSettings,
    context_window: u32,
    effort: Option<&str>,
) -> Fixture {
    fixture_profile_options(profile, settings, context_window, effort, false).await
}

async fn fixture_profile_options(
    profile: Profile,
    settings: RuntimeSettings,
    context_window: u32,
    effort: Option<&str>,
    anthropic_allow_empty_signature: bool,
) -> Fixture {
    // host-script.sh must live outside the read-only runtime trees, including
    // HOME, even when the test runner puts TMPDIR there.
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    let data = temp.path().join("data");
    let workspace = temp.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    std::fs::write(workspace.join("note.txt"), "note-content").unwrap();
    let key_path = temp.path().join("provider.key");
    std::fs::write(&key_path, KEY).unwrap();
    std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o600)).unwrap();
    let mock = Mock::new().await;
    let base_url = if matches!(&profile, Profile::AnthropicMessages) {
        format!("{}/v1", mock.url)
    } else {
        mock.url.clone()
    };

    let mut provider = ProviderDefinition {
        name: "mock".into(),
        profile,
        base_url,
        api_key_env: String::new(),
        api_key_file: key_path.to_string_lossy().into_owned(),
        idle_timeout_ms: 2000,
        total_timeout_ms: 5000,
        ..ProviderDefinition::default()
    };
    let mut tools_model = ModelDefinition::default();
    tools_model.wire_model = "team-tools-wire".into();
    tools_model.max_output_tokens = 128;
    tools_model.context_window = context_window;
    tools_model.tools = true;
    provider.models.insert("tools".into(), tools_model);
    let mut plain_model = ModelDefinition::default();
    plain_model.wire_model = "team-plain-wire".into();
    plain_model.max_output_tokens = 128;
    plain_model.context_window = context_window;
    plain_model.tools = false;
    provider.models.insert("plain".into(), plain_model);
    if let Some(effort) = effort {
        for model in provider.models.values_mut() {
            model.thinking = true;
            model.anthropic_allow_empty_signature = anthropic_allow_empty_signature;
            model.thinking_levels = vec!["explicit".into()];
            model.default_thinking_level = Some("explicit".into());
            model.thinking_level_map.insert(
                "explicit".into(),
                progressive_agent::providers::catalog::ThinkingLevelMapping {
                    thinking: None,
                    reasoning_effort: Some(effort.into()),
                    anthropic_thinking: (profile == Profile::AnthropicMessages).then_some(
                        progressive_agent::providers::chat::AnthropicThinking::Adaptive {},
                    ),
                },
            );
        }
    }
    let catalog = ProviderCatalog {
        default: Some(ModelSelection {
            provider_id: "mock".into(),
            model_id: "tools".into(),
        }),
        providers: BTreeMap::from([("mock".into(), provider)]),
    };
    let store = Storage::open(&data, &workspace).unwrap();
    let mut tool_settings = ToolSettings::default();
    tool_settings.executors.insert(
        "bash".into(),
        ExecutorSpec {
            program: "/usr/bin/bash".into(),
            env_allowlist: Vec::new(),
        },
    );
    tool_settings.executors.insert(
        "printf".into(),
        ExecutorSpec {
            program: "/usr/bin/printf".into(),
            env_allowlist: Vec::new(),
        },
    );
    tool_settings.executors.insert(
        "python3".into(),
        ExecutorSpec {
            program: "/usr/bin/python3".into(),
            env_allowlist: Vec::new(),
        },
    );
    let host_script = temp.path().join("host-script.sh");
    std::fs::write(&host_script, "#!/bin/sh\necho host\n").unwrap();
    std::fs::set_permissions(&host_script, std::fs::Permissions::from_mode(0o755)).unwrap();
    tool_settings.executors.insert(
        "host_script".into(),
        ExecutorSpec {
            program: host_script,
            env_allowlist: Vec::new(),
        },
    );
    let tools = Arc::new(ToolHost::new(&workspace, tool_settings).unwrap());
    let core = Core::new(store, 8);
    core.configure_catalog_runtime(tools, catalog, PromptSettings::default(), settings.clone())
        .await
        .unwrap();
    core.initialized();
    let owner = Uuid::new_v4();
    let client = core
        .handle(owner, "client.open", json!({"key":"team-tools-acceptance"}))
        .await
        .unwrap()["client_ref"]
        .clone();
    Fixture {
        _temp: temp,
        core,
        owner,
        client,
        mock,
        data,
        workspace,
        settings,
    }
}

impl Fixture {
    async fn call(&self, method: &str, params: Value) -> Result<Value, RpcError> {
        let response = self
            .core
            .handle(
                self.owner,
                "rpc.dispatch",
                json!({
                    "client_ref": self.client,
                    "request": wire::request(1, method, params),
                }),
            )
            .await
            .unwrap();
        let response = &response["response"];
        if let Some(error) = response.get("error") {
            return Err(serde_json::from_value(error.clone()).unwrap());
        }
        Ok(response.get("result").cloned().unwrap_or(Value::Null))
    }

    async fn session(&self) -> Uuid {
        let created = self
            .call(
                "session.create",
                json!({"operation_id":Uuid::new_v4(),"title":"team tools acceptance"}),
            )
            .await
            .unwrap();
        serde_json::from_value(created["id"].clone()).unwrap()
    }

    async fn member(&self, session: Uuid, name: &str, model_id: &str, context: &str) -> Uuid {
        let selection = ModelSelection {
            provider_id: "mock".into(),
            model_id: model_id.into(),
        };
        let member = self
            .call(
                "team.member.create",
                json!({
                    "session_id": session,
                    "name": name,
                    "model_selection": selection,
                    "context": context,
                }),
            )
            .await
            .unwrap();
        serde_json::from_value(member["id"].clone()).unwrap()
    }

    fn enable_team_messages(&self, session: Uuid) {
        // Only the private operator ingress can toggle team mode.
        Connection::open(self.data.join("storage.sqlite3"))
            .unwrap()
            .execute(
                "INSERT INTO session_team_modes(session_id,enabled) VALUES (?1,1)",
                [session.to_string()],
            )
            .unwrap();
    }

    async fn start_team(&self) {
        self.core.recover_team_dispatches().await.unwrap();
        self.core.activate_services().unwrap();
        self.core.start_team_coordinator().await.unwrap();
        self.core.mark_initialized().unwrap();
        assert!(self.core.completion_read_ready());
        assert!(self.core.team_dispatch_ready());
    }

    async fn wait_count(&self, expected: usize) {
        for _ in 0..300 {
            if self.mock.count() >= expected {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!(
            "provider count did not reach {expected}: {}",
            self.mock.count()
        );
    }

    fn db(&self) -> Connection {
        Connection::open_with_flags(
            self.data.join("storage.sqlite3"),
            OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap()
    }

    fn run_evidence(&self, run_id: Uuid) -> Value {
        let conn = self.db();
        let (tools, steps, requests, tools_used, limits, status, error_kind, error_code):
            RunEvidenceRow = conn
            .query_row(
                "SELECT tools,steps_used,requests_used,tools_used,limits_json,status,
                        error_kind,error_code
                 FROM team_member_runs WHERE id=?1",
                [run_id.to_string()],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                        row.get(6)?,
                        row.get(7)?,
                    ))
                },
            )
            .unwrap();
        json!({
            "tools": tools,
            "steps": steps,
            "requests": requests,
            "tools_used": tools_used,
            "limits": limits,
            "status": status,
            "error_kind": error_kind,
            "error_code": error_code,
        })
    }

    fn steps(&self, run_id: Uuid) -> Vec<Value> {
        let conn = self.db();
        let mut stmt = conn
            .prepare(
                "SELECT step_index,request_json,request_sha256,model_selection_json,
                        tools_json,response_json,finish_reason,error_kind,error_code
                 FROM team_member_steps WHERE run_id=?1 ORDER BY step_index",
            )
            .unwrap();
        stmt.query_map([run_id.to_string()], |row| {
            Ok(json!({
                "index": row.get::<_, i64>(0)?,
                "request": row.get::<_, Option<String>>(1)?,
                "sha": row.get::<_, Option<String>>(2)?,
                "selection": row.get::<_, Option<String>>(3)?,
                "tools": row.get::<_, Option<String>>(4)?,
                "response": row.get::<_, Option<String>>(5)?,
                "finish": row.get::<_, Option<String>>(6)?,
                "error_kind": row.get::<_, Option<String>>(7)?,
                "error_code": row.get::<_, Option<String>>(8)?,
            }))
        })
        .unwrap()
        .map(|row| row.unwrap())
        .collect()
    }

    fn tool_rows(&self, run_id: Uuid) -> Vec<Value> {
        let conn = self.db();
        let mut stmt = conn
            .prepare(
                "SELECT tool_name,status,effect,result_json,format_error,
                        provider_tool_id,started_at,finished_at,arguments_raw,id
                 FROM team_member_tool_calls WHERE run_id=?1 ORDER BY rowid",
            )
            .unwrap();
        stmt.query_map([run_id.to_string()], |row| {
            Ok(json!({
                "name": row.get::<_, String>(0)?,
                "status": row.get::<_, String>(1)?,
                "effect": row.get::<_, Option<String>>(2)?,
                "result": row.get::<_, Option<String>>(3)?,
                "format_error": row.get::<_, i64>(4)?,
                "provider_tool_id": row.get::<_, Option<String>>(5)?,
                "started_at": row.get::<_, Option<String>>(6)?,
                "finished_at": row.get::<_, Option<String>>(7)?,
                "arguments": row.get::<_, Option<String>>(8)?,
                "id": row.get::<_, String>(9)?,
            }))
        })
        .unwrap()
        .map(|row| row.unwrap())
        .collect()
    }
}

fn expected_limits(settings: &RuntimeSettings) -> Value {
    serde_json::to_value(settings).unwrap()
}

fn sha256_hex(value: &str) -> String {
    format!("{:x}", Sha256::digest(value.as_bytes()))
}

fn error_run_id(error: &RpcError) -> Uuid {
    serde_json::from_value(
        error.data.as_ref().expect("error data with invocation id")["invocation_id"].clone(),
    )
    .unwrap()
}

const MEMBER_TOOLS: &[&str] = &[
    "file_read",
    "file_list",
    "file_glob",
    "file_search",
    "git_diff",
    "help",
    "file_write",
    "file_edit",
    "command_execute",
];

fn tool_names(value: &Value) -> Vec<String> {
    value
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["function"]["name"].as_str().unwrap().to_owned())
        .collect()
}

fn named_tool_names(value: &Value) -> Vec<String> {
    value
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap().to_owned())
        .collect()
}

async fn establish_direct_authority(fixture: &Fixture, session: Uuid) {
    fixture.mock.push(text_message("leader ready"));
    submit_initial_turn(fixture, session).await;
}

async fn submit_initial_turn(fixture: &Fixture, session: Uuid) {
    let before = fixture.mock.count();
    fixture
        .call(
            "session.submit",
            json!({
                "session_id":session,
                "operation_id":Uuid::new_v4(),
                "text":"Set up the workspace.",
            }),
        )
        .await
        .unwrap();
    fixture.wait_count(before + 1).await;
    for _ in 0..200 {
        let state = fixture
            .call("session.state", json!({"session_id":session}))
            .await
            .unwrap();
        if state["active_run_id"].is_null() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("leader turn did not finish");
}

#[tokio::test]
async fn manual_file_read_uses_two_requests_and_durable_evidence() {
    let fixture = fixture().await;
    fixture.start_team().await;
    let session = fixture.session().await;
    let member = fixture.member(session, "alpha", "tools", "alpha").await;
    fixture.mock.push(calls_message(vec![call(
        "read-1",
        "file_read",
        json!({"path":"note.txt"}),
    )]));
    fixture.mock.push(text_message("read done"));

    let invocation = fixture
        .call(
            "team.member.invoke",
            json!({
                "session_id": session,
                "member_id": member,
                "input": "read note.txt",
                "tools": true,
            }),
        )
        .await
        .unwrap();
    assert_eq!(invocation["content"], "read done");
    assert_eq!(invocation["mode"], "tool_loop");
    assert_eq!(invocation["tools"], true);
    assert_eq!(invocation["run"]["status"], "completed");
    assert_eq!(invocation["run"]["steps_used"], 2);
    assert_eq!(invocation["run"]["requests_used"], 2);
    assert_eq!(invocation["run"]["tools_used"], 1);
    assert_eq!(fixture.mock.count(), 2, "one request per step");

    let first = fixture.mock.request(0);
    assert_eq!(
        tool_names(&first["tools"]),
        MEMBER_TOOLS,
        "the member request exposes the fixed read/write/execute definitions"
    );
    assert!(
        first["messages"]
            .as_array()
            .unwrap()
            .iter()
            .all(|message| { message["role"] != "tool" })
    );
    let help = first["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["function"]["name"] == "help")
        .unwrap();
    let help_names = help["function"]["parameters"]["properties"]["names"]["items"]["enum"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect::<Vec<_>>();
    assert_eq!(help_names, MEMBER_TOOLS);
    assert!(help_names.contains(&"file_write"));
    assert!(help_names.contains(&"command_execute"));

    let second = fixture.mock.request(1);
    let tool_message = second["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|message| message["role"] == "tool")
        .expect("the second request carries the tool result");
    assert_eq!(tool_message["tool_call_id"], "read-1");
    assert!(
        tool_message["content"]
            .as_str()
            .unwrap()
            .contains("note-content")
    );

    let run_id: Uuid = serde_json::from_value(invocation["run"]["id"].clone()).unwrap();
    let evidence = fixture.run_evidence(run_id);
    assert_eq!(evidence["tools"], 1);
    assert_eq!(evidence["steps"], 2);
    assert_eq!(evidence["requests"], 2);
    assert_eq!(evidence["tools_used"], 1);
    assert_eq!(evidence["status"], "completed");
    let limits: Value = serde_json::from_str(evidence["limits"].as_str().unwrap()).unwrap();
    assert_eq!(limits, expected_limits(&fixture.settings));

    let steps = fixture.steps(run_id);
    assert_eq!(steps.len(), 2);
    for step in &steps {
        let request = step["request"].as_str().unwrap();
        assert_eq!(step["sha"].as_str().unwrap(), sha256_hex(request));
        let selection: Value = serde_json::from_str(step["selection"].as_str().unwrap()).unwrap();
        assert_eq!(selection["provider_id"], "mock");
        assert_eq!(selection["model_id"], "tools");
        let definitions =
            tool_names(&serde_json::from_str(step["tools"].as_str().unwrap()).unwrap());
        assert_eq!(definitions, MEMBER_TOOLS);
        assert!(!step["response"].is_null());
    }
    assert_eq!(steps[0]["finish"], "tool_calls");
    assert_eq!(steps[1]["finish"], "stop");

    let tools = fixture.tool_rows(run_id);
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0]["name"], "file.read");
    assert_eq!(tools[0]["status"], "result");
    assert!(matches!(tools[0]["effect"].as_str(), Some("none" | "read")));
    assert_eq!(tools[0]["provider_tool_id"], "read-1");
    assert!(tools[0]["arguments"].as_str().unwrap().contains("note.txt"));
    assert!(!tools[0]["started_at"].is_null());
    assert!(!tools[0]["finished_at"].is_null());
    let result: Value = serde_json::from_str(tools[0]["result"].as_str().unwrap()).unwrap();
    assert_eq!(result["status"], "completed");
    assert!(
        serde_json::to_string(&result)
            .unwrap()
            .contains("note-content")
    );

    let view = fixture
        .call("team.get", json!({"session_id":session}))
        .await
        .unwrap();
    let recent = &view["activity"]["recent_tools"];
    assert_eq!(recent.as_array().unwrap().len(), 1);
    assert_eq!(recent[0]["tool_name"], "file.read");
    assert_eq!(recent[0]["status"], "result");
    let rendered = serde_json::to_string(recent).unwrap();
    assert!(!rendered.contains("note-content"));
    for forbidden in [
        "arguments_raw",
        "result_json",
        "request_json",
        "response_json",
        "prompt",
        "output",
    ] {
        assert!(!rendered.contains(forbidden), "activity leaked {forbidden}");
    }
}

#[tokio::test]
async fn member_read_batch_preserves_call_order_and_write_boundaries() {
    let f = fixture().await;
    f.start_team().await;
    let session = f.session().await;
    let member = f.member(session, "reader", "tools", "").await;
    establish_direct_authority(&f, session).await;
    f.mock.push(calls_message(vec![
        call("first", "file_read", json!({"path":"note.txt"})),
        call("before", "file_read", json!({"path":"created.txt"})),
        call(
            "create",
            "file_write",
            json!({"path":"created.txt","content":"after-write","create_new":true}),
        ),
        call("after", "file_read", json!({"path":"created.txt"})),
        call("last", "file_list", json!({})),
    ]));
    f.mock.push(text_message("verified"));
    let invocation = f.call(
        "team.member.invoke",
        json!({"session_id":session, "member_id":member, "input":"read and create", "tools":true}),
    ).await.unwrap();
    assert_eq!(invocation["run"]["tools_used"], 5);
    let next = f.mock.request(2);
    let order = ["first", "before", "create", "after", "last"];
    assert_eq!(
        next["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|m| m["role"] == "tool")
            .map(|m| m["tool_call_id"].as_str().unwrap())
            .collect::<Vec<_>>(),
        order,
    );
    assert_eq!(chat_tool_result(&next, "before")["status"], "failed");
    assert_eq!(chat_tool_result(&next, "create")["effect"], "confirmed");
    assert!(
        chat_tool_result(&next, "after")
            .to_string()
            .contains("after-write")
    );

    let id: Uuid = serde_json::from_value(invocation["run"]["id"].clone()).unwrap();
    let rows = f.tool_rows(id);
    assert_eq!(rows.len(), order.len());
    for (row, provider_id) in rows.iter().zip(order) {
        assert_eq!(row["provider_tool_id"], provider_id);
        let evidence: Value = serde_json::from_str(row["result"].as_str().unwrap()).unwrap();
        assert_eq!(evidence, chat_tool_result(&next, provider_id));
    }
    // Check the durable intent boundaries, without relying on wall-clock speed.
    let db = f.db();
    let created = |id: &str| -> String {
        db.query_row(
            "SELECT created_at FROM team_member_tool_calls WHERE run_id=?1 AND provider_tool_id=?2",
            [invocation["run"]["id"].as_str().unwrap(), id],
            |row| row.get(0),
        )
        .unwrap()
    };
    assert!(created("before").as_str() <= rows[0]["started_at"].as_str().unwrap());
    assert!(created("create").as_str() >= rows[0]["finished_at"].as_str().unwrap());
    assert!(created("create").as_str() >= rows[1]["finished_at"].as_str().unwrap());
    assert!(created("after").as_str() >= rows[2]["finished_at"].as_str().unwrap());
    assert!(created("last").as_str() <= rows[3]["started_at"].as_str().unwrap());
}

#[tokio::test]
async fn member_timeout_returns_evidence_and_skips_the_rest_of_the_batch() {
    let f = fixture().await;
    f.start_team().await;
    let session = f.session().await;
    let member = f.member(session, "alpha", "tools", "").await;
    establish_direct_authority(&f, session).await;
    f.enable_team_messages(session);
    f.mock.push(calls_message(vec![
        call(
            "slow",
            "command_execute",
            json!({"scripts":[{"executor":"python3","args":["-c",
                "import time; open('partial.txt', 'a').write('once'); time.sleep(20)"
            ]}], "timeout_ms":1500}),
        ),
        call(
            "skip",
            "file_write",
            json!({"path":"second.txt","content":"should not run","create_new":true}),
        ),
    ]));
    f.mock.push(calls_message(vec![call(
        "check",
        "file_read",
        json!({"path":"partial.txt"}),
    )]));
    f.mock.push(text_message("verified partial output"));
    let invocation = f.call(
        "team.member.invoke",
        json!({"session_id":session, "member_id":member, "input":"run and inspect", "tools":true}),
    ).await.unwrap();
    assert_eq!(invocation["content"], "verified partial output");
    assert_eq!(invocation["run"]["tools_used"], 2);
    let next = f.mock.request(2);
    let slow = chat_tool_result(&next, "slow");
    assert!(slow.get("evidence_ref").is_none());
    assert_eq!(slow["effect"], "unknown");
    assert_eq!(slow["result"]["code"], "timeout");
    assert_eq!(slow["result"]["scripts"][0]["reaped"], true);
    assert!(slow["result"]["hint"].is_string());
    let skipped = chat_tool_result(&next, "skip");
    assert_eq!(skipped["result"]["code"], "previous_command_uncertain");
    assert_eq!(skipped["result"]["not_executed"], true);
    assert_eq!(
        std::fs::read_to_string(f.workspace.join("partial.txt")).unwrap(),
        "once"
    );
    assert!(!f.workspace.join("second.txt").exists());
    let tools = f.tool_rows(serde_json::from_value(invocation["run"]["id"].clone()).unwrap());
    assert_eq!(tools.len(), 3);
    assert_eq!(tools[0]["status"], "result");
    assert_eq!(tools[0]["effect"], "unknown");
    assert_eq!(tools[1]["status"], "interrupted");
    assert!(tools[1]["started_at"].is_null());
    assert_eq!(tools[2]["status"], "result");
    for (row, expected) in tools.iter().zip([slow, skipped]) {
        let stored: Value = serde_json::from_str(row["result"].as_str().unwrap()).unwrap();
        assert_eq!(stored, expected);
    }
}

#[tokio::test]
async fn member_large_command_keeps_exit_status_artifacts_and_confirmed_effects() {
    let f = fixture_with_large_context().await;
    f.start_team().await;
    let session = f.session().await;
    let member = f.member(session, "alpha", "tools", "").await;
    establish_direct_authority(&f, session).await;
    // Three NUL-filled previews exceed 1 MiB when JSON-escaped. Only the
    // first script exceeds the default 64 KiB preview and has an attachment.
    let scripts: Vec<_> = [70_000, 60_000, 60_000].into_iter().map(|n| {
        json!({"executor":"python3","args":["-c",format!("import sys; sys.stdout.buffer.write(bytes({n}))")]})
    }).collect();
    f.mock.push(calls_message(vec![
        call("large", "command_execute", json!({"scripts":scripts})),
        call("after", "file_read", json!({"path":"note.txt"})),
    ]));
    f.mock.push(text_message("inspected output"));
    let invocation = f.call(
        "team.member.invoke",
        json!({"session_id":session, "member_id":member, "input":"produce output", "tools":true}),
    ).await.unwrap();
    let request = f.mock.request(2);
    let large = chat_tool_result(&request, "large");
    assert_eq!(large["status"], "completed");
    assert_eq!(large["effect"], "confirmed");
    assert_eq!(large["result"]["business_success"], true);
    assert_eq!(large["result"]["output_complete"], false);
    assert!(large["result"]["hint"].is_string());
    assert_eq!(large["artifacts"].as_array().unwrap().len(), 1);
    let rows = large["result"]["scripts"].as_array().unwrap();
    assert_eq!(rows.len(), 3);
    assert!(
        rows.iter()
            .all(|row| row["exit_code"] == 0 && row["reaped"] == true)
    );
    assert_eq!(rows[0]["stdout"]["artifact"]["bytes"], 70_000);
    assert_eq!(rows[0]["stdout"]["complete"], true);
    assert_eq!(rows[1]["stdout_truncated"], true);
    assert_eq!(chat_tool_result(&request, "after")["status"], "completed");
    let tools = f.tool_rows(serde_json::from_value(invocation["run"]["id"].clone()).unwrap());
    assert_eq!(tools[0]["status"], "result");
    assert_eq!(tools[0]["effect"], "confirmed");
    assert!(tools[0]["result"].as_str().unwrap().len() <= 1024 * 1024);
}

#[tokio::test]
async fn member_can_use_its_own_read_version_for_a_later_edit() {
    let fixture = fixture().await;
    fixture.start_team().await;
    let session = fixture.session().await;
    let member = fixture.member(session, "alpha", "tools", "alpha").await;
    establish_direct_authority(&fixture, session).await;
    let target = fixture.workspace.join("implicit.txt");
    std::fs::write(&target, "v1").unwrap();
    fixture.mock.push(calls_message(vec![call(
        "read",
        "file_read",
        json!({"path":"implicit.txt"}),
    )]));
    fixture.mock.push(calls_message(vec![call(
        "edit",
        "file_edit",
        json!({"path":"implicit.txt","edits":[{"old":"v1","new":"v2"}]}),
    )]));
    fixture.mock.push(text_message("done"));
    fixture
        .call(
            "team.member.invoke",
            json!({"session_id":session,"member_id":member,"input":"edit","tools":true}),
        )
        .await
        .unwrap();
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "v2");
}

#[tokio::test]
async fn member_workspace_write_and_sandboxed_command_are_confirmed() {
    let fixture = fixture().await;
    fixture.start_team().await;
    let info = fixture.call("system.info", json!({})).await.unwrap();
    assert_eq!(
        info["team"]["member_mutation_tools"],
        json!(["file.write", "file.edit", "command.execute"])
    );
    assert_eq!(info["team"]["member_approval_policy"], "command_human");
    let session = fixture.session().await;
    let member = fixture.member(session, "alpha", "tools", "alpha").await;
    establish_direct_authority(&fixture, session).await;
    fixture.mock.push(calls_message(vec![
        call(
            "write-1",
            "file_write",
            json!({"path":"member.txt","content":"written","create_new":true}),
        ),
        call(
            "command-1",
            "command_execute",
            json!({"executor":"printf","args":["member-command"]}),
        ),
    ]));
    fixture.mock.push(text_message("mutations done"));

    let invocation = fixture
        .call(
            "team.member.invoke",
            json!({
                "session_id": session,
                "member_id": member,
                "input": "write and run",
                "tools": true,
            }),
        )
        .await
        .unwrap();
    assert_eq!(invocation["content"], "mutations done");
    assert_eq!(fixture.mock.count(), 3);
    assert_eq!(
        std::fs::read_to_string(fixture.workspace.join("member.txt")).unwrap(),
        "written"
    );
    let approvals: i64 = fixture
        .db()
        .query_row("SELECT count(*) FROM approvals", [], |row| row.get(0))
        .unwrap();
    assert_eq!(approvals, 0, "sandbox-authorized calls need no approval");

    let run_id: Uuid = serde_json::from_value(invocation["run"]["id"].clone()).unwrap();
    let tools = fixture.tool_rows(run_id);
    assert_eq!(tools.len(), 2);
    assert_eq!(tools[0]["name"], "file.write");
    assert_eq!(tools[0]["status"], "result");
    assert_eq!(tools[0]["effect"], "confirmed");
    assert_eq!(tools[1]["name"], "command.execute");
    assert_eq!(tools[1]["status"], "result");
    assert_eq!(tools[1]["effect"], "confirmed");
    for tool in &tools {
        let result: Value = serde_json::from_str(tool["result"].as_str().unwrap()).unwrap();
        assert_eq!(result["status"], "completed");
        assert_eq!(result["effect"], "confirmed");
    }
}

#[tokio::test]
async fn explicit_read_only_member_rejects_unoffered_calls_even_with_write_authority() {
    let f = fixture_with_large_context().await;
    f.start_team().await;
    let session = f.session().await;
    establish_direct_authority(&f, session).await;
    f.enable_team_messages(session);
    let member = f
        .call(
            "team.member.create",
            json!({
                "session_id":session, "name":"reviewer", "read_only":true,
                "model_selection":{"provider_id":"mock","model_id":"tools"}
            }),
        )
        .await
        .unwrap();
    assert_eq!(member["read_only"], true);
    let first = f.mock.count();
    f.mock.push(calls_message(vec![
        call("read", "file_read", json!({"path":"note.txt"})),
        call("write", "file_write", json!({"path":"forbidden.txt","content":"x","create_new":true})),
        call("edit", "file_edit", json!({"path":"note.txt","old_text":"note-content","new_text":"changed"})),
        call("exec", "command_execute", json!({"executor":"printf","args":["blocked"]})),
        call("host", "command_execute", json!({"executor":"sh","args":["-c","pwd"],"escalate":"host_once","justification":"Check location"})),
        call("hidden", "help", json!({"names":["command_execute"]})),
    ]));
    f.mock.push(text_message("review complete"));
    let result = f.call("team.member.invoke", json!({
        "session_id":session, "member_id":member["id"], "input":"Inspect note.txt", "tools":true,
    })).await.unwrap();
    assert_eq!(result["content"], "review complete");
    let request = f.mock.request(first);
    assert!(
        request["messages"][0]["content"]
            .as_str()
            .unwrap()
            .contains("read-only reviewer")
    );
    let offered = tool_names(&request["tools"]);
    assert!(offered.iter().any(|name| name == "file_read"));
    assert!(offered.iter().any(|name| name == "git_diff"));
    let send = request["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["function"]["name"] == "team_message")
        .unwrap();
    assert!(
        send["function"]["parameters"]["properties"]
            .get("evidence")
            .is_none()
    );
    for hidden in ["file_write", "file_edit", "command_execute"] {
        assert!(!request["tools"].to_string().contains(hidden));
    }
    let run = serde_json::from_value(result["run"]["id"].clone()).unwrap();
    let calls = f.tool_rows(run);
    assert_eq!(calls.len(), 6);
    assert_eq!(calls[0]["status"], "result");
    for call in &calls[1..] {
        assert_eq!(call["status"], "denied");
        let value: Value = serde_json::from_str(call["result"].as_str().unwrap()).unwrap();
        assert_eq!(value["result"]["code"], "member_tool_unsupported");
        assert_eq!(value["result"]["not_executed"], true);
    }
    assert!(!f.workspace.join("forbidden.txt").exists());
    assert_eq!(
        std::fs::read_to_string(f.workspace.join("note.txt")).unwrap(),
        "note-content"
    );
    let approvals: i64 = f
        .db()
        .query_row("SELECT count(*) FROM approvals", [], |row| row.get(0))
        .unwrap();
    assert_eq!(approvals, 0);
}

#[tokio::test]
async fn read_only_reviewer_reads_a_git_patch_without_a_command_or_approval() {
    let f = fixture_with_large_context().await;
    let init = std::process::Command::new("git")
        .current_dir(&f.workspace)
        .args(["init", "-q"])
        .output();
    if init
        .as_ref()
        .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
    {
        return;
    }
    assert!(init.unwrap().status.success());
    f.start_team().await;
    let session = f.session().await;
    let member = f
        .call(
            "team.member.create",
            json!({
                "session_id":session, "name":"reviewer", "read_only":true,
                "model_selection":{"provider_id":"mock","model_id":"tools"}
            }),
        )
        .await
        .unwrap();
    f.mock.push(calls_message(vec![
        call("schema", "help", json!({"names":["git_diff"]})),
        call("patch", "git_diff", json!({"path":"note.txt"})),
    ]));
    f.mock.push(text_message("reviewed"));
    let result = f.call("team.member.invoke", json!({
        "session_id":session, "member_id":member["id"], "input":"Review the patch", "tools":true,
    })).await.unwrap();
    let run = serde_json::from_value(result["run"]["id"].clone()).unwrap();
    let calls = f.tool_rows(run);
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0]["status"], "result");
    assert!(calls[0]["result"].as_str().unwrap().contains("git_diff"));
    assert_eq!(calls[1]["effect"], "read");
    assert!(
        calls[1]["result"]
            .as_str()
            .unwrap()
            .contains("+note-content")
    );
    assert!(!f.workspace.join(".git/index").exists());
    let count: i64 = f
        .db()
        .query_row("SELECT count(*) FROM approvals", [], |row| row.get(0))
        .unwrap();
    assert_eq!(count, 0);
}

#[tokio::test]
async fn read_only_member_mutations_are_silently_denied_without_approvals() {
    let fixture = fixture().await;
    fixture.start_team().await;
    let session = fixture.session().await;
    let member = fixture.member(session, "alpha", "tools", "alpha").await;
    // No direct user/operator batch was consumed, so the session permission
    // mode is read-only even though the stored default is workspace-write.
    fixture.mock.push(calls_message(vec![
        call(
            "write-1",
            "file_write",
            json!({"path":"escape.txt","content":"escaped","create_new":true}),
        ),
        call(
            "command-1",
            "command_execute",
            json!({"scripts":[{"executor":"printf","args":["should-not-run"]}]}),
        ),
    ]));
    fixture.mock.push(text_message("denied done"));

    let invocation = fixture
        .call(
            "team.member.invoke",
            json!({
                "session_id": session,
                "member_id": member,
                "input": "try writes",
                "tools": true,
            }),
        )
        .await
        .unwrap();
    assert_eq!(invocation["content"], "denied done");
    assert_eq!(fixture.mock.count(), 2);
    assert!(!fixture.workspace.join("escape.txt").exists());
    let approvals: i64 = fixture
        .db()
        .query_row("SELECT count(*) FROM approvals", [], |row| row.get(0))
        .unwrap();
    assert_eq!(approvals, 0, "silent denial never creates an approval row");

    let run_id: Uuid = serde_json::from_value(invocation["run"]["id"].clone()).unwrap();
    let tools = fixture.tool_rows(run_id);
    assert_eq!(tools.len(), 2);
    assert_eq!(tools[0]["name"], "file.write");
    assert_eq!(tools[1]["name"], "command.execute");
    for tool in &tools {
        assert_eq!(tool["status"], "denied");
        assert_eq!(tool["effect"], "none");
        assert_eq!(tool["format_error"], 0);
        let result: Value = serde_json::from_str(tool["result"].as_str().unwrap()).unwrap();
        assert_eq!(result["status"], "failed");
        assert_eq!(result["effect"], "none");
        assert_eq!(result["result"]["code"], "member_tool_requires_approval");
        assert_eq!(result["result"]["not_executed"], true);
    }
}

#[tokio::test]
async fn member_write_under_unseen_agents_scope_is_denied() {
    let fixture = fixture().await;
    fixture.start_team().await;
    let session = fixture.session().await;
    let member = fixture.member(session, "alpha", "tools", "alpha").await;
    establish_direct_authority(&fixture, session).await;
    std::fs::create_dir(fixture.workspace.join("sub")).unwrap();
    std::fs::write(
        fixture.workspace.join("sub/AGENTS.md"),
        "Use the subdirectory rules.\n",
    )
    .unwrap();
    fixture.mock.push(calls_message(vec![call(
        "write-1",
        "file_write",
        json!({"path":"sub/out.txt","content":"blocked","create_new":true}),
    )]));
    fixture.mock.push(text_message("blocked by scope rules"));

    let invocation = fixture
        .call(
            "team.member.invoke",
            json!({
                "session_id": session,
                "member_id": member,
                "input": "write under sub",
                "tools": true,
            }),
        )
        .await
        .unwrap();
    assert_eq!(invocation["content"], "blocked by scope rules");
    assert!(!fixture.workspace.join("sub/out.txt").exists());
    let run_id: Uuid = serde_json::from_value(invocation["run"]["id"].clone()).unwrap();
    let tools = fixture.tool_rows(run_id);
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0]["name"], "file.write");
    assert_eq!(tools[0]["status"], "denied");
    assert_eq!(tools[0]["effect"], "none");
    let result: Value = serde_json::from_str(tools[0]["result"].as_str().unwrap()).unwrap();
    assert_eq!(result["result"]["code"], "project_instructions_required");
    assert_eq!(result["result"]["retryable"], false);
    assert_eq!(result["result"]["retry_after"], "leader_takeover");
    assert!(
        result["result"]["message"]
            .as_str()
            .unwrap()
            .contains("leader to perform")
    );
    assert!(!result.to_string().contains("Use the subdirectory rules."));
    assert_eq!(result["result"]["not_executed"], true);
}

#[tokio::test]
async fn oversized_member_tool_arguments_are_a_bounded_denial() {
    let fixture = fixture_with_large_context().await;
    fixture.start_team().await;
    let session = fixture.session().await;
    let member = fixture.member(session, "alpha", "tools", "alpha").await;
    establish_direct_authority(&fixture, session).await;
    fixture.mock.push(calls_message(vec![call(
        "write-1",
        "file_write",
        json!({"path":"large.txt","content":"x".repeat(550 * 1024),"create_new":true}),
    )]));
    fixture.mock.push(text_message("too large"));

    let invocation = fixture
        .call(
            "team.member.invoke",
            json!({
                "session_id": session,
                "member_id": member,
                "input": "write a large file",
                "tools": true,
            }),
        )
        .await
        .unwrap();
    assert_eq!(invocation["content"], "too large");
    assert!(!fixture.workspace.join("large.txt").exists());
    let run_id: Uuid = serde_json::from_value(invocation["run"]["id"].clone()).unwrap();
    let tools = fixture.tool_rows(run_id);
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0]["name"], "file.write");
    assert_eq!(tools[0]["status"], "denied");
    assert_eq!(tools[0]["effect"], "none");
    let result: Value = serde_json::from_str(tools[0]["result"].as_str().unwrap()).unwrap();
    assert_eq!(result["result"]["code"], "member_tool_arguments_too_large");
}

#[tokio::test]
async fn member_host_command_waits_for_the_operator_even_without_a_leader_run() {
    for (name, approve, host_once) in [
        ("alpha", Some(false), false),
        ("beta", Some(true), false),
        ("gamma", None, false),
        ("new_rules", Some(true), false),
        ("once", Some(true), true),
        ("stop_once", None, true),
    ] {
        // A completed member may wake its leader. Keep each case's mock
        // replies and idle-leader assertion independent of that wakeup.
        let fixture = fixture().await;
        fixture.start_team().await;
        let session = fixture.session().await;
        establish_direct_authority(&fixture, session).await;
        let member = fixture.member(session, name, "tools", name).await;
        let mut args = json!({"scripts":[{"executor":"host_script","args":[]}]});
        if host_once {
            args["escalate"] = json!("host_once");
            args["justification"] = json!("Check the host fixture");
        }
        fixture.mock.push(calls_message(vec![call(
            "command-1",
            "command_execute",
            args,
        )]));
        if approve.is_some() {
            fixture.mock.push(text_message("done"));
        }
        let invocation = fixture.call(
            "team.member.invoke",
            json!({"session_id":session,"member_id":member,"input":"run host command","tools":true}),
        );
        let operator = async {
            let id = loop {
                let state = fixture
                    .call("session.state", json!({"session_id":session}))
                    .await
                    .unwrap();
                if state["pending_approval_id"].is_string() {
                    assert!(state["active_run_id"].is_null());
                    break state["pending_approval_id"].clone();
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            };
            let args = json!({"session_id":session,"approval_id":id});
            // Core::handle is a non-operator ingress. The operator-only
            // inspection is exercised in the sandbox runtime test.
            let approvals = fixture
                .call("approval.list", json!({"session_id":session}))
                .await
                .unwrap();
            let pending = approvals["approvals"]
                .as_array()
                .unwrap()
                .iter()
                .find(|a| a["id"] == id)
                .unwrap();
            assert_eq!(
                pending["request"]["plan"]["arguments"]["scripts"][0]["executor"],
                "host_script"
            );
            if host_once {
                assert_eq!(
                    pending["request"]["plan"]["command_escalation"]["scope"],
                    "host_once"
                );
            }
            let window = fixture
                .call("approval.window", json!({"session_id":session}))
                .await
                .unwrap();
            assert_eq!(window["pending"]["id"], id, "{window}");
            assert_eq!(window["pending"]["request"]["member_id"], json!(member));
            assert_eq!(window["pending"]["request"]["member_name"], name);
            if name == "new_rules" {
                std::fs::write(
                    fixture.workspace.join("AGENTS.md"),
                    "Review commands first.",
                )
                .unwrap();
            }
            if let Some(approved) = approve {
                let decision = fixture
                    .call(
                        "approval.decide",
                        json!({
                            "session_id":session,"approval_id":id,"approved":approved
                        }),
                    )
                    .await
                    .unwrap();
                assert_eq!(decision["effective"], true, "{decision}");
            } else {
                fixture
                    .call(
                        "team.member.stop",
                        json!({"session_id":session,"member_id":member}),
                    )
                    .await
                    .unwrap();
            }
            args
        };
        let (invocation, args) = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(invocation, operator)
        })
        .await
        .expect("member approval did not settle");
        let history = fixture.call("approval.window", args).await.unwrap();
        let state = fixture
            .call("session.state", json!({"session_id":session}))
            .await
            .unwrap();
        assert!(state["pending_approval_id"].is_null());
        let approved = approve == Some(true);
        assert_eq!(
            history["approval"]["status"],
            if approved { "approved" } else { "denied" }
        );
        if approve.is_some() {
            let invocation = invocation.unwrap();
            let run: Uuid = serde_json::from_value(invocation["run"]["id"].clone()).unwrap();
            let tools = fixture.tool_rows(run);
            assert_eq!(tools.len(), 1);
            let result: Value = serde_json::from_str(tools[0]["result"].as_str().unwrap()).unwrap();
            if name == "new_rules" {
                assert_eq!(
                    result["result"]["code"], "project_instructions_required",
                    "{result}"
                );
                assert_eq!(result["result"]["not_executed"], true);
            } else if approved {
                assert_eq!(result["result"]["business_success"], true, "{result}");
                if host_once {
                    assert_eq!(
                        result["result"]["scripts"][0]["execution_boundary"],
                        "host_no_os_sandbox"
                    );
                }
            } else {
                assert_eq!(result["result"]["code"], "approval_denied");
                assert_eq!(result["result"]["not_executed"], true);
            }
        }
    }
}

#[tokio::test]
async fn member_generic_help_is_a_bounded_index() {
    let fixture = fixture().await;
    fixture.start_team().await;
    let session = fixture.session().await;
    let member = fixture.member(session, "alpha", "tools", "alpha").await;
    fixture
        .mock
        .push(calls_message(vec![call("help-1", "help", json!({}))]));
    fixture.mock.push(text_message("indexed"));

    let invocation = fixture
        .call(
            "team.member.invoke",
            json!({
                "session_id": session,
                "member_id": member,
                "input": "help",
                "tools": true,
            }),
        )
        .await
        .unwrap();
    assert_eq!(invocation["content"], "indexed");

    let second = fixture.mock.request(1);
    let tools = second["tools"].as_array().unwrap();
    let command = tools
        .iter()
        .find(|tool| tool["function"]["name"] == "command_execute")
        .unwrap();
    let schema = command.to_string();
    assert!(!schema.contains("job_start") && !schema.contains("job_read"));
    let params = &command["function"]["parameters"]["properties"];
    // This member has not received a direct user turn in its session.
    assert!(params.get("escalate").is_none());
    assert!(params.get("justification").is_none());
    let help = tools
        .iter()
        .find(|tool| tool["function"]["name"] == "help")
        .unwrap();
    let names = tools
        .iter()
        .map(|t| &t["function"]["name"])
        .collect::<Vec<_>>();
    assert_eq!(
        help["function"]["parameters"]["properties"]["names"]["items"]["enum"],
        json!(names)
    );
    let help_message = second["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|message| message["role"] == "tool" && message["tool_call_id"] == "help-1")
        .unwrap();
    let help_result: Value =
        serde_json::from_str(help_message["content"].as_str().unwrap()).unwrap();
    assert_eq!(help_result["result"]["index"], true);
    let cards = help_result["result"]["tools"].as_array().unwrap();
    assert_eq!(
        cards
            .iter()
            .map(|card| card["name"].as_str().unwrap())
            .collect::<Vec<_>>(),
        MEMBER_TOOLS
    );
    assert!(cards.iter().all(|card| card.get("function").is_none()));
}

#[tokio::test]
async fn member_host_once_help_matches_the_offered_foreground_command() {
    let f = fixture_with_large_context().await;
    f.start_team().await;
    let session = f.session().await;
    establish_direct_authority(&f, session).await;
    let member = f.member(session, "alpha", "tools", "alpha").await;
    let first = f.mock.count();
    f.mock.push(calls_message(vec![call(
        "command-help",
        "help",
        json!({"names":["command_execute"]}),
    )]));
    f.mock.push(text_message("done"));
    f.call(
        "team.member.invoke",
        json!({"session_id":session,"member_id":member,"input":"inspect command help","tools":true}),
    )
    .await
    .unwrap();
    let request = f.mock.request(first);
    let command = request["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["function"]["name"] == "command_execute")
        .unwrap();
    let properties = &command["function"]["parameters"]["properties"];
    assert_eq!(
        properties["escalate"]["enum"],
        json!(["network", "host_once"])
    );
    assert!(properties.get("justification").is_some());
    let help = chat_tool_result(&f.mock.request(first + 1), "command-help");
    // Named help may add a shell example to the description.
    assert_eq!(
        help["result"]["tools"][0]["function"]["parameters"],
        command["function"]["parameters"]
    );
}

#[tokio::test]
async fn member_help_resolves_runtime_and_file_tools_from_its_own_request() {
    let f = fixture_with_large_context().await;
    f.start_team().await;
    let session = f.session().await;
    let member = f.member(session, "alpha", "tools", "alpha").await;
    f.enable_team_messages(session);
    f.mock.push(calls_message(vec![
        call(
            "visible",
            "help",
            json!({"names":["file_read","team_message"]}),
        ),
        call("hidden", "help", json!({"names":["team_spawn"]})),
    ]));
    f.mock.push(text_message("done"));
    f.call(
        "team.member.invoke",
        json!({"session_id":session,"member_id":member,"input":"help","tools":true}),
    )
    .await
    .unwrap();
    let request = f.mock.request(1);
    let visible = chat_tool_result(&request, "visible");
    assert_eq!(
        tool_names(&visible["result"]["tools"]),
        vec!["file_read", "team_message"]
    );
    let send = &visible["result"]["tools"][1]["function"]["parameters"];
    assert_eq!(send["properties"]["evidence"]["type"], "string");
    assert!(
        !send["required"]
            .as_array()
            .unwrap()
            .contains(&json!("evidence"))
    );
    assert_eq!(
        chat_tool_result(&request, "hidden")["result"]["code"],
        "member_tool_unsupported"
    );
}

#[tokio::test]
async fn help_and_file_list_keep_allowlist_order_and_filter_help() {
    let fixture = fixture().await;
    fixture.start_team().await;
    let session = fixture.session().await;
    let member = fixture.member(session, "alpha", "tools", "alpha").await;
    fixture.mock.push(calls_message(vec![
        call(
            "help-1",
            "help",
            json!({"names":["file_read","file_list","help"]}),
        ),
        call("list-1", "file_list", json!({})),
    ]));
    fixture.mock.push(text_message("listed"));

    let invocation = fixture
        .call(
            "team.member.invoke",
            json!({
                "session_id": session,
                "member_id": member,
                "input": "help and list",
                "tools": true,
            }),
        )
        .await
        .unwrap();
    assert_eq!(invocation["content"], "listed");

    let first = fixture.mock.request(0);
    assert_eq!(tool_names(&first["tools"]), MEMBER_TOOLS);
    let help = first["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["function"]["name"] == "help")
        .unwrap();
    let names = help["function"]["parameters"]["properties"]["names"]["items"]["enum"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect::<Vec<_>>();
    assert_eq!(names, MEMBER_TOOLS);
    assert_eq!(
        help["function"]["parameters"]["properties"]["names"]["maxItems"],
        MEMBER_TOOLS.len()
    );

    let run_id: Uuid = serde_json::from_value(invocation["run"]["id"].clone()).unwrap();
    let tools = fixture.tool_rows(run_id);
    assert_eq!(tools.len(), 2);
    assert_eq!(tools[0]["name"], "help");
    assert_eq!(tools[0]["status"], "result");
    assert_eq!(tools[0]["effect"], "none");
    assert_eq!(tools[1]["name"], "file.list");
    assert_eq!(tools[1]["status"], "result");
    assert!(matches!(tools[1]["effect"].as_str(), Some("none" | "read")));

    let second = fixture.mock.request(1);
    let tool_messages = second["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|message| message["role"] == "tool")
        .collect::<Vec<_>>();
    assert_eq!(tool_messages.len(), 2);
    assert_eq!(tool_messages[0]["tool_call_id"], "help-1");
    assert_eq!(tool_messages[1]["tool_call_id"], "list-1");
    let help_result: Value =
        serde_json::from_str(tool_messages[0]["content"].as_str().unwrap()).unwrap();
    let names = help_result["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["function"]["name"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(names, vec!["file_read", "file_list", "help"]);
}

#[tokio::test]
async fn member_glob_and_search_execute_with_bounded_read_only_evidence() {
    let fixture = fixture().await;
    fixture.start_team().await;
    let session = fixture.session().await;
    let member = fixture.member(session, "alpha", "tools", "alpha").await;
    fixture.mock.push(calls_message(vec![
        call(
            "glob-1",
            "file_glob",
            json!({"pattern":"**/*.txt","path":".","kind":"file","limit":10}),
        ),
        call(
            "search-1",
            "file_search",
            json!({"query":"note-content","path":".","glob":"**/*.txt","context_lines":0}),
        ),
    ]));
    fixture.mock.push(text_message("member search done"));

    let invocation = fixture
        .call(
            "team.member.invoke",
            json!({"session_id":session,"member_id":member,
                "input":"locate note.txt and find note-content","tools":true}),
        )
        .await
        .unwrap();
    assert_eq!(invocation["content"], "member search done");
    assert_eq!(invocation["mode"], "tool_loop");
    assert_eq!(invocation["run"]["status"], "completed");
    assert_eq!(invocation["run"]["steps_used"], 2);
    assert_eq!(invocation["run"]["tools_used"], 2);
    assert_eq!(fixture.mock.count(), 2);

    let run_id: Uuid = serde_json::from_value(invocation["run"]["id"].clone()).unwrap();
    let tools = fixture.tool_rows(run_id);
    assert_eq!(tools.len(), 2);
    assert_eq!(tools[0]["name"], "file.glob");
    assert_eq!(tools[1]["name"], "file.search");
    for tool in &tools {
        assert_eq!(tool["status"], "result");
        assert_eq!(tool["effect"], "none");
    }
    let glob: Value = serde_json::from_str(tools[0]["result"].as_str().unwrap()).unwrap();
    assert_eq!(glob["status"], "completed");
    assert_eq!(glob["result"]["entries"].as_array().unwrap().len(), 1);
    assert_eq!(glob["result"]["entries"][0]["path"], "note.txt");
    assert_eq!(glob["result"]["truncated"], false);
    let search: Value = serde_json::from_str(tools[1]["result"].as_str().unwrap()).unwrap();
    assert_eq!(search["status"], "completed");
    let matches = search["result"]["matches"].as_array().unwrap();
    assert_eq!(matches.len(), 1);
    assert_eq!(matches[0]["path"], "note.txt");
    assert_eq!(matches[0]["line"], 1);
    assert_eq!(matches[0]["byte_offset"], 0);
    assert_eq!(matches[0]["byte_length"], 12);
    assert_eq!(matches[0]["text"], "note-content");
    let approvals: i64 = fixture
        .db()
        .query_row("SELECT count(*) FROM approvals", [], |row| row.get(0))
        .unwrap();
    assert_eq!(approvals, 0, "read-only member search requires no approval");
}

#[tokio::test]
async fn tools_false_explicit_and_omitted_stay_single_turn() {
    let fixture = fixture().await;
    fixture.start_team().await;
    let session = fixture.session().await;
    let explicit = fixture.member(session, "alpha", "tools", "alpha").await;
    let omitted = fixture.member(session, "beta", "tools", "beta").await;
    fixture.mock.push(text_message("explicit reply"));
    fixture.mock.push(text_message("omitted reply"));

    let first = fixture
        .call(
            "team.member.invoke",
            json!({
                "session_id": session,
                "member_id": explicit,
                "input": "explicit false",
                "tools": false,
            }),
        )
        .await
        .unwrap();
    let second = fixture
        .call(
            "team.member.invoke",
            json!({
                "session_id": session,
                "member_id": omitted,
                "input": "omitted tools",
            }),
        )
        .await
        .unwrap();
    assert_eq!(first["content"], "explicit reply");
    assert_eq!(second["content"], "omitted reply");
    for invocation in [&first, &second] {
        assert_eq!(invocation["mode"], "single_turn");
        assert_eq!(invocation["tools"], false);
        assert_eq!(invocation["run"]["tools"], false);
        assert_eq!(invocation["run"]["steps_used"], 0);
        assert_eq!(invocation["run"]["requests_used"], 0);
        assert_eq!(invocation["run"]["tools_used"], 0);
    }
    assert_eq!(fixture.mock.count(), 2);
    for index in 0..2 {
        assert!(fixture.mock.request(index).get("tools").is_none());
    }
    for invocation in [&first, &second] {
        let run_id: Uuid = serde_json::from_value(invocation["run"]["id"].clone()).unwrap();
        let evidence = fixture.run_evidence(run_id);
        assert_eq!(evidence["tools"], 0);
        assert_eq!(evidence["steps"], 0);
        assert_eq!(evidence["requests"], 0);
        assert_eq!(evidence["tools_used"], 0);
        assert!(evidence["limits"].is_null());
        assert!(fixture.steps(run_id).is_empty());
        assert!(fixture.tool_rows(run_id).is_empty());
    }
}

fn responses_usage() -> Value {
    json!({
        "input_tokens": 12,
        "input_tokens_details": { "cached_tokens": 4 },
        "output_tokens": 3,
        "output_tokens_details": { "reasoning_tokens": 1 },
        "total_tokens": 15,
    })
}

fn responses_sse(events: &[Value]) -> Vec<u8> {
    let mut text = String::new();
    for event in events {
        text.push_str(&format!("data: {event}\n\n"));
    }
    text.into_bytes()
}

fn responses_text_reply(text: &str) -> Vec<u8> {
    responses_sse(&[
        json!({ "type": "response.created", "response": { "id": "resp_1", "status": "in_progress" } }),
        json!({ "type": "response.output_item.added", "output_index": 0,
            "item": { "type": "message", "id": "msg_1", "role": "assistant", "content": [] } }),
        json!({ "type": "response.output_text.delta", "item_id": "msg_1", "output_index": 0, "delta": text }),
        json!({ "type": "response.output_text.done", "item_id": "msg_1", "output_index": 0, "text": text }),
        json!({ "type": "response.output_item.done", "output_index": 0,
            "item": { "type": "message", "id": "msg_1", "role": "assistant",
                "content": [{ "type": "output_text", "text": text }] } }),
        json!({ "type": "response.completed", "response": {
            "id": "resp_1", "status": "completed",
            "output": [{ "type": "message", "role": "assistant",
                "content": [{ "type": "output_text", "text": text }] }],
            "usage": responses_usage()
        } }),
    ])
}

fn responses_tool_reply(call_id: &str, name: &str, arguments: &str) -> Vec<u8> {
    responses_sse(&[
        json!({ "type": "response.created", "response": { "id": "resp_tool", "status": "in_progress" } }),
        json!({ "type": "response.output_item.added", "output_index": 0,
            "item": { "type": "function_call", "id": "fc_1", "call_id": call_id,
                "name": name, "arguments": "" } }),
        json!({ "type": "response.function_call_arguments.delta", "item_id": "fc_1",
            "output_index": 0, "delta": arguments }),
        json!({ "type": "response.function_call_arguments.done", "item_id": "fc_1",
            "output_index": 0, "arguments": arguments }),
        json!({ "type": "response.output_item.done", "output_index": 0,
            "item": { "type": "function_call", "id": "fc_1", "call_id": call_id,
                "name": name, "arguments": arguments, "status": "completed" } }),
        json!({ "type": "response.completed", "response": {
            "id": "resp_tool", "status": "completed",
            "output": [{ "type": "function_call", "id": "fc_1", "call_id": call_id,
                "name": name, "arguments": arguments }],
            "usage": responses_usage()
        } }),
    ])
}

fn anthropic_usage_start() -> Value {
    json!({
        "input_tokens": 10,
        "cache_read_input_tokens": 4,
        "cache_creation_input_tokens": 2,
        "output_tokens": 1,
    })
}

fn anthropic_usage_delta() -> Value {
    json!({ "output_tokens": 3 })
}

fn anthropic_sse(events: &[(&str, Value)]) -> Vec<u8> {
    let mut text = String::new();
    for (name, value) in events {
        text.push_str(&format!("event: {name}\ndata: {value}\n\n"));
    }
    text.into_bytes()
}

fn anthropic_text_reply(text: &str) -> Vec<u8> {
    anthropic_sse(&[
        (
            "message_start",
            json!({ "type": "message_start", "message": {
                "id": "msg_protocol", "type": "message", "role": "assistant",
                "content": [], "model": "team-tools-wire", "usage": anthropic_usage_start()
            } }),
        ),
        (
            "content_block_start",
            json!({ "type": "content_block_start", "index": 0,
                "content_block": { "type": "text", "text": "" } }),
        ),
        (
            "content_block_delta",
            json!({ "type": "content_block_delta", "index": 0,
                "delta": { "type": "text_delta", "text": text } }),
        ),
        (
            "content_block_stop",
            json!({ "type": "content_block_stop", "index": 0 }),
        ),
        (
            "message_delta",
            json!({ "type": "message_delta",
                "delta": { "stop_reason": "end_turn", "stop_sequence": null },
                "usage": anthropic_usage_delta() }),
        ),
        ("message_stop", json!({ "type": "message_stop" })),
    ])
}

fn anthropic_tool_reply(call_id: &str, name: &str, arguments: &str) -> Vec<u8> {
    anthropic_sse(&[
        (
            "message_start",
            json!({ "type": "message_start", "message": {
                "id": "msg_tool_protocol", "type": "message", "role": "assistant",
                "content": [], "model": "team-tools-wire", "usage": anthropic_usage_start()
            } }),
        ),
        (
            "content_block_start",
            json!({ "type": "content_block_start", "index": 0,
                "content_block": { "type": "tool_use", "id": call_id,
                    "name": name, "input": {} } }),
        ),
        (
            "content_block_delta",
            json!({ "type": "content_block_delta", "index": 0,
                "delta": { "type": "input_json_delta", "partial_json": arguments } }),
        ),
        (
            "content_block_stop",
            json!({ "type": "content_block_stop", "index": 0 }),
        ),
        (
            "message_delta",
            json!({ "type": "message_delta",
                "delta": { "stop_reason": "tool_use", "stop_sequence": null },
                "usage": anthropic_usage_delta() }),
        ),
        ("message_stop", json!({ "type": "message_stop" })),
    ])
}

#[tokio::test]
async fn responses_and_anthropic_carry_command_evidence_in_the_member_tool_result() {
    for profile in [Profile::OpenAiResponses, Profile::AnthropicMessages] {
        let f = fixture_profile_context(profile, RuntimeSettings::default(), 1_000_000).await;
        f.start_team().await;
        let session = f.session().await;
        let member = f.member(session, "reviewer", "tools", "").await;
        let args = tool_arguments(
            "command_execute",
            json!({"executor":"printf","args":["observed"]}),
        );
        let responses = profile == Profile::OpenAiResponses;
        let (ready, command, done) = if responses {
            (
                responses_text_reply("ready"),
                responses_tool_reply("probe", "command_execute", &args),
                responses_text_reply("done"),
            )
        } else {
            (
                anthropic_text_reply("ready"),
                anthropic_tool_reply("probe", "command_execute", &args),
                anthropic_text_reply("done"),
            )
        };
        f.mock.push_raw(ready);
        submit_initial_turn(&f, session).await;
        f.enable_team_messages(session);
        f.mock.push_raw(command);
        f.mock.push_raw(done);
        f.call(
            "team.member.invoke",
            json!({
                "session_id":session,"member_id":member,"input":"Probe the workspace.","tools":true,
            }),
        )
        .await
        .unwrap();
        let request = f.mock.request(2);
        let wire = if responses {
            &request["input"].as_array().unwrap().last().unwrap()["output"]
        } else {
            &request["messages"].as_array().unwrap().last().unwrap()["content"][0]["content"]
        };
        let shown: Value = serde_json::from_str(wire.as_str().unwrap()).unwrap();
        assert_eq!(shown["status"], "completed");
        assert!(shown["evidence_ref"].as_str().unwrap().starts_with("ev."));
    }
}

#[tokio::test]
async fn openai_responses_round_trips_file_read() {
    let fixture = fixture_profile(Profile::OpenAiResponses, RuntimeSettings::default()).await;
    fixture.start_team().await;
    let session = fixture.session().await;
    let member = fixture.member(session, "alpha", "tools", "alpha").await;
    let arguments = tool_arguments("file_read", json!({"path":"note.txt"}));
    fixture.mock.push_raw(responses_tool_reply(
        "responses-read-1",
        "file_read",
        &arguments,
    ));
    fixture
        .mock
        .push_raw(responses_text_reply("responses done"));

    let invocation = fixture
        .call(
            "team.member.invoke",
            json!({"session_id":session,"member_id":member,"input":"read note.txt","tools":true}),
        )
        .await
        .unwrap();
    assert_eq!(invocation["content"], "responses done");
    assert_eq!(invocation["mode"], "tool_loop");
    assert_eq!(fixture.mock.count(), 2);

    let first = fixture.mock.request(0);
    assert_eq!(named_tool_names(&first["tools"]), MEMBER_TOOLS);
    assert!(first.get("messages").is_none());
    let second = fixture.mock.request(1);
    let second_text = serde_json::to_string(&second).unwrap();
    assert!(second_text.contains("responses-read-1"));
    assert!(second_text.contains("note-content"));
    assert!(
        second["input"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| { item["type"] == "function_call_output" })
    );

    let run_id: Uuid = serde_json::from_value(invocation["run"]["id"].clone()).unwrap();
    let evidence = fixture.run_evidence(run_id);
    assert_eq!(evidence["tools"], 1);
    assert_eq!(evidence["steps"], 2);
    assert_eq!(evidence["requests"], 2);
    assert_eq!(evidence["tools_used"], 1);
    assert_eq!(evidence["status"], "completed");
    let tools = fixture.tool_rows(run_id);
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0]["name"], "file.read");
    assert_eq!(tools[0]["status"], "result");
}

#[tokio::test]
async fn openai_responses_reasoning_member_round_trip_preserves_durable_output() {
    let fixture = fixture_profile_effort(
        Profile::OpenAiResponses,
        RuntimeSettings::default(),
        32768,
        Some("medium"),
    )
    .await;
    fixture.start_team().await;
    let session = fixture.session().await;
    let member = fixture
        .member(session, "reasoning", "tools", "reader")
        .await;
    let reasoning = json!({"type":"reasoning","id":"rs_member","summary":[],"encrypted_content":"MEMBER_OPAQUE","status":"completed"});
    let call = json!({"type":"function_call","id":"fc_member","call_id":"call_member","name":"file_read",
        "arguments":tool_arguments("file_read", json!({"path":"note.txt"})),"status":"completed"});
    let output = json!([reasoning, call]);
    fixture.mock.push_raw(responses_sse(&[json!({"type":"response.completed","response":{"id":"resp_member_1","status":"completed","output":output,"usage":responses_usage()}})]));
    fixture.mock.push_raw(responses_sse(&[json!({"type":"response.completed","response":{"id":"resp_member_2","status":"completed","output":[
        {"type":"message","id":"msg_member","role":"assistant","status":"completed","phase":"final_answer","content":[{"type":"output_text","text":"member answer","annotations":[]}]}],"usage":responses_usage()}})]));
    let invocation = fixture
        .call(
            "team.member.invoke",
            json!({"session_id":session,"member_id":member,"input":"read note.txt","tools":true}),
        )
        .await
        .unwrap();
    assert_eq!(invocation["content"], "member answer");
    assert!(!invocation.to_string().contains("MEMBER_OPAQUE"));
    assert_eq!(fixture.mock.count(), 2);
    let second = fixture.mock.request(1);
    assert_eq!(second["input"][1], reasoning);
    assert_eq!(second["input"][2], call);
    assert_eq!(second["input"][3]["type"], "function_call_output");
    assert!(
        second["input"][3]["output"]
            .as_str()
            .unwrap()
            .contains("note-content")
    );
    let run_id: Uuid = serde_json::from_value(invocation["run"]["id"].clone()).unwrap();
    assert_eq!(fixture.run_evidence(run_id)["status"], "completed");
    assert_eq!(fixture.tool_rows(run_id).len(), 1);
    let stored: String = fixture
        .db()
        .query_row(
            "SELECT response_json FROM team_member_steps WHERE run_id=?1 AND step_index=1",
            [run_id.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    let stored: Value = serde_json::from_str(&stored).unwrap();
    assert_eq!(stored["message"]["provider_continuation"]["output"], output);
}

#[tokio::test]
async fn anthropic_messages_round_trips_file_read() {
    let fixture = fixture_profile(Profile::AnthropicMessages, RuntimeSettings::default()).await;
    fixture.start_team().await;
    let session = fixture.session().await;
    let member = fixture.member(session, "alpha", "tools", "alpha").await;
    let arguments = tool_arguments("file_read", json!({"path":"note.txt"}));
    fixture.mock.push_raw(anthropic_tool_reply(
        "toolu-read-1",
        "file_read",
        &arguments,
    ));
    fixture
        .mock
        .push_raw(anthropic_text_reply("anthropic done"));

    let invocation = fixture
        .call(
            "team.member.invoke",
            json!({"session_id":session,"member_id":member,"input":"read note.txt","tools":true}),
        )
        .await
        .unwrap();
    assert_eq!(invocation["content"], "anthropic done");
    assert_eq!(invocation["mode"], "tool_loop");
    assert_eq!(fixture.mock.count(), 2);

    let first = fixture.mock.request(0);
    assert_eq!(named_tool_names(&first["tools"]), MEMBER_TOOLS);
    let second = fixture.mock.request(1);
    let second_text = serde_json::to_string(&second).unwrap();
    assert!(second_text.contains("toolu-read-1"));
    assert!(second_text.contains("note-content"));
    assert!(second_text.contains("tool_result"));

    let run_id: Uuid = serde_json::from_value(invocation["run"]["id"].clone()).unwrap();
    let evidence = fixture.run_evidence(run_id);
    assert_eq!(evidence["tools"], 1);
    assert_eq!(evidence["steps"], 2);
    assert_eq!(evidence["requests"], 2);
    assert_eq!(evidence["tools_used"], 1);
    assert_eq!(evidence["status"], "completed");
    let tools = fixture.tool_rows(run_id);
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0]["name"], "file.read");
    assert_eq!(tools[0]["status"], "result");
}

fn anthropic_signed_reply(frame: Vec<u8>, signature: &str) -> Vec<u8> {
    anthropic_thinking_reply(frame, Some(signature))
}

fn anthropic_thinking_reply(frame: Vec<u8>, signature: Option<&str>) -> Vec<u8> {
    let mut original: Vec<Value> = std::str::from_utf8(&frame)
        .unwrap()
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let mut events = vec![
        original.remove(0),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":"","signature":""}}),
        json!({"type":"content_block_delta","index":0,"delta": match signature {
            Some(signature) => json!({"type":"signature_delta","signature":signature}),
            None => json!({"type":"thinking_delta","thinking":"MEMBER_OPAQUE_UNSIGNED"}),
        }}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"content_block_start","index":1,"content_block":{"type":"redacted_thinking","data":"MEMBER_OPAQUE_REDACTED"}}),
        json!({"type":"content_block_stop","index":1}),
    ];
    for mut value in original {
        if let Some(index) = value["index"].as_u64() {
            value["index"] = json!(index + 2);
        }
        events.push(value);
    }
    events
        .iter()
        .map(|value| {
            format!(
                "event: {}\ndata: {value}\n\n",
                value["type"].as_str().unwrap()
            )
        })
        .collect::<String>()
        .into_bytes()
}

#[tokio::test]
async fn anthropic_thinking_member_keeps_signed_tool_round_trip_and_durable_evidence() {
    check_anthropic_member_round_trip(false).await;
}

#[tokio::test]
async fn anthropic_empty_signature_member_round_trip_keeps_durable_evidence() {
    check_anthropic_member_round_trip(true).await;
}

async fn check_anthropic_member_round_trip(compat: bool) {
    let fixture = fixture_profile_options(
        Profile::AnthropicMessages,
        RuntimeSettings::default(),
        32768,
        Some("high"),
        compat,
    )
    .await;
    fixture.start_team().await;
    let session = fixture.session().await;
    let member = fixture.member(session, "thinking", "tools", "reader").await;
    let first_signature = (!compat).then_some("MEMBER_OPAQUE_SIGNATURE");
    fixture.mock.push_raw(anthropic_thinking_reply(
        anthropic_tool_reply(
            "member_read",
            "file_read",
            &tool_arguments("file_read", json!({"path":"note.txt"})),
        ),
        first_signature,
    ));
    fixture.mock.push_raw(anthropic_signed_reply(
        anthropic_text_reply("signed member answer"),
        "MEMBER_OPAQUE_FINAL",
    ));
    let invocation = fixture
        .call(
            "team.member.invoke",
            json!({"session_id":session,"member_id":member,"input":"read note.txt","tools":true}),
        )
        .await
        .unwrap();
    assert_eq!(invocation["content"], "signed member answer");
    assert!(!invocation.to_string().contains("MEMBER_OPAQUE"));
    assert_eq!(fixture.mock.count(), 2);
    let first = fixture.mock.request(0);
    let second = fixture.mock.request(1);
    assert_eq!(first["thinking"], json!({"type":"adaptive"}));
    assert_eq!(first["output_config"], json!({"effort":"high"}));
    assert_eq!(first["system"], second["system"]);
    assert_eq!(first["tools"], second["tools"]);
    assert_eq!(first["messages"][0], second["messages"][0]);
    let content = &second["messages"][1]["content"];
    assert_eq!(
        content[0],
        json!({"type":"thinking", "thinking": if compat {"MEMBER_OPAQUE_UNSIGNED"} else {""},
            "signature":first_signature.unwrap_or("")})
    );
    assert_eq!(
        content[1],
        json!({"type":"redacted_thinking","data":"MEMBER_OPAQUE_REDACTED"})
    );
    assert_eq!(content[2]["type"], "tool_use");
    assert_eq!(second["messages"][2]["content"][0]["type"], "tool_result");
    assert!(second["messages"][2].to_string().contains("note-content"));
    let run_id: Uuid = serde_json::from_value(invocation["run"]["id"].clone()).unwrap();
    assert_eq!(fixture.run_evidence(run_id)["status"], "completed");
    assert_eq!(fixture.tool_rows(run_id).len(), 1);
    for (step, signature) in [
        (1, first_signature.unwrap_or("")),
        (2, "MEMBER_OPAQUE_FINAL"),
    ] {
        let stored: String = fixture
            .db()
            .query_row(
                "SELECT response_json FROM team_member_steps WHERE run_id=?1 AND step_index=?2",
                rusqlite::params![run_id.to_string(), step],
                |row| row.get(0),
            )
            .unwrap();
        let stored: Value = serde_json::from_str(&stored).unwrap();
        assert_eq!(
            stored["message"]["provider_continuation"]["contract"],
            if compat {
                "anthropic_messages/thinking-v2"
            } else {
                "anthropic_messages/thinking-v1"
            }
        );
        assert_eq!(
            stored["message"]["provider_continuation"]["content"][0]["signature"],
            signature
        );
        assert_eq!(
            stored["metadata"]["profile_version"],
            if compat { 3 } else { 2 }
        );
        assert_eq!(
            stored["metadata"].get("anthropic_thinking_compat"),
            (compat && step == 1)
                .then(|| json!("missing_signature"))
                .as_ref()
        );
    }
}

#[tokio::test]
async fn anthropic_thinking_member_invalid_signature_never_dispatches_tool() {
    let fixture = fixture_profile_effort(
        Profile::AnthropicMessages,
        RuntimeSettings::default(),
        32768,
        Some("high"),
    )
    .await;
    fixture.start_team().await;
    let session = fixture.session().await;
    let member = fixture
        .member(session, "bad-thinking", "tools", "reader")
        .await;
    fixture.mock.push_raw(anthropic_signed_reply(
        anthropic_tool_reply(
            "never_read",
            "file_read",
            &tool_arguments("file_read", json!({"path":"note.txt"})),
        ),
        "",
    ));
    let error = fixture
        .call(
            "team.member.invoke",
            json!({"session_id":session,"member_id":member,"input":"read note.txt","tools":true}),
        )
        .await
        .unwrap_err();
    assert!(!format!("{error:?}").contains("MEMBER_OPAQUE"));
    assert_eq!(fixture.mock.count(), 1);
    let count: i64 = fixture
        .db()
        .query_row("SELECT count(*) FROM team_member_tool_calls", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(count, 0);
}

#[tokio::test]
async fn single_turn_member_uses_the_selected_thinking_level() {
    let f = multi_model_team_fixture(2).await;
    f.start_team().await;
    let session = f.session().await;
    let member = f
        .call(
            "team.member.create",
            json!({
                "session_id":session,"name":"analyst","context":"review",
                "model_selection":{"provider_id":"mock","model_id":"deep"},
                "thinking_level":"high"
            }),
        )
        .await
        .unwrap();
    f.mock.push(text_message("reviewed"));
    f.call(
        "team.member.invoke",
        json!({"session_id":session,"member_id":member["id"],"input":"check","tools":false}),
    )
    .await
    .unwrap();
    let request = f.mock.request(0);
    assert_eq!(request["model"], "deep-wire");
    assert_eq!(request["reasoning_effort"], "high");
    assert!(request.get("tools").is_none());
}

#[tokio::test]
async fn single_turn_member_rejects_oversized_input_before_sending() {
    let f = fixture_with(RuntimeSettings {
        context_budget_tokens: Some(8192),
        ..RuntimeSettings::default()
    })
    .await;
    f.start_team().await;
    let session = f.session().await;
    let member = f.member(session, "analyst", "plain", "review").await;
    f.mock.push(text_message("reviewed"));
    let invoke = |input: &str| {
        f.call(
            "team.member.invoke",
            json!({"session_id":session,"member_id":member,"input":input,"tools":false}),
        )
    };
    let error = invoke(&"member notes ".repeat(4200)).await.unwrap_err();
    assert_eq!(error.data.unwrap()["code"], "member_context_budget");
    assert_eq!(f.mock.count(), 0);
    assert_eq!(invoke("short").await.unwrap()["content"], "reviewed");
    assert_eq!(f.mock.count(), 1);
}

#[tokio::test]
async fn single_turn_member_retries_empty_stop_within_both_limits() {
    let fixture = fixture_with(RuntimeSettings {
        model_retry_limit: 1,
        empty_reply_limit: 2,
        ..RuntimeSettings::default()
    })
    .await;
    fixture.start_team().await;
    let session = fixture.session().await;
    let member = fixture.member(session, "alpha", "tools", "alpha").await;
    let params = json!({"session_id":session,"member_id":member,"input":"summarize","tools":false});
    fixture.mock.push(text_message(" "));
    fixture.mock.push(text_message("recovered"));
    let reply = fixture
        .call("team.member.invoke", params.clone())
        .await
        .unwrap();
    assert_eq!(reply["content"], "recovered");
    assert_eq!(fixture.mock.count(), 2);
    assert_eq!(fixture.mock.request(0), fixture.mock.request(1));

    // A transient failure already used the only retry. The empty stop
    // must not restart the attempt counter or change the terminal error.
    fixture.mock.push_status(503);
    fixture.mock.push(text_message(""));
    let error = fixture
        .call("team.member.invoke", params)
        .await
        .unwrap_err();
    assert_eq!(error.data.unwrap()["code"], "member_no_text");
    assert_eq!(fixture.mock.count(), 4);
}

#[tokio::test]
async fn member_retry_after_tool_reuses_result_without_rerunning_tool() {
    let fixture = fixture_with(RuntimeSettings {
        model_retry_limit: 1,
        ..RuntimeSettings::default()
    })
    .await;
    fixture.start_team().await;
    let session = fixture.session().await;
    let member = fixture.member(session, "alpha", "tools", "alpha").await;
    fixture.mock.push(calls_message(vec![call(
        "list-first",
        "file_list",
        json!({}),
    )]));
    fixture.mock.push_status(503);
    fixture.mock.push(text_message("recovered"));
    let reply = fixture
        .call(
            "team.member.invoke",
            json!({"session_id":session,"member_id":member,"input":"list files","tools":true}),
        )
        .await
        .unwrap();
    assert_eq!(reply["content"], "recovered");
    assert_eq!(fixture.mock.count(), 3);
    assert_eq!(fixture.mock.request(1), fixture.mock.request(2));
    let run_id = serde_json::from_value(reply["run"]["id"].clone()).unwrap();
    assert_eq!(fixture.run_evidence(run_id)["tools_used"], 1);
    assert_eq!(fixture.tool_rows(run_id).len(), 1);
}

#[tokio::test]
async fn transient_provider_failure_retries_same_frozen_request_and_completes() {
    let fixture = fixture_with(RuntimeSettings {
        model_retry_limit: 1,
        ..RuntimeSettings::default()
    })
    .await;
    fixture.start_team().await;
    let session = fixture.session().await;
    let member = fixture.member(session, "alpha", "tools", "alpha").await;
    fixture.mock.push_status(503);
    fixture.mock.push(text_message("recovered"));

    let invocation = fixture
        .call(
            "team.member.invoke",
            json!({"session_id":session,"member_id":member,"input":"retry me","tools":true}),
        )
        .await
        .unwrap();
    assert_eq!(invocation["content"], "recovered");
    assert_eq!(fixture.mock.count(), 2);
    assert_eq!(fixture.mock.request(0), fixture.mock.request(1));
    let run_id: Uuid = serde_json::from_value(invocation["run"]["id"].clone()).unwrap();
    let evidence = fixture.run_evidence(run_id);
    assert_eq!(evidence["status"], "completed");
    assert_eq!(evidence["steps"], 2);
    assert_eq!(evidence["requests"], 2);
    let steps = fixture.steps(run_id);
    assert_eq!(steps.len(), 2);
    assert!(steps[0]["response"].is_null());
    assert_eq!(steps[0]["error_kind"], "http");
    assert!(steps[1]["response"].is_string());
    assert!(steps[1]["error_kind"].is_null());
}

#[tokio::test]
async fn provider_failure_after_one_tool_keeps_evidence_and_stops_requests() {
    let fixture = fixture_with(RuntimeSettings {
        model_retry_limit: 1,
        ..RuntimeSettings::default()
    })
    .await;
    fixture.start_team().await;
    let session = fixture.session().await;
    let member = fixture.member(session, "alpha", "tools", "alpha").await;
    fixture.mock.push(calls_message(vec![call(
        "list-first",
        "file_list",
        json!({}),
    )]));
    fixture.mock.push_status(500);
    fixture.mock.push_status(500);

    let error = fixture
        .call(
            "team.member.invoke",
            json!({"session_id":session,"member_id":member,"input":"then fail","tools":true}),
        )
        .await
        .expect_err("both provider attempts return 500");
    assert_eq!(error.data.as_ref().unwrap()["http_status"], 500);
    let run_id = error_run_id(&error);
    let evidence = fixture.run_evidence(run_id);
    assert_eq!(evidence["status"], "failed");
    assert_eq!(
        evidence["steps"], 3,
        "every failed provider attempt is evidence"
    );
    assert_eq!(evidence["requests"], 3);
    assert_eq!(evidence["tools_used"], 1);
    let rows = fixture.tool_rows(run_id);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["name"], "file.list");
    assert_eq!(rows[0]["status"], "result");
    let steps = fixture.steps(run_id);
    assert_eq!(steps.len(), 3);
    for step in &steps[1..] {
        assert!(step["response"].is_null());
        assert!(!step["error_kind"].is_null());
    }
    assert_eq!(steps[1]["request"], steps[2]["request"]);
    assert_eq!(fixture.mock.count(), 3);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        fixture.mock.count(),
        3,
        "a failed provider request never exceeds the configured retry budget"
    );
    let completions = fixture
        .call(
            "team.completion.list",
            json!({"session_id":session,"limit":10}),
        )
        .await
        .unwrap();
    assert_eq!(completions.as_array().unwrap().len(), 1);
    assert_eq!(completions[0]["status"], "failed");
    assert_eq!(completions[0]["run_id"], json!(run_id));
}

#[tokio::test]
#[cfg(debug_assertions)]
async fn finalizer_failure_quarantines_member_and_notifies_leader() {
    let fixture = fixture().await;
    fixture.start_team().await;
    let session = fixture.session().await;
    let member = fixture.member(session, "alpha", "tools", "alpha").await;
    fixture
        .core
        .fail_next_member_finalizer_for_test(member)
        .unwrap();
    fixture.mock.push(text_message("member done"));
    fixture
        .call(
            "team.message.send",
            json!({"session_id":session,"recipient_member_id":member,"content":"finish"}),
        )
        .await
        .unwrap();

    let mut status = String::new();
    for _ in 0..300 {
        let members = fixture
            .call("team.member.list", json!({"session_id":session}))
            .await
            .unwrap();
        status = members
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["id"] == json!(member))
            .and_then(|row| row["status"].as_str())
            .unwrap_or("")
            .to_owned();
        if status == "stopped" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(status, "stopped");
    assert!(fixture.core.team_dispatch_ready());
    let conn = fixture.db();
    let notices: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM team_messages
             WHERE content LIKE '%member_stopped%'
               AND content LIKE '%finalizer_failed%'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(notices, 1);
}

#[tokio::test]
async fn stop_during_second_provider_writes_one_stopped_completion_and_no_late_change() {
    let fixture = fixture().await;
    fixture.start_team().await;
    let session = fixture.session().await;
    let member = fixture.member(session, "alpha", "tools", "alpha").await;
    fixture.mock.push(calls_message(vec![call(
        "list-first",
        "file_list",
        json!({}),
    )]));
    fixture.mock.push_delayed(
        text_message("late provider answer"),
        Duration::from_millis(500),
    );
    fixture
        .call(
            "team.message.send",
            json!({"session_id":session,"recipient_member_id":member,"content":"stop in flight"}),
        )
        .await
        .unwrap();
    fixture.wait_count(2).await;

    fixture
        .call(
            "team.member.stop",
            json!({"session_id":session,"member_id":member}),
        )
        .await
        .unwrap();

    let mut completions = Vec::new();
    for _ in 0..200 {
        completions = fixture
            .call(
                "team.completion.list",
                json!({"session_id":session,"limit":10}),
            )
            .await
            .unwrap()
            .as_array()
            .unwrap()
            .clone();
        if completions.len() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(completions.len(), 1);
    assert_eq!(completions[0]["status"], "stopped");
    let run_id: Uuid = serde_json::from_value(completions[0]["run_id"].clone()).unwrap();
    let before_run = fixture.run_evidence(run_id);
    assert_eq!(before_run["status"], "failed");
    assert_eq!(before_run["error_kind"], "cancelled");
    assert_eq!(fixture.tool_rows(run_id).len(), 1);

    tokio::time::sleep(Duration::from_millis(700)).await;
    let after_run = fixture.run_evidence(run_id);
    assert_eq!(
        after_run, before_run,
        "a late provider result cannot mutate the run"
    );
    let completions = fixture
        .call(
            "team.completion.list",
            json!({"session_id":session,"limit":10}),
        )
        .await
        .unwrap();
    assert_eq!(
        completions.as_array().unwrap().len(),
        1,
        "stop writes one completion and a late result writes none"
    );
    // The stop notice may wake the leader and add one parent request. The
    // member request count is checked by the unchanged run evidence above.
    assert_eq!(after_run["requests"], 2);
}

#[tokio::test]
async fn empty_final_text_fails_after_tool_evidence() {
    let fixture = fixture_with(RuntimeSettings {
        empty_reply_limit: 3,
        ..Default::default()
    })
    .await;
    fixture.start_team().await;
    let session = fixture.session().await;
    let member = fixture.member(session, "alpha", "tools", "alpha").await;
    fixture.mock.push(calls_message(vec![call(
        "list-first",
        "file_list",
        json!({}),
    )]));
    for _ in 0..fixture.settings.empty_reply_limit {
        fixture.mock.push(text_message(""));
    }

    let error = fixture
        .call(
            "team.member.invoke",
            json!({"session_id":session,"member_id":member,"input":"empty final","tools":true}),
        )
        .await
        .expect_err("repeated empty final provider texts are a protocol failure");
    assert!(matches!(
        error.data.as_ref().unwrap()["code"].as_str(),
        Some("member_empty_output" | "member_no_text")
    ));
    let run_id = error_run_id(&error);
    let evidence = fixture.run_evidence(run_id);
    assert_eq!(evidence["status"], "failed");
    assert_eq!(evidence["steps"], 4);
    assert_eq!(evidence["requests"], 4);
    assert_eq!(evidence["tools_used"], 1);
    let rows = fixture.tool_rows(run_id);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["status"], "result");
    assert_eq!(fixture.mock.count(), 4);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        fixture.mock.count(),
        4,
        "no retry after exhausting empty_reply_limit"
    );
}

#[tokio::test]
async fn large_file_read_returns_preview_and_content_addressed_artifact() {
    let fixture = fixture().await;
    fixture.start_team().await;
    let session = fixture.session().await;
    let member = fixture.member(session, "alpha", "tools", "alpha").await;
    let content = "0123456789abcdef".repeat(4500);
    assert_eq!(content.len(), 72_000);
    std::fs::write(fixture.workspace.join("big.txt"), &content).unwrap();
    fixture.mock.push(calls_message(vec![call(
        "read-big",
        "file_read",
        json!({"path":"big.txt"}),
    )]));
    fixture.mock.push(text_message("big read done"));

    let invocation = fixture
        .call(
            "team.member.invoke",
            json!({"session_id":session,"member_id":member,"input":"read big","tools":true}),
        )
        .await
        .unwrap();
    assert_eq!(invocation["run"]["status"], "completed");
    assert_eq!(invocation["run"]["steps_used"], 2);
    let run_id: Uuid = serde_json::from_value(invocation["run"]["id"].clone()).unwrap();
    let rows = fixture.tool_rows(run_id);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["status"], "result");
    let result: Value = serde_json::from_str(rows[0]["result"].as_str().unwrap()).unwrap();
    assert_eq!(result["status"], "completed");
    assert_eq!(result["result"]["preview_truncated"], true);
    assert_eq!(result["result"]["selected_bytes"], content.len());
    let expected_sha = sha256_hex(&content);
    assert_eq!(result["result"]["sha256"], expected_sha);
    assert_eq!(result["artifacts"].as_array().unwrap().len(), 1);
    assert_eq!(result["artifacts"][0]["asset"]["sha256"], expected_sha);
    assert_eq!(result["artifacts"][0]["asset"]["bytes"], content.len());

    let second = fixture.mock.request(1);
    let tool_message = second["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|message| message["role"] == "tool")
        .unwrap();
    let projected: Value = serde_json::from_str(tool_message["content"].as_str().unwrap()).unwrap();
    assert_eq!(projected["result"]["preview_truncated"], true);
    assert_eq!(projected["artifacts"][0]["asset"]["sha256"], expected_sha);
    let view = fixture
        .call("team.get", json!({"session_id":session}))
        .await
        .unwrap();
    let activity = serde_json::to_string(&view["activity"]["recent_tools"]).unwrap();
    assert!(!activity.contains(&expected_sha));
    assert!(!activity.contains("0123456789abcdef"));
}

#[tokio::test]
async fn help_names_return_only_the_requested_member_schema() {
    let fixture = fixture().await;
    fixture.start_team().await;
    let session = fixture.session().await;
    let member = fixture.member(session, "alpha", "tools", "alpha").await;
    fixture.mock.push(calls_message(vec![call(
        "help-one",
        "help",
        json!({"names":["file_read"]}),
    )]));
    fixture.mock.push(text_message("one help done"));
    fixture
        .call(
            "team.member.invoke",
            json!({"session_id":session,"member_id":member,"input":"one help","tools":true}),
        )
        .await
        .unwrap();
    let second = fixture.mock.request(1);
    let tool_message = second["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|message| message["role"] == "tool")
        .unwrap();
    let result: Value = serde_json::from_str(tool_message["content"].as_str().unwrap()).unwrap();
    let tools = result["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0]["function"]["name"], "file_read");
}

#[tokio::test]
async fn member_short_name_gets_visible_tool_hint_without_dispatch() {
    let fixture = fixture().await;
    fixture.start_team().await;
    let session = fixture.session().await;
    let member = fixture.member(session, "alpha", "tools", "alpha").await;
    fixture.mock.push(calls_message(vec![call(
        "short",
        "read",
        json!({"path":"sample.txt"}),
    )]));
    fixture.mock.push(text_message("done"));
    fixture
        .call(
            "team.member.invoke",
            json!({"session_id":session,"member_id":member,"input":"inspect","tools":true}),
        )
        .await
        .unwrap();
    let sent = fixture.mock.request(1);
    let message = sent["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["role"] == "tool")
        .unwrap();
    let receipt: Value = serde_json::from_str(message["content"].as_str().unwrap()).unwrap();
    assert_eq!(receipt["effect"], "none");
    assert_eq!(receipt["result"]["not_executed"], true);
    let hint = receipt["result"]["hint"].as_str().unwrap();
    assert!(hint.contains("file_read"), "{hint}");
    assert!(!hint.contains("web_read") && !hint.contains("job_read"));
}

#[tokio::test]
async fn member_cannot_guess_web_read_or_open_an_approval() {
    let fixture = fixture().await;
    fixture.start_team().await;
    let session = fixture.session().await;
    let member = fixture.member(session, "alpha", "tools", "alpha").await;
    let page = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/article", page.local_addr().unwrap());
    fixture.mock.push(calls_message(vec![call(
        "read-web",
        "web_read",
        json!({"url":url}),
    )]));
    fixture.mock.push(text_message("denied done"));
    let invocation = fixture
        .call(
            "team.member.invoke",
            json!({
                "session_id":session, "member_id":member, "input":"try web read", "tools":true,
            }),
        )
        .await
        .unwrap();
    assert_eq!(invocation["content"], "denied done");
    assert!(
        !fixture.mock.request(0)["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|definition| { definition["function"]["name"] == "web_read" })
    );
    let run: Uuid = serde_json::from_value(invocation["run"]["id"].clone()).unwrap();
    let tools = fixture.tool_rows(run);
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0]["name"], "web.read");
    assert_eq!(tools[0]["status"], "denied");
    let outcome: Value = serde_json::from_str(tools[0]["result"].as_str().unwrap()).unwrap();
    assert_eq!(outcome["effect"], "none");
    assert_eq!(outcome["result"]["code"], "member_tool_unsupported");
    assert_eq!(outcome["result"]["not_executed"], true);
    let approvals: i64 = fixture
        .db()
        .query_row("SELECT count(*) FROM approvals", [], |row| row.get(0))
        .unwrap();
    assert_eq!(approvals, 0);
    // The literal address cannot trigger DNS, and the real member dispatcher
    // rejected the slot without starting a connection or requesting approval.
    assert!(
        tokio::time::timeout(Duration::from_millis(30), page.accept())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn session_team_mode_gates_frozen_main_tool_and_preserves_existing_members() {
    let f = fixture_with_large_context().await;
    let session = f.session().await;
    let view = || f.call("team.get", json!({"session_id":session}));
    // The external integration fixture cannot call the private trusted ingress.
    // Seed the same persistent server state while the synthetic turn is in flight.
    let set_mode = |enabled| {
        Connection::open(f.data.join("storage.sqlite3"))
            .unwrap()
            .execute(
                "INSERT INTO session_team_modes (session_id,enabled) VALUES (?1,?2)
                 ON CONFLICT(session_id) DO UPDATE SET enabled=excluded.enabled",
                rusqlite::params![session.to_string(), enabled],
            )
            .unwrap();
    };
    let submit = |text| {
        f.call(
            "session.submit",
            json!({"session_id":session,"operation_id":Uuid::new_v4(),"text":text}),
        )
    };
    let offered = |index| {
        f.mock.request(index)["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| entry["function"]["name"] == "team_spawn")
    };
    let f_ref = &f;
    let wait_done = |expected| async move {
        let f = f_ref;
        f.wait_count(expected).await;
        for _ in 0..200 {
            let state = f
                .call("session.state", json!({"session_id":session}))
                .await
                .unwrap();
            if state["active_run_id"].is_null() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("main turn did not finish")
    };

    assert_eq!(view().await.unwrap()["enabled"], false);
    f.mock.push_delayed(
        calls_message(vec![call(
            "not-offered",
            "team_spawn",
            json!({"name":"not created","task":"blocked"}),
        )]),
        Duration::from_millis(400),
    );
    f.mock.push(text_message("blocked stale tool"));
    submit("test frozen disabled state").await.unwrap();
    f.wait_count(1).await;
    let offered_name = |index, name| {
        f.mock.request(index)["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| entry["function"]["name"] == name)
    };
    assert!(!offered(0));
    assert!(
        !offered_name(0, "subagent_run"),
        "retired subagent_run must never be offered when team mode is off"
    );
    assert!(!offered_name(0, "team_archive"));
    assert!(!offered_name(0, "team_stop"));
    set_mode(true);
    assert_eq!(view().await.unwrap()["enabled"], true);
    wait_done(2).await;
    assert_eq!(view().await.unwrap()["members"], json!([]));

    f.mock.push(calls_message(vec![call(
        "register",
        "team_spawn",
        json!({"name":"note reviewer","task":"Review note.txt","context":"Review a short note","provider_id":"mock","model_id":"tools"}),
    )]));
    f.mock.push(text_message("registered note reviewer"));
    submit("register a team reviewer").await.unwrap();
    wait_done(4).await;
    assert!(offered(2));
    assert!(offered_name(2, "team_archive"));
    assert!(offered_name(2, "team_stop"));
    for retired in [
        "subagent_run",
        "team_member_create",
        "team_member_list",
        "team_task_create",
        "team_task_list",
        "team_task_cancel",
    ] {
        assert!(
            !offered_name(2, retired),
            "retired tool {retired} must never be offered while team mode is active"
        );
    }
    let members = view().await.unwrap()["members"].clone();
    assert_eq!(members.as_array().unwrap().len(), 2);
    assert_eq!(members[1]["name"], "note reviewer");
    assert_eq!(members[1]["model_selection"]["model_id"], "tools");
    assert_eq!(f.mock.count(), 4);

    f.mock.push_delayed(
        calls_message(vec![call(
            "revoked",
            "team_member_create",
            json!({"name":"revoked"}),
        )]),
        Duration::from_millis(400),
    );
    f.mock.push(text_message("blocked revoked tool"));
    submit("test revocation").await.unwrap();
    f.wait_count(5).await;
    assert!(offered(4));
    set_mode(false);
    assert_eq!(view().await.unwrap()["enabled"], false);
    wait_done(6).await;
    assert!(!offered(5));
    assert!(!offered_name(5, "team_task_create"));
    assert!(!offered_name(5, "subagent_run"));
    assert_eq!(view().await.unwrap()["members"], members);
}

/// TA-007 minimal slice: a message delivered while the member is running is
/// consumed at the next step boundary instead of waiting for the next run.
///
/// Step two is held open by the mock after its request is recorded, which pins
/// the exact window the design allows: no outstanding tool call, no fixed
/// prefix. The injected message must appear in the third request and never in
/// the second, which the provider already received.
#[tokio::test]
async fn running_member_consumes_a_leader_message_at_the_next_step_boundary() {
    let fixture = fixture().await;
    fixture.start_team().await;
    let session = fixture.session().await;
    let member = fixture.member(session, "alpha", "tools", "alpha").await;
    fixture.mock.push(calls_message(vec![call(
        "read-1",
        "file_read",
        json!({"path":"note.txt"}),
    )]));
    let gate = fixture.mock.push_gated(calls_message(vec![call(
        "list-2",
        "file_list",
        json!({"path":"."}),
    )]));
    fixture.mock.push(text_message("all done"));
    fixture
        .mock
        .push(text_message("leader received completion while idle"));

    let invoke = fixture.call(
        "team.member.invoke",
        json!({
            "session_id": session,
            "member_id": member,
            "input": "read note.txt",
            "tools": true,
        }),
    );
    let message_id = Uuid::new_v4();
    let stored_message = async || {
        fixture
            .call(
                "team.message.list",
                json!({"session_id":session,"member_id":member}),
            )
            .await
            .unwrap()
            .as_array()
            .unwrap()
            .iter()
            .find(|message| message["id"] == json!(message_id))
            .cloned()
            .expect("the original member message")
    };
    let send = async {
        fixture.wait_count(2).await;
        let delivered = fixture
            .call(
                "team.message.send",
                json!({
                    "session_id": session,
                    "recipient_member_id": member,
                    "content": "also list the workspace",
                    "operation_id": message_id,
                }),
            )
            .await
            .expect("a running member accepts a new message");
        assert_eq!(delivered["id"], json!(message_id));
        assert_eq!(delivered["recipient_member_id"], json!(member));
        assert_eq!(delivered["sender_member_id"], Value::Null);
        assert_eq!(delivered["role"], "user");
        assert_eq!(delivered["status"], "delivered");
        assert!(delivered.get("run_id").is_none());
        assert!(delivered.get("injected_at").is_none());
        assert_eq!(stored_message().await, delivered);
        gate.add_permits(1);
        delivered
    };
    let (invocation, delivered) = tokio::join!(invoke, send);
    let invocation = invocation.expect("member tool run");
    assert_eq!(invocation["content"], "all done");
    assert_eq!(invocation["run"]["status"], "completed");
    assert_eq!(invocation["run"]["steps_used"], 3);
    fixture.wait_count(4).await;
    let leader_notice = fixture.mock.request(3)["messages"].to_string();
    assert!(
        leader_notice.contains("member_message_completion") && leader_notice.contains("all done"),
        "{leader_notice}"
    );

    let second = fixture.mock.request(1);
    assert!(
        second["messages"]
            .as_array()
            .unwrap()
            .iter()
            .all(|message| !message["content"]
                .as_str()
                .unwrap_or("")
                .contains("also list the workspace")),
        "the message must not rewrite a request the provider already received"
    );
    let third = fixture.mock.request(2);
    let messages = third["messages"].as_array().unwrap();
    let injected = messages.last().expect("third request has messages");
    assert_eq!(injected["role"], "user");
    let injected_text = injected["content"].as_str().unwrap();
    let header = injected_text.lines().next().unwrap();
    assert!(header.contains("source=team_message;"));
    assert!(header.contains("sender_member_id=operator;"));
    assert!(header.contains(&format!("message_id={message_id};")));
    assert!(header.contains(&format!(
        "team_id={};",
        delivered["team_id"].as_str().unwrap()
    )));
    assert!(header.contains(&format!("; member_id={member};")));
    assert!(injected_text.ends_with("also list the workspace"));
    let receipt = stored_message().await;
    let injected_at = receipt["injected_at"].as_str().unwrap();
    assert!(chrono::DateTime::parse_from_rfc3339(injected_at).is_ok());
    assert!(header.contains(&format!("injected_at={injected_at};")));
    let mut expected = delivered;
    expected["run_id"] = invocation["run"]["id"].clone();
    expected["injected_at"] = json!(injected_at);
    assert_eq!(receipt, expected);
    // The injection point is after the complete tool-call/result pair, so the
    // request still has a valid call/result structure ahead of the new message.
    let tool_message = messages
        .iter()
        .rposition(|message| message["role"] == "tool")
        .map(|index| {
            assert!(
                index < messages.len() - 1,
                "the injected message follows the tool result"
            );
            messages[index].clone()
        })
        .expect("the second tool result is present");
    assert_eq!(tool_message["tool_call_id"], "list-2");
    // A boundary that consumed everything re-reads nothing: the run completes
    // with one injection per message.
    assert_eq!(
        messages
            .iter()
            .filter(|message| message["content"].as_str() == Some(injected_text))
            .count(),
        1
    );

    // The consumed message becomes ordinary durable history: the next run sees
    // it exactly once, as history, and never injects it again mid-run.
    fixture.mock.push(text_message("second run done"));
    let second_run = fixture
        .call(
            "team.member.invoke",
            json!({
                "session_id": session,
                "member_id": member,
                "input": "second task",
                "tools": true,
            }),
        )
        .await
        .expect("second member tool run");
    assert_eq!(second_run["content"], "second run done");
    assert_eq!(second_run["run"]["steps_used"], 1);
    let fourth = fixture.mock.request(4);
    let fourth_messages = fourth["messages"].as_array().unwrap();
    assert_eq!(
        fourth_messages
            .iter()
            .filter(|message| message["content"].as_str() == Some(injected_text))
            .count(),
        1,
        "a consumed message is replayed once as history, never re-injected"
    );
    assert_eq!(
        fourth_messages.last().unwrap()["content"].as_str(),
        Some("second task")
    );
}

fn chat_tool_result(request: &Value, provider_call_id: &str) -> Value {
    let message = request["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|message| message["role"] == "tool" && message["tool_call_id"] == provider_call_id)
        .unwrap_or_else(|| panic!("missing {provider_call_id} result: {request}"));
    serde_json::from_str(message["content"].as_str().unwrap()).unwrap()
}

#[tokio::test]
async fn leader_sends_to_stopped_plain_member_and_blocks_until_its_reply() {
    let f = fixture_with_large_context().await;
    f.start_team().await;
    let session = f.session().await;
    let member = f
        .member(
            session,
            "sleeping proofreader",
            "plain",
            "Proofread messages.",
        )
        .await;
    f.call(
        "team.member.stop",
        json!({"session_id":session,"member_id":member}),
    )
    .await
    .unwrap();
    Connection::open(f.data.join("storage.sqlite3"))
        .unwrap()
        .execute(
            "INSERT INTO session_team_modes(session_id,enabled) VALUES (?1,1)",
            [session.to_string()],
        )
        .unwrap();
    let gate = f.mock.gate_plain_reply("Proofreading result.");
    f.mock.push(calls_message(vec![call(
        "send-first",
        "team_message",
        json!({
            "member_id":member,"content":"Please proofread this note.",
            "description":"Ask the proofreader to check the note",
        }),
    )]));
    f.mock.wait_for_sent_message();
    f.mock
        .push(text_message("I received the proofreading result."));
    f.call(
        "session.submit",
        json!({"session_id":session,"operation_id":Uuid::new_v4(),
        "text":"Ask the proofreader and wait."}),
    )
    .await
    .unwrap();
    f.wait_count(3).await;
    let requests = [f.mock.request(1), f.mock.request(2)];
    let child = requests
        .iter()
        .find(|r| r["model"] == "team-plain-wire")
        .unwrap();
    assert!(child["tools"].as_array().is_none_or(Vec::is_empty));
    let injected = child["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|message| message["role"] == "user")
        .filter_map(|message| message["content"].as_str())
        .find(|text| text.starts_with("[Harness-added metadata: source=team_message;"))
        .expect("the member request contains a directed message");
    assert!(injected.ends_with("Please proofread this note."));
    let header = injected.lines().next().unwrap();
    let leader = requests
        .iter()
        .find(|r| r["model"] == "team-tools-wire")
        .unwrap();
    let sent = chat_tool_result(leader, "send-first");
    assert_eq!(sent["result"]["status"], "queued");
    assert_eq!(sent["result"]["member_id"], json!(member));
    let message_id = sent["result"]["message_id"].as_str().unwrap();
    assert!(Uuid::parse_str(message_id).is_ok());
    assert!(header.contains(&format!("message_id={message_id};")));
    assert!(header.contains(&format!("; member_id={member};")));
    let members = f
        .call("team.member.list", json!({"session_id":session}))
        .await
        .unwrap();
    let members = members.as_array().unwrap();
    assert_eq!(
        members.iter().find(|m| m["id"] == json!(member)).unwrap()["status"],
        "active"
    );
    let leader_id = members.iter().find(|m| m["role"] == "leader").unwrap()["id"]
        .as_str()
        .unwrap();
    assert!(header.contains(&format!("sender_member_id={leader_id};")));
    // Wait for the durable tool.started record, then prove the provider is not
    // called again while the child is held. The child response—not time—unblocks it.
    let mut started = false;
    for _ in 0..100 {
        let events = f
            .call("session.events", json!({"session_id":session,"limit":100}))
            .await
            .unwrap();
        let text = events.to_string();
        if text.contains("team.wait")
            && text.contains("bounded team communication")
            && text.matches("bounded team communication").count() >= 2
        {
            started = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(started, "wait tool did not reach its started boundary");
    assert_eq!(f.mock.count(), 3);
    gate.add_permits(1);
    f.wait_count(4).await;
    let resumed = f.mock.request(3);
    let result = chat_tool_result(&resumed, "wait-next");
    assert_eq!(result["result"]["status"], "settled");
    let waited = &result["result"]["members"][0];
    assert_eq!(waited["status"], "completed");
    assert_eq!(waited["untrusted_text"], "Proofreading result.");
    assert_eq!(waited["member_id"], json!(member));
    let list = f
        .call(
            "team.message.list",
            json!({"session_id":session,"member_id":member}),
        )
        .await
        .unwrap();
    let receipt = list
        .as_array()
        .unwrap()
        .iter()
        .find(|message| message["id"] == message_id)
        .unwrap();
    assert_eq!(receipt["status"], "delivered");
    assert_eq!(receipt["recipient_member_id"], json!(member));
    assert_eq!(receipt["sender_member_id"], leader_id);
    assert!(waited["run_id"].is_string());
    assert_eq!(receipt["run_id"], waited["run_id"]);
    let injected_at = receipt["injected_at"].as_str().unwrap();
    assert_eq!(waited["injected_at"], injected_at);
    assert!(header.contains(&format!("injected_at={injected_at};")));
}

#[tokio::test]
async fn member_prompt_is_fixed_then_agents_then_leader_context_and_fails_closed() {
    let f = fixture().await;
    f.start_team().await;
    std::fs::write(f.workspace.join("AGENTS.md"), "project-rule-alpha").unwrap();
    let session = f.session().await;
    let member = f
        .member(session, "prompt-worker", "plain", "leader-context-alpha")
        .await;

    let system_of = |request: &Value| -> String {
        request["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|message| message["role"] == "system")
            .unwrap()["content"]
            .as_str()
            .unwrap()
            .to_owned()
    };

    f.mock.push(text_message("invoked"));
    let invoked = f
        .call(
            "team.member.invoke",
            json!({"session_id":session,"member_id":member,"input":"direct task"}),
        )
        .await
        .unwrap();
    assert_eq!(invoked["content"], "invoked");
    let direct = system_of(&f.mock.request(0));
    assert!(
        direct.starts_with("You are the team member prompt-worker delegated by the main session.")
    );
    assert!(direct.contains("This run has no tool access."));
    assert!(direct.contains("delivered to the leader as an untrusted report"));
    let role_at = direct
        .find("You are the team member prompt-worker")
        .unwrap();
    let rules_at = direct.find("project-rule-alpha").unwrap();
    let context_at = direct.find("leader-context-alpha").unwrap();
    assert!(
        role_at < rules_at && rules_at < context_at,
        "fixed role, then AGENTS.md, then leader task data: {direct}"
    );
    assert!(direct.contains("[Harness-added team task context from the leader"));
    assert!(
        !direct.starts_with("leader-context-alpha"),
        "leader context must never replace the fixed role prompt"
    );

    Connection::open(f.data.join("storage.sqlite3"))
        .unwrap()
        .execute(
            "INSERT INTO session_team_modes(session_id,enabled) VALUES (?1,1)",
            [session.to_string()],
        )
        .unwrap();
    f.mock.push(text_message("woken"));
    f.call(
        "team.message.send",
        json!({"session_id":session,"recipient_member_id":member,"content":"wake task"}),
    )
    .await
    .unwrap();
    f.wait_count(2).await;
    let woken = system_of(&f.mock.request(1));
    assert!(woken.contains("project-rule-alpha"));
    assert!(woken.contains("leader-context-alpha"));

    // An invalid AGENTS.md must reject the wake instead of silently running the
    // member without project constraints.
    std::fs::write(f.workspace.join("AGENTS.md"), "x".repeat(16 * 1024 + 1)).unwrap();
    f.call(
        "team.message.send",
        json!({"session_id":session,"recipient_member_id":member,"content":"blocked task"}),
    )
    .await
    .unwrap();
    let mut failed = None;
    for _ in 0..300 {
        if let Ok(row) = f.db().query_row(
            "SELECT status,error_kind,error_code FROM team_member_runs
             WHERE member_id=?1 ORDER BY rowid DESC LIMIT 1",
            [member.to_string()],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, Option<String>>(2)?,
                ))
            },
        ) && row.0 == "failed"
        {
            failed = Some(row);
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let failed = failed.expect("invalid AGENTS.md must fail the member run");
    assert_eq!(failed.1.as_deref(), Some("protocol"));
    assert_eq!(
        failed.2.as_deref(),
        Some("project_instructions_unavailable")
    );
    assert_eq!(
        f.mock.count(),
        2,
        "a rejected wake must not reach the provider"
    );
}

#[tokio::test]
async fn member_shares_only_the_selected_command_result_with_the_leader() {
    let f = fixture_with_large_context().await;
    f.start_team().await;
    let session = f.session().await;
    let member = f.member(session, "reviewer", "tools", "").await;
    establish_direct_authority(&f, session).await;
    f.enable_team_messages(session);

    let first = f.mock.count();
    let output = "SQLite 3.53.2 prepare=9";
    std::fs::write(f.workspace.join("probe.txt"), output).unwrap();
    f.mock.push(calls_message(vec![
        // Bash has a startup receipt, so exit 9 is a confirmed business failure.
        call(
            "probe",
            "command_execute",
            json!({"executor":"bash",
                "command":"printf x >> count.txt; /usr/bin/cat probe.txt; exit 9"
            }),
        ),
        call(
            "private",
            "command_execute",
            json!({"executor":"printf","args":["private-output"]}),
        ),
    ]));
    // Hold the next step until we can use the actual reference returned to the model.
    let gate = f.mock.push_gated(calls_message(vec![
        call(
            "bad-shape",
            "team_message",
            json!({"content":"must not be delivered","evidence":[]}),
        ),
        call(
            "bad-ref",
            "team_message",
            json!({"content":"must not be delivered","evidence":"ev.000000000000"}),
        ),
    ]));
    let invoke = f.call(
        "team.member.invoke",
        json!({"session_id":session,"member_id":member,"input":"Run both probes and share the first.","tools":true}),
    );
    let share = async {
        f.wait_count(first + 2).await;
        let request = f.mock.request(first + 1);
        let probe = chat_tool_result(&request, "probe");
        assert_eq!(probe["status"], "completed", "{probe}");
        assert_eq!(probe["result"]["scripts"][0]["exit_code"], 9);
        let reference = probe["evidence_ref"].as_str().unwrap();
        assert!(reference.starts_with("ev."));
        let private = chat_tool_result(&request, "private");
        assert_ne!(private["evidence_ref"].as_str().unwrap(), reference);
        assert!(private["result"].to_string().contains("private-output"));
        f.mock.push(calls_message(vec![call(
            "share",
            "team_message",
            json!({"content":"Verified interrupt","evidence":reference}),
        )]));
        gate.add_permits(1);
        reference.to_owned()
    };
    let (result, reference) = tokio::join!(invoke, share);
    let run = serde_json::from_value(result.unwrap()["run"]["id"].clone()).unwrap();
    let rows = f.tool_rows(run);
    assert_eq!(rows.len(), 5);
    let shape = chat_tool_result(&f.mock.request(first + 2), "bad-shape");
    assert_eq!(shape["result"]["code"], "invalid_team_message_arguments");
    assert!(
        shape["result"]["hint"]
            .as_str()
            .unwrap()
            .contains("one evidence_ref string")
    );
    let rejected = chat_tool_result(&f.mock.request(first + 2), "bad-ref");
    assert_eq!(rejected["result"]["code"], "invalid_team_evidence");
    assert!(
        rejected["result"]["hint"]
            .as_str()
            .unwrap()
            .contains("evidence_ref")
    );
    let sent: Value = serde_json::from_str(rows[4]["result"].as_str().unwrap()).unwrap();
    let id = &sent["result"]["message_id"];
    assert!(id.is_string(), "{sent}");

    // Only the explicit share should have produced a leader-directed input.
    f.wait_count(first + 5).await;
    let replies = f
        .call("team.message.list", json!({"session_id":session}))
        .await
        .unwrap();
    let reply = replies
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["id"] == *id)
        .unwrap();
    let content = reply["content"].as_str().unwrap();
    let data = content
        .strip_prefix("Verified interrupt\n\n[Command evidence · untrusted data]\n")
        .unwrap();
    let evidence: Value = serde_json::from_str(data).unwrap();
    assert_eq!(evidence["ref"], reference);
    assert_eq!(evidence["call_id"], rows[0]["id"]);
    assert_eq!(evidence["started_at"], rows[0]["started_at"]);
    assert_eq!(evidence["finished_at"], rows[0]["finished_at"]);
    let script = &evidence["scripts"][0];
    assert_eq!(script["executor"], "bash");
    assert_eq!(script["args"][0], "-c");
    assert_eq!(script["cwd"], ".");
    assert_eq!(script["exit_code"], 9);
    assert_eq!(script["stdout"].as_str().unwrap().trim(), output);
    let header = format!(
        "[Harness-added metadata: source=team_message; message_id={};",
        id.as_str().unwrap()
    );
    let leader = (first + 3..f.mock.count())
        .map(|i| f.mock.request(i))
        .find(|req| {
            req["messages"].as_array().unwrap().iter().any(|m| {
                m["role"] == "user"
                    && m["content"]
                        .as_str()
                        .is_some_and(|text| text.starts_with(&header) && text.ends_with(content))
            })
        })
        .unwrap();
    assert!(!leader["messages"].to_string().contains("private-output"));
    assert!(!replies.to_string().contains("must not be delivered"));
    assert_eq!(
        std::fs::read_to_string(f.workspace.join("count.txt")).unwrap(),
        "x"
    );
}

#[tokio::test]
async fn running_member_can_reply_by_tool_to_a_stopped_leader() {
    let f = fixture_with_large_context().await;
    f.start_team().await;
    let session = f.session().await;
    let member = f
        .member(
            session,
            "reply worker",
            "tools",
            "Return the finding to the leader.",
        )
        .await;
    let setup = Connection::open(f.data.join("storage.sqlite3")).unwrap();
    setup
        .execute(
            "INSERT INTO session_team_modes(session_id,enabled) VALUES (?1,1)",
            [session.to_string()],
        )
        .unwrap();
    // Capture the transient prepared row in this fixture without timing a poll.
    setup
        .execute_batch(
            "CREATE TABLE test_member_message_prepare (call_id TEXT, effect TEXT);
             CREATE TRIGGER test_observe_member_message_prepare
             AFTER UPDATE OF status ON team_member_tool_calls
             WHEN NEW.tool_name='team.message' AND NEW.status='prepared'
             BEGIN
                 INSERT INTO test_member_message_prepare VALUES (NEW.id, NEW.effect);
             END;",
        )
        .unwrap();
    drop(setup);
    let team = f
        .call("team.get", json!({"session_id":session}))
        .await
        .unwrap();
    let leader_id = team["leader"]["id"].as_str().unwrap();
    let finding = "Member finding: the note is correct.";
    let gate = f.mock.push_gated(calls_message(vec![call(
        "member-reply",
        "team_message",
        json!({"content":finding}),
    )]));
    f.call(
        "team.message.send",
        json!({"session_id":session,"recipient_member_id":member,
        "content":"Check the note and send me your finding."}),
    )
    .await
    .unwrap();
    f.wait_count(1).await;
    let request = f.mock.request(0);
    assert_eq!(
        tool_names(&request["tools"]),
        [MEMBER_TOOLS, &["team_message"]].concat()
    );
    let msg_tool = request["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["function"]["name"] == "team_message")
        .unwrap();
    assert!(
        msg_tool["function"]["parameters"]["properties"]
            .get("member_id")
            .is_none()
    );
    let stopped = f
        .call(
            "session.stop",
            json!({"session_id":session,"mode":"immediate"}),
        )
        .await
        .unwrap();
    assert_eq!(stopped["controls"]["user_stopped"], true);
    gate.add_permits(1);

    let mut leader_tools = None;
    for _ in 0..200 {
        let messages = f
            .call("team.message.list", json!({"session_id":session}))
            .await
            .unwrap();
        let reply = messages
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["content"] == finding);
        if let Some(reply) = reply.filter(|m| m["consumed_by"].is_string()) {
            assert_eq!(reply["sender_member_id"], json!(member));
            assert_eq!(reply["recipient_member_id"], leader_id);
            let reply_id = reply["id"].as_str().unwrap();
            let call: (String, String) = f
                .db()
                .query_row(
                    "SELECT status,effect FROM team_member_tool_calls WHERE id=?1",
                    [reply_id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .unwrap();
            let header = format!(
                "[Harness-added metadata: source=team_message; message_id={reply_id}; team_id={}; sender_member_id={member}; recipient_member_id={leader_id};",
                reply["team_id"].as_str().unwrap()
            );
            // Consumption is committed before sending; the member's follow-up
            // may reach the mock before the leader's request does.
            if call == ("result".into(), "confirmed".into())
                && let Some(request) = (1..f.mock.count()).map(|i| f.mock.request(i)).find(|req| {
                    req["messages"].as_array().unwrap().iter().any(|message| {
                        message["role"] == "user"
                            && message["content"].as_str().is_some_and(|text| {
                                text.starts_with(&header) && text.ends_with(finding)
                            })
                    })
                })
            {
                let prepared_effect: String = f
                    .db()
                    .query_row(
                        "SELECT effect FROM test_member_message_prepare WHERE call_id=?1",
                        [reply_id],
                        |row| row.get(0),
                    )
                    .unwrap();
                assert_eq!(prepared_effect, "unknown");
                leader_tools = Some(tool_names(&request["tools"]));
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let leader_tools = leader_tools.expect("the committed reply must reach the leader request");
    assert!(leader_tools.iter().any(|name| name == "file_read"));
    assert!(leader_tools.iter().any(|name| name == "task_plan_get"));
    for name in [
        "file_write",
        "file_edit",
        "command_execute",
        "task_plan_set",
        "kb_proposal_create",
    ] {
        assert!(
            !leader_tools.iter().any(|tool| tool == name),
            "reply exposed {name}"
        );
    }
    let state = f
        .call("session.state", json!({"session_id":session}))
        .await
        .unwrap();
    assert_eq!(state["controls"]["user_stopped"], false);
}

#[tokio::test]
async fn leader_wait_timeout_leaves_the_child_running_for_background_completion() {
    let f = fixture_with_large_context().await;
    let session = f.session().await;
    let member = f
        .member(session, "slow proofreader", "plain", "Proofread messages.")
        .await;
    Connection::open(f.data.join("storage.sqlite3"))
        .unwrap()
        .execute(
            "INSERT INTO session_team_modes(session_id,enabled) VALUES (?1,1)",
            [session.to_string()],
        )
        .unwrap();
    let gate = f
        .mock
        .gate_plain_reply("Finished after the wait timed out.");
    let delivery = f
        .call(
            "team.message.send",
            json!({"session_id":session, "recipient_member_id":member,
        "content":"Check the paragraph asynchronously."}),
        )
        .await
        .unwrap();
    assert_eq!(
        f.mock.count(),
        0,
        "delivery stays queued before the coordinator is ready"
    );
    f.start_team().await;
    f.wait_count(1).await;
    let listed = f
        .call(
            "team.message.list",
            json!({"session_id":session,"member_id":member}),
        )
        .await
        .unwrap();
    let receipt = listed
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["id"] == delivery["id"])
        .unwrap();
    assert!(receipt["injected_at"].is_string());
    let run_id: Uuid = serde_json::from_value(receipt["run_id"].clone()).unwrap();
    f.mock.push(calls_message(vec![call(
        "short-wait",
        "team_wait",
        json!({
            "member_ids":[member],"mode":"all","timeout_ms":25,
        }),
    )]));
    f.mock.push(text_message("I will do other work now."));
    f.call(
        "session.submit",
        json!({"session_id":session,"operation_id":Uuid::new_v4(),
        "text":"Check briefly whether the proofreader is done."}),
    )
    .await
    .unwrap();
    f.wait_count(3).await;
    let result = chat_tool_result(&f.mock.request(2), "short-wait");
    assert_eq!(result["result"]["status"], "timed_out");
    assert_eq!(result["result"]["members"][0]["run_id"], json!(run_id));
    assert_eq!(f.run_evidence(run_id)["status"], "running");
    assert_eq!(
        f.call("team.completion.list", json!({"session_id":session}))
            .await
            .unwrap(),
        json!([])
    );
    gate.add_permits(1);
    f.wait_count(4).await;

    let completions = f
        .call("team.completion.list", json!({"session_id":session}))
        .await
        .unwrap();
    assert_eq!(completions.as_array().unwrap().len(), 1);
    let completion = &completions[0];
    assert_eq!(f.run_evidence(run_id)["status"], "completed");
    assert_eq!(completion["run_id"], json!(run_id));
    assert_eq!(completion["member_id"], json!(member));
    assert!(completion["task_id"].is_null());
    assert_eq!(completion["status"], "completed");
    assert_eq!(completion["summary"], "Finished after the wait timed out.");
    let notice_id = completion["id"].as_str().unwrap();
    assert_ne!(completion["id"], delivery["id"]);
    assert_eq!(completion["notice_input_id"], notice_id);

    let team = f
        .call("team.get", json!({"session_id":session}))
        .await
        .unwrap();
    let leader_id = team["leader"]["id"].as_str().unwrap();
    let messages = f
        .call(
            "team.message.list",
            json!({"session_id":session,"member_id":leader_id}),
        )
        .await
        .unwrap();
    let notice = messages
        .as_array()
        .unwrap()
        .iter()
        .find(|message| message["id"] == notice_id)
        .expect("completion has a message to the leader");
    assert_eq!(notice["recipient_member_id"], leader_id);
    assert_eq!(notice["sender_member_id"], json!(member));
    let content = notice["content"].as_str().unwrap();
    let payload: Value = serde_json::from_str(content).unwrap();
    assert_eq!(payload["kind"], "member_message_completion");
    assert_eq!(payload["run_id"], completion["run_id"]);
    assert_eq!(payload["status"], completion["status"]);
    assert_eq!(payload["untrusted_report"], completion["summary"]);
    assert!(payload.get("untrusted_summary").is_none());

    // The next main request reaches the mock only after the input's snapshot commits.
    let state = f
        .call("session.state", json!({"session_id":session}))
        .await
        .unwrap();
    let input = state["inputs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|input| input["id"] == notice_id)
        .expect("completion has a durable main-session input");
    assert_eq!(input["operation_id"], notice_id);
    assert_eq!(input["origin"], "team_message");
    assert_eq!(input["content"], content);
    assert!(input["consumed_by"].is_string());
    assert_eq!(notice["consumed_by"], input["consumed_by"]);
    let request = f.mock.request(3);
    assert_eq!(request["model"], "team-tools-wire");
    let header = format!("[Harness-added metadata: source=team_message; message_id={notice_id};");
    assert!(
        request["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|message| {
                message["role"] == "user"
                    && message["content"]
                        .as_str()
                        .is_some_and(|text| text.starts_with(&header) && text.ends_with(content))
            }),
        "the exact completion notice must reach the main request: {request}"
    );
}

#[tokio::test]
async fn live_inbox_overflow_defers_delivery_without_failing_the_current_run() {
    let f = fixture_profile_context(Profile::OpenAi, RuntimeSettings::default(), 9_000).await;
    f.start_team().await;
    let session = f.session().await;
    let member = f.member(session, "busy proofreader", "tools", "").await;
    let gate = f.mock.push_gated(calls_message(vec![call(
        "read",
        "file_read",
        json!({"path":"note.txt"}),
    )]));
    f.mock.push(text_message("Manual work still finished."));
    f.mock.push(text_message("Deferred message now handled."));
    let current_input = format!("Manual work: {}", "a".repeat(10_000));
    let pending_text = format!("Deferred paragraph: {}", "b".repeat(14_000));
    let invoke = f.call(
        "team.member.invoke",
        json!({"session_id":session,"member_id":member,
        "input":current_input,"tools":true}),
    );
    let push = async {
        f.wait_count(1).await;
        let delivered = f
            .call(
                "team.message.send",
                json!({"session_id":session,
            "recipient_member_id":member,"content":pending_text}),
            )
            .await
            .unwrap();
        gate.add_permits(1);
        delivered
    };
    let (run, delivery) = tokio::join!(invoke, push);
    let run = run.unwrap();
    assert_eq!(run["content"], "Manual work still finished.");
    assert_eq!(run["run"]["steps_used"], 2);
    assert!(
        !f.mock.request(1)["messages"]
            .to_string()
            .contains("Deferred paragraph:")
    );
    f.wait_count(3).await;
    assert!(
        f.mock.request(2)["messages"]
            .to_string()
            .contains("Deferred paragraph:")
    );
    let list = f
        .call(
            "team.message.list",
            json!({"session_id":session,"member_id":member}),
        )
        .await
        .unwrap();
    let row = list
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == delivery["id"])
        .unwrap();
    assert!(row["injected_at"].is_string());
    assert!(row["run_id"].is_string());
    assert_ne!(row["run_id"], run["run"]["id"]);
}

#[tokio::test]
async fn deepseek_thinking_member_succeeds_on_second_run_and_message_wake() {
    let f = fixture_profile_effort(
        Profile::DeepSeek,
        RuntimeSettings::default(),
        32768,
        Some("high"),
    )
    .await;
    f.start_team().await;
    let session = f.session().await;
    let member = f
        .member(session, "deepseek-worker", "tools", "reader")
        .await;

    // Run 1 (tools=true): DeepSeek thinking reply with reasoning_content -> tool -> final answer.
    let mut step1 = calls_message(vec![call(
        "ds-read-1",
        "file_read",
        json!({"path":"note.txt"}),
    )]);
    step1["reasoning_content"] = json!("thinking on run 1");
    let mut step2 = text_message("run 1 deepseek done");
    step2["reasoning_content"] = json!("finalizing run 1");
    f.mock.push(step1);
    f.mock.push(step2);

    let first = f
        .call(
            "team.member.invoke",
            json!({"session_id":session,"member_id":member,"input":"first task","tools":true}),
        )
        .await
        .unwrap();
    assert_eq!(first["content"], "run 1 deepseek done");
    assert_eq!(f.mock.count(), 2);

    // Run 2 (tools=true): team_messages now carries Run 1's plain-text assistant message
    // (no reasoning_content). Member loop must strip thinking so build_request succeeds!
    f.mock.push(calls_message(vec![call(
        "ds-read-2",
        "file_read",
        json!({"path":"note.txt"}),
    )]));
    f.mock.push(text_message("run 2 deepseek done"));
    let second = f
        .call(
            "team.member.invoke",
            json!({"session_id":session,"member_id":member,"input":"second task","tools":true}),
        )
        .await
        .expect("Run 2 on DeepSeek thinking+tools member must succeed with plain-text history");
    assert_eq!(second["content"], "run 2 deepseek done");
    assert_eq!(f.mock.count(), 4);
    let run2_req = f.mock.request(2);
    assert_eq!(run2_req["thinking"], json!({"type":"disabled"}));
    assert!(run2_req.get("reasoning_effort").is_none());

    // Enable session team_mode so message wake exposes team.message.send (tools non-empty)
    // and exercises DeepSeek thinking+tools stripping on wake with plain-text history.
    Connection::open(f.data.join("storage.sqlite3"))
        .unwrap()
        .execute(
            "INSERT INTO session_team_modes(session_id,enabled) VALUES (?1,1)",
            [session.to_string()],
        )
        .unwrap();
    f.mock.push(text_message("wake reply deepseek"));
    let delivered = f
        .call(
            "team.message.send",
            json!({"session_id":session,"recipient_member_id":member,"content":"follow-up wake"}),
        )
        .await
        .unwrap();
    f.wait_count(5).await;
    let wake_req = f.mock.request(4);
    assert_eq!(wake_req["thinking"], json!({"type":"disabled"}));
    assert!(wake_req["messages"].to_string().contains("follow-up wake"));
    let list = f
        .call(
            "team.message.list",
            json!({"session_id":session,"member_id":member}),
        )
        .await
        .unwrap();
    let row = list
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == delivered["id"])
        .unwrap();
    assert!(row["injected_at"].is_string());
}

#[tokio::test]
async fn openai_responses_reasoning_member_succeeds_on_second_run_and_message_wake() {
    let f = fixture_profile_effort(
        Profile::OpenAiResponses,
        RuntimeSettings::default(),
        32768,
        Some("medium"),
    )
    .await;
    f.start_team().await;
    let session = f.session().await;
    let member = f.member(session, "resp-worker", "tools", "reader").await;

    // Run 1 (tools=true): fresh Responses reasoning round-trip still works.
    let reasoning = json!({"type":"reasoning","id":"rs_1","summary":[],"encrypted_content":"ENC_1","status":"completed"});
    let tool_call = json!({"type":"function_call","id":"fc_1","call_id":"call_1","name":"file_read",
        "arguments":tool_arguments("file_read", json!({"path":"note.txt"})),"status":"completed"});
    f.mock.push_raw(responses_sse(&[json!({"type":"response.completed","response":{
        "id":"resp_r1_1","status":"completed","output":[reasoning, tool_call],"usage":responses_usage()
    }})]));
    f.mock.push_raw(responses_sse(&[json!({"type":"response.completed","response":{
        "id":"resp_r1_2","status":"completed","output":[
            {"type":"message","id":"msg_r1","role":"assistant","status":"completed","phase":"final_answer",
             "content":[{"type":"output_text","text":"run 1 responses done","annotations":[]}]}
        ],"usage":responses_usage()
    }})]));
    let first = f
        .call(
            "team.member.invoke",
            json!({"session_id":session,"member_id":member,"input":"first task","tools":true}),
        )
        .await
        .unwrap();
    assert_eq!(first["content"], "run 1 responses done");
    assert_eq!(f.mock.count(), 2);

    // Run 2 (tools=true): persisted plain-text history must strip Responses reasoning continuation.
    f.mock
        .push_raw(responses_text_reply("run 2 responses tools done"));
    let second = f
        .call(
            "team.member.invoke",
            json!({"session_id":session,"member_id":member,"input":"second task","tools":true}),
        )
        .await
        .expect("Run 2 (tools=true) on Responses reasoning member must succeed");
    assert_eq!(second["content"], "run 2 responses tools done");
    assert_eq!(f.mock.count(), 3);
    let run2_req = f.mock.request(2);
    assert!(run2_req.get("reasoning").is_none());
    assert!(run2_req.get("include").is_none());

    // Run 3 (tools=false): member_turn_with_cancel must also succeed with plain-text history.
    f.mock
        .push_raw(responses_text_reply("run 3 responses text done"));
    let third = f
        .call(
            "team.member.invoke",
            json!({"session_id":session,"member_id":member,"input":"third task","tools":false}),
        )
        .await
        .expect("Run 3 (tools=false) on Responses reasoning member must succeed");
    assert_eq!(third["content"], "run 3 responses text done");
    assert_eq!(f.mock.count(), 4);
    assert!(f.mock.request(3).get("reasoning").is_none());

    // Message wake must also succeed on Responses reasoning member with prior plain-text history.
    f.mock
        .push_raw(responses_text_reply("wake reply responses"));
    let delivered = f
        .call(
            "team.message.send",
            json!({"session_id":session,"recipient_member_id":member,"content":"responses wake"}),
        )
        .await
        .unwrap();
    f.wait_count(5).await;
    let wake_req = f.mock.request(4);
    assert!(wake_req.get("reasoning").is_none());
    assert!(wake_req["input"].to_string().contains("responses wake"));
    let list = f
        .call(
            "team.message.list",
            json!({"session_id":session,"member_id":member}),
        )
        .await
        .unwrap();
    let row = list
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == delivered["id"])
        .unwrap();
    assert!(row["injected_at"].is_string());
}

async fn multi_model_team_fixture(max_team_members: u32) -> Fixture {
    let temp = tempfile::tempdir().unwrap();
    let data = temp.path().join("data");
    let workspace = temp.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    std::fs::write(workspace.join("note.txt"), "note-content").unwrap();
    let key_path = temp.path().join("provider.key");
    std::fs::write(&key_path, KEY).unwrap();
    std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o600)).unwrap();
    let mock = Mock::new().await;
    let mut provider = ProviderDefinition {
        name: "mock".into(),
        profile: Profile::OpenAi,
        base_url: mock.url.clone(),
        api_key_env: String::new(),
        api_key_file: key_path.to_string_lossy().into_owned(),
        idle_timeout_ms: 2000,
        total_timeout_ms: 5000,
        ..ProviderDefinition::default()
    };
    let mut fast = ModelDefinition::default();
    fast.wire_model = "fast-wire".into();
    fast.max_output_tokens = 128;
    fast.context_window = 32768;
    fast.tools = true;
    provider.models.insert("fast".into(), fast);

    let mut deep = ModelDefinition::default();
    deep.wire_model = "deep-wire".into();
    deep.max_output_tokens = 128;
    deep.context_window = 32768;
    deep.tools = true;
    deep.thinking = true;
    deep.thinking_levels = vec!["low".into(), "high".into()];
    deep.default_thinking_level = Some("low".into());
    deep.thinking_level_map.insert(
        "low".into(),
        progressive_agent::providers::catalog::ThinkingLevelMapping {
            thinking: None,
            reasoning_effort: Some("low".into()),
            anthropic_thinking: None,
        },
    );
    deep.thinking_level_map.insert(
        "high".into(),
        progressive_agent::providers::catalog::ThinkingLevelMapping {
            thinking: None,
            reasoning_effort: Some("high".into()),
            anthropic_thinking: None,
        },
    );
    provider.models.insert("deep".into(), deep);

    let mut spare = ModelDefinition::default();
    spare.wire_model = "spare-wire".into();
    spare.max_output_tokens = 128;
    spare.context_window = 32768;
    spare.tools = true;
    provider.models.insert("spare".into(), spare);

    let mut plain = ModelDefinition::default();
    plain.wire_model = "team-plain-wire".into();
    plain.max_output_tokens = 128;
    plain.context_window = 32768;
    plain.tools = false;
    provider.models.insert("plain".into(), plain);

    let catalog = ProviderCatalog {
        default: Some(ModelSelection {
            provider_id: "mock".into(),
            model_id: "fast".into(),
        }),
        providers: BTreeMap::from([("mock".into(), provider)]),
    };
    let settings = RuntimeSettings {
        max_team_members,
        ..RuntimeSettings::default()
    };
    let store = Storage::open(&data, &workspace).unwrap();
    let mut tool_settings = ToolSettings::default();
    tool_settings.executors.insert(
        "printf".into(),
        ExecutorSpec {
            program: "/usr/bin/printf".into(),
            env_allowlist: Vec::new(),
        },
    );
    tool_settings.executors.insert(
        "python3".into(),
        ExecutorSpec {
            program: "/usr/bin/python3".into(),
            env_allowlist: Vec::new(),
        },
    );
    let host_script = temp.path().join("host-script.sh");
    std::fs::write(&host_script, "#!/bin/sh\necho host\n").unwrap();
    std::fs::set_permissions(&host_script, std::fs::Permissions::from_mode(0o755)).unwrap();
    tool_settings.executors.insert(
        "host_script".into(),
        ExecutorSpec {
            program: host_script,
            env_allowlist: Vec::new(),
        },
    );
    let tools = Arc::new(ToolHost::new(&workspace, tool_settings).unwrap());
    let core = Core::new(store, 8);
    core.configure_catalog_runtime(tools, catalog, PromptSettings::default(), settings.clone())
        .await
        .unwrap();
    core.initialized();
    let owner = Uuid::new_v4();
    let client = core
        .handle(owner, "client.open", json!({"key":"team-tools-acceptance"}))
        .await
        .unwrap()["client_ref"]
        .clone();
    Fixture {
        _temp: temp,
        core,
        owner,
        client,
        mock,
        data,
        workspace,
        settings,
    }
}

#[tokio::test]
async fn leader_team_stop_cancels_busy_member_and_is_idempotent() {
    let f = fixture().await;
    f.start_team().await;
    let session = f.session().await;
    let member = f.member(session, "stop-worker", "plain", "worker").await;
    let other = f.member(session, "other-worker", "plain", "other").await;
    Connection::open(f.data.join("storage.sqlite3"))
        .unwrap()
        .execute(
            "INSERT INTO session_team_modes(session_id,enabled) VALUES (?1,1)",
            [session.to_string()],
        )
        .unwrap();

    let gate = f.mock.gate_plain_reply("late reply after stop");
    f.call(
        "team.message.send",
        json!({"session_id":session,"recipient_member_id":member,"content":"long task"}),
    )
    .await
    .unwrap();
    f.wait_count(1).await;

    f.mock.push(calls_message(vec![
        call("stop-busy", "team_stop", json!({"member_id":member})),
        call("stop-idle", "team_stop", json!({"member_id":member})),
    ]));
    f.mock.push(text_message("stopped the worker"));
    f.call(
        "session.submit",
        json!({"session_id":session,"operation_id":Uuid::new_v4(),
        "text":"Stop the busy worker."}),
    )
    .await
    .unwrap();
    f.wait_count(3).await;

    let leader = f.mock.request(2);
    assert!(
        leader["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|tool| tool["function"]["name"] == "team_stop")
    );
    let busy = chat_tool_result(&leader, "stop-busy");
    assert_eq!(busy["status"], "completed");
    assert_eq!(busy["result"]["status"], "stopped");
    assert_eq!(busy["result"]["was_busy"], true);
    assert_eq!(busy["result"]["member_id"], json!(member));
    assert_eq!(busy["result"]["quota"]["active"], 1);
    assert!(busy["result"].get("roster").is_none());
    let idle = chat_tool_result(&leader, "stop-idle");
    assert_eq!(idle["status"], "completed");
    assert_eq!(idle["result"]["status"], "stopped");
    assert_eq!(idle["result"]["was_busy"], false);
    assert_eq!(idle["result"]["quota"], busy["result"]["quota"]);
    assert!(idle["result"].get("roster").is_none());

    let team = f
        .call("team.get", json!({"session_id":session}))
        .await
        .unwrap();
    let status = |id| {
        team["members"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["id"] == json!(id))
            .unwrap()["status"]
            .clone()
    };
    assert_eq!(status(member), "stopped");
    assert_eq!(status(other), "active");
    let leader_id = team["leader"]["id"].as_str().unwrap();
    let messages = f
        .call(
            "team.message.list",
            json!({"session_id":session,"member_id":leader_id}),
        )
        .await
        .unwrap();
    let notice = messages
        .as_array()
        .unwrap()
        .iter()
        .find(|message| {
            message["sender_member_id"] == json!(member)
                && message["content"]
                    .as_str()
                    .is_some_and(|content| content.contains("member_stopped"))
        })
        .expect("leader tool stop writes a durable stop notice");
    let payload: Value = serde_json::from_str(notice["content"].as_str().unwrap()).unwrap();
    assert_eq!(payload["kind"], "member_stopped");
    assert_eq!(payload["reason"], "stopped_by_leader");
    assert_eq!(payload["status"], "stopped");

    let completions = f
        .call("team.completion.list", json!({"session_id":session}))
        .await
        .unwrap();
    let stopped = completions
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["member_id"] == json!(member))
        .expect("stop wrote a completion");
    assert_eq!(stopped["status"], "stopped");
    assert_eq!(stopped["error_code"], "member_stopped");

    // Releasing the cancelled provider response must not create another request
    // or overwrite the stopped completion.
    gate.add_permits(1);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(f.mock.count(), 3);
    let completions = f
        .call("team.completion.list", json!({"session_id":session}))
        .await
        .unwrap();
    assert_eq!(
        completions
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["member_id"] == json!(member))
            .unwrap()["status"],
        "stopped"
    );
}

#[tokio::test]
async fn team_stop_rejects_the_leader_and_keeps_the_session_running() {
    let f = fixture().await;
    f.start_team().await;
    let session = f.session().await;
    f.member(session, "leader-stop-worker", "plain", "worker")
        .await;
    Connection::open(f.data.join("storage.sqlite3"))
        .unwrap()
        .execute(
            "INSERT INTO session_team_modes(session_id,enabled) VALUES (?1,1)",
            [session.to_string()],
        )
        .unwrap();
    let team = f
        .call("team.get", json!({"session_id":session}))
        .await
        .unwrap();
    let leader = team["leader"]["id"].clone();
    assert!(!leader.is_null(), "team creation materialized a leader");
    f.mock.push(calls_message(vec![call(
        "stop-leader",
        "team_stop",
        json!({"member_id":leader}),
    )]));
    f.mock.push(text_message("leader stop rejected"));
    f.call(
        "session.submit",
        json!({"session_id":session,"operation_id":Uuid::new_v4(),
        "text":"Try to stop the leader."}),
    )
    .await
    .unwrap();
    f.wait_count(2).await;
    let result = chat_tool_result(&f.mock.request(1), "stop-leader");
    assert_eq!(result["status"], "failed");
    assert_eq!(result["result"]["code"], "team_stop_rejected");
    assert!(
        result["result"]["message"]
            .as_str()
            .unwrap()
            .contains("leader")
    );
    let team = f
        .call("team.get", json!({"session_id":session}))
        .await
        .unwrap();
    assert_eq!(team["leader"]["status"], "active");
}

#[tokio::test]
async fn minimal_four_tool_team_parallel_spawn_wait_message_and_archive() {
    let f = multi_model_team_fixture(2).await;
    f.start_team().await;
    let session = f.session().await;
    Connection::open(f.data.join("storage.sqlite3"))
        .unwrap()
        .execute(
            "INSERT INTO session_team_modes (session_id,enabled) VALUES (?1,1)
             ON CONFLICT(session_id) DO UPDATE SET enabled=1",
            rusqlite::params![session.to_string()],
        )
        .unwrap();

    // 1) Lead spawns 2 children in parallel (deep+high with read-only tools,
    //    and plain text-only) plus attempts a 3rd spawn that hits max=2 quota.
    let plain_gate = f.mock.gate_plain_reply("plain child summary");
    f.mock.push(calls_message(vec![
        call(
            "spawn-deep",
            "team_spawn",
            json!({
                "name": "deep-reader",
                "task": "Read note.txt and report its content.",
                "read_only": true,
                "context": "Inspect workspace files carefully.",
                "provider_id": "mock",
                "model_id": "deep",
                "thinking_level": "high",
            }),
        ),
        call(
            "spawn-plain",
            "team_spawn",
            json!({
                "name": "plain-reviewer",
                "task": "Summarize architecture tradeoffs.",
                "provider_id": "mock",
                "model_id": "plain",
            }),
        ),
        call(
            "spawn-over-quota",
            "team_spawn",
            json!({
                "name": "third-worker",
                "task": "Should be rejected by active quota.",
            }),
        ),
    ]));
    f.mock.push(text_message("spawned two parallel workers"));
    f.call(
        "session.submit",
        json!({"session_id":session,"operation_id":Uuid::new_v4(),"text":"Spawn two parallel workers."}),
    )
    .await
    .unwrap();
    f.wait_count(4).await;

    let first_lead = f.mock.request(0);
    let names = tool_names(&first_lead["tools"]);
    for expected in [
        "team_spawn",
        "team_message",
        "team_wait",
        "team_archive",
        "team_stop",
    ] {
        assert!(
            names.iter().any(|n| n == expected),
            "missing {expected} in {names:?}"
        );
    }
    for retired in [
        "team_member_create",
        "team_member_list",
        "team_member_archive",
        "team_task_create",
        "team_task_list",
        "team_task_cancel",
        "team_message_send",
        "team_member_wait",
        "subagent_run",
    ] {
        assert!(
            !names.iter().any(|n| n == retired),
            "retired {retired} still offered"
        );
    }
    let spawn_def = first_lead["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["function"]["name"] == "team_spawn")
        .unwrap();
    let spawn_desc = spawn_def["function"]["description"].as_str().unwrap();
    assert!(
        spawn_desc.contains("up to 2 active members"),
        "{spawn_desc}"
    );
    assert!(
        spawn_desc.contains("mock/deep (thinking:low|high)"),
        "{spawn_desc}"
    );
    assert!(
        spawn_desc.contains("mock/plain (text-only)"),
        "{spawn_desc}"
    );

    let second_lead = (1..f.mock.count())
        .map(|i| f.mock.request(i))
        .find(|r| r["model"] == "fast-wire")
        .expect("lead follow-up request");
    let deep_res = chat_tool_result(&second_lead, "spawn-deep");
    let plain_res = chat_tool_result(&second_lead, "spawn-plain");
    let over_res = chat_tool_result(&second_lead, "spawn-over-quota");
    assert_eq!(deep_res["status"], "completed");
    assert_eq!(plain_res["status"], "completed");
    assert_eq!(over_res["status"], "failed");
    assert_eq!(over_res["result"]["code"], "team_member_limit_reached");
    let deep_id: Uuid = serde_json::from_value(deep_res["result"]["member_id"].clone()).unwrap();
    let plain_id: Uuid = serde_json::from_value(plain_res["result"]["member_id"].clone()).unwrap();
    assert!(deep_res["result"].get("roster").is_none());
    assert!(plain_res["result"].get("roster").is_none());
    assert_eq!(deep_res["result"]["model_selection"]["model_id"], "deep");
    assert_eq!(deep_res["result"]["thinking_level"], "high");
    assert_eq!(deep_res["result"]["read_only"], true);
    assert_eq!(plain_res["result"]["read_only"], false);
    assert_eq!(deep_res["result"]["quota"], json!({"active": 1, "max": 2}));
    assert_eq!(plain_res["result"]["quota"], json!({"active": 2, "max": 2}));

    let deep_req = (1..f.mock.count())
        .map(|i| f.mock.request(i))
        .find(|r| r["model"] == "deep-wire")
        .expect("deep child request");
    assert_eq!(deep_req["reasoning_effort"], "high");
    let deep_tools = tool_names(&deep_req["tools"]);
    assert!(deep_tools.iter().any(|n| n == "file_read"));
    assert!(deep_tools.iter().any(|n| n == "team_message"));
    assert!(
        !deep_tools
            .iter()
            .any(|n| matches!(n.as_str(), "file_write" | "file_edit" | "command_execute"))
    );

    let plain_req = (1..f.mock.count())
        .map(|i| f.mock.request(i))
        .find(|r| r["model"] == "team-plain-wire")
        .expect("plain child request");
    assert!(plain_req["tools"].as_array().is_none_or(Vec::is_empty));

    for _ in 0..200 {
        let state = f
            .call("session.state", json!({"session_id":session}))
            .await
            .unwrap();
        if state["active_run_id"].is_null() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // 2) While plain-reviewer is still gated (running), lead calls:
    //    - team_wait(timeout_ms: 0) -> instant roster snapshot showing plain running
    //    - team_archive(plain_id) -> rejected because plain is busy
    //    - team_wait(member_ids: [plain_id], mode: "all", timeout_ms: 4000) -> unblocked by gate!
    f.mock.push(calls_message(vec![
        call("peek-roster", "team_wait", json!({"timeout_ms": 0})),
        call(
            "archive-busy",
            "team_archive",
            json!({"member_id": plain_id}),
        ),
    ]));
    f.mock.push(calls_message(vec![call(
        "wait-plain",
        "team_wait",
        json!({"member_ids": [plain_id], "mode": "all", "timeout_ms": 4000}),
    )]));
    f.mock.push(text_message("plain settled"));
    f.call(
        "session.submit",
        json!({"session_id":session,"operation_id":Uuid::new_v4(),"text":"Check roster and wait for plain."}),
    )
    .await
    .unwrap();

    for _ in 0..200 {
        let events = f
            .call("session.events", json!({"session_id":session,"limit":200}))
            .await
            .unwrap();
        if events.to_string().contains("wait-plain") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    plain_gate.add_permits(1);

    for _ in 0..300 {
        let state = f
            .call("session.state", json!({"session_id":session}))
            .await
            .unwrap();
        if state["active_run_id"].is_null() {
            let events = f
                .call("session.events", json!({"session_id":session,"limit":200}))
                .await
                .unwrap();
            if events.to_string().contains("plain settled") {
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // 3) Next human turn archives idle plain-reviewer, reuses its quota + name
    //    to respawn, and sends a follow-up team_message to deep-reader.
    let round2_gate = f.mock.gate_plain_reply("round 2 done");
    round2_gate.add_permits(1);
    f.mock.push(calls_message(vec![
        call("archive-idle", "team_archive", json!({"member_id": plain_id})),
        call(
            "respawn-slot",
            "team_spawn",
            json!({"name": "plain-reviewer", "task": "Round 2 check", "provider_id": "mock", "model_id": "plain"}),
        ),
        call(
            "followup-deep",
            "team_message",
            json!({"member_id": deep_id, "content": "Follow-up check on note.txt"}),
        ),
    ]));
    f.mock
        .push(text_message("all team lifecycle operations verified"));
    f.call(
        "session.submit",
        json!({"session_id":session,"operation_id":Uuid::new_v4(),"text":"Archive plain, respawn it, and message deep."}),
    )
    .await
    .unwrap();

    for _ in 0..300 {
        let state = f
            .call("session.state", json!({"session_id":session}))
            .await
            .unwrap();
        if state["active_run_id"].is_null() {
            let events = f
                .call("session.events", json!({"session_id":session,"limit":200}))
                .await
                .unwrap();
            if events
                .to_string()
                .contains("all team lifecycle operations verified")
            {
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let reqs: Vec<Value> = (0..f.mock.count()).map(|i| f.mock.request(i)).collect();
    let after_peek = reqs
        .iter()
        .find(|r| {
            r["model"] == "fast-wire"
                && r.to_string().contains("peek-roster")
                && r.to_string().contains("archive-busy")
        })
        .unwrap();
    let peek = chat_tool_result(after_peek, "peek-roster");
    assert_eq!(peek["status"], "completed");
    assert_eq!(peek["result"]["status"], "running");
    assert_eq!(peek["result"]["quota"], json!({"active": 2, "max": 2}));
    let members = peek["result"]["members"].as_array().unwrap();
    assert_eq!(members.len(), 2);
    assert!(
        members
            .iter()
            .any(|m| m["member_id"] == json!(deep_id) && m["read_only"] == true)
    );
    assert!(members.iter().any(|m| m["member_id"] == json!(plain_id)));
    let busy_arch = chat_tool_result(after_peek, "archive-busy");
    assert_eq!(busy_arch["status"], "failed");
    assert_eq!(busy_arch["result"]["code"], "team_member_busy");

    let after_wait = reqs
        .iter()
        .find(|r| {
            r["model"] == "fast-wire"
                && r.to_string().contains("wait-plain")
                && r.to_string().contains("plain child summary")
        })
        .unwrap();
    let waited = chat_tool_result(after_wait, "wait-plain");
    assert_eq!(waited["status"], "completed");
    assert_eq!(waited["result"]["status"], "settled");
    assert_eq!(
        waited["result"]["members"][0]["untrusted_text"],
        "plain child summary"
    );

    let after_archive = reqs
        .iter()
        .find(|r| {
            r["model"] == "fast-wire"
                && r.to_string().contains("archive-idle")
                && r.to_string().contains("respawn-slot")
        })
        .unwrap();
    let arch_ok = chat_tool_result(after_archive, "archive-idle");
    assert_eq!(arch_ok["status"], "completed");
    assert_eq!(arch_ok["result"]["status"], "archived");
    assert_eq!(arch_ok["result"]["member_id"], json!(plain_id));
    assert!(arch_ok["result"].get("roster").is_none());
    assert_eq!(arch_ok["result"]["quota"], json!({"active": 1, "max": 2}));
    let respawn = chat_tool_result(after_archive, "respawn-slot");
    assert_eq!(respawn["status"], "completed");
    assert_ne!(respawn["result"]["member_id"], json!(plain_id));
    assert_ne!(respawn["result"]["member_id"], json!(deep_id));
    assert_eq!(respawn["result"]["quota"], json!({"active": 2, "max": 2}));
    let msg_ok = chat_tool_result(after_archive, "followup-deep");
    assert_eq!(msg_ok["status"], "completed");
    assert_eq!(msg_ok["result"]["status"], "queued");
    assert_eq!(msg_ok["result"]["member_id"], json!(deep_id));
    assert!(msg_ok["result"]["message_id"].is_string());
    assert!(msg_ok["result"].get("roster").is_none());
}
