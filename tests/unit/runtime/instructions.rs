//! Runtime vertical for H-01: frozen project instructions, rule-gate denial,
//! one approval, execution, read-back, final text, and replay/state freeze.
//!
//! This module is self-contained like the existing Responses/Anthropic vertical
//! tests: it owns its loopback Provider and only uses the public/test-visible
//! RuntimeService surface. It is expected to be wired by the runtime test
//! harness; the vertical does not read live rule files after a snapshot.

use super::*;
use crate::journal::{AssetRef, JournalEvent};
use crate::prompts::DEFAULT_SYSTEM_PROMPT;
use crate::providers::chat::{ChatClient, Profile, ProviderConfig};
use crate::runtime::{RuntimeService, RuntimeSettings};
use crate::storage::Storage;
use crate::tools::{ExecutorSpec, ToolSettings};
use axum::{Json, Router, extract::State, response::IntoResponse, routing::post};
use sha2::Sha256;
use std::collections::{BTreeMap, VecDeque};
use std::path::PathBuf;
use std::time::Duration;

const USER_RULE: &str = "USER PRIORITY RULE: current explicit user message wins.\n";
const ROOT_V1: &str = "ROOT RULE V1: root project convention.\n";
const ROOT_V2: &str = "ROOT RULE V2: updated root convention.\n";
const ROOT_V3: &str = "ROOT RULE V3: must never enter an old request.\n";
const NESTED_RULE: &str = "NESTED RULE V1: nested directory convention.\n";
const NESTED_RULE_V3: &str = "NESTED RULE V2: must never enter an old request.\n";
const DEEP_RULE: &str = "DEEP RULE V1: deeper directory convention.\n";
const DEEP_RULE_V3: &str = "DEEP RULE V2: must never enter an old request.\n";
const TARGET: &str = "nested/deep/out.txt";

const PRIORITY: &str = "current explicit user message has highest priority";
const DEPTH: &str = "more specific directory sections appear later";
const NO_PERMISSION: &str = "never tool permission";

type Reply = (u16, Value);

#[derive(Clone)]
struct Mock {
    replies: Arc<Mutex<VecDeque<Reply>>>,
    requests: Arc<Mutex<Vec<Value>>>,
    delay: Arc<Mutex<Option<Duration>>>,
}

async fn mock_chat(State(mock): State<Mock>, Json(body): Json<Value>) -> axum::response::Response {
    mock.requests.lock().unwrap().push(body);
    let delay = *mock.delay.lock().unwrap();
    if let Some(delay) = delay {
        tokio::time::sleep(delay).await;
    }
    let (status, message) = mock
        .replies
        .lock()
        .unwrap()
        .pop_front()
        .unwrap_or_else(|| text("scripted fallback"));
    if status != 200 {
        return (
            axum::http::StatusCode::from_u16(status).unwrap(),
            "mock error",
        )
            .into_response();
    }
    let mut delta = message;
    let finish = if let Some(calls) = delta.get_mut("tool_calls").and_then(Value::as_array_mut) {
        for (index, call) in calls.iter_mut().enumerate() {
            call["index"] = json!(index);
        }
        "tool_calls"
    } else {
        "stop"
    };
    let event = json!({"id":"mock","model":"runtime-test","choices":[{"index":0,"delta":delta,"finish_reason":finish}],
        "usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}});
    (
        [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
        format!("data: {event}\n\ndata: [DONE]\n\n"),
    )
        .into_response()
}

struct Fixture {
    _temp: tempfile::TempDir,
    workspace: PathBuf,
    runtime: Arc<RuntimeService>,
    session: Uuid,
    mock: Mock,
    server: tokio::task::JoinHandle<()>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.runtime.shutdown();
        self.server.abort();
    }
}

async fn fixture(replies: Vec<Reply>, settings: RuntimeSettings) -> Fixture {
    fixture_with_tools(replies, settings, ToolSettings::default()).await
}

async fn fixture_with_tools(
    replies: Vec<Reply>,
    settings: RuntimeSettings,
    tool_settings: ToolSettings,
) -> Fixture {
    let mock = Mock {
        replies: Arc::new(Mutex::new(replies.into())),
        requests: Arc::new(Mutex::new(Vec::new())),
        delay: Arc::new(Mutex::new(None)),
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let app = Router::new()
        .route("/chat/completions", post(mock_chat))
        .with_state(mock.clone());
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let (temp, workspace, store, tools, session) = tokio::task::spawn_blocking(|| {
        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let mut store = Storage::open(&temp.path().join("data"), &workspace).unwrap();
        let session = store
            .create_session(Uuid::new_v4(), "instruction vertical")
            .unwrap()
            .id;
        let tools = ToolHost::new(&workspace, tool_settings).unwrap();
        (
            temp,
            workspace,
            Arc::new(Mutex::new(store)),
            Arc::new(tools),
            session,
        )
    })
    .await
    .unwrap();
    let config = ProviderConfig {
        profile: Profile::OpenAi,
        base_url: format!("http://{address}"),
        model: "runtime-test".into(),
        max_output_tokens: 128,
        total_timeout_ms: 3000,
        idle_timeout_ms: 2000,
        ..ProviderConfig::default()
    };
    let client =
        Arc::new(ChatClient::new(config.clone(), "loopback-instructions-only".into()).unwrap());
    let (events, _) = broadcast::channel(256);
    let runtime = RuntimeService::new(store, tools, Some(client), Some(config), settings, events);
    runtime.recover().await.unwrap();
    Fixture {
        _temp: temp,
        workspace,
        runtime,
        session,
        mock,
        server,
    }
}

fn text(content: &str) -> Reply {
    (200, json!({"role":"assistant","content":content}))
}

fn wire_name(name: &str) -> &'static str {
    match name {
        "file.write" => "file_write",
        "file.read" => "file_read",
        "file.list" => "file_list",
        "file.edit" => "file_edit",
        "command.execute" => "command_execute",
        "job.start" => "job_start",
        "job.read" => "job_read",
        _ => "",
    }
}

fn calls(specs: &[(&str, &str, Value)]) -> Reply {
    (
        200,
        json!({"role":"assistant","content":null,"tool_calls":specs.iter().map(|(id,name,args)| {
            let mut args = args.clone();
            if let Some(fields) = args.as_object_mut() {
                fields.entry("description").or_insert(json!("Exercise project rule handling"));
            }
            json!({"id":id,"type":"function","function":{"name":wire_name(name),"arguments":args.to_string()}})
        }).collect::<Vec<_>>()}),
    )
}

async fn set_read_only(f: &Fixture) {
    let revision = f.runtime.session_configuration(f.session).await.unwrap()["revision"]
        .as_u64()
        .unwrap();
    f.runtime
        .set_permission_mode(
            f.session,
            Uuid::new_v4(),
            revision,
            crate::permission::PermissionMode::ReadOnly,
            false,
        )
        .await
        .unwrap();
}

async fn submit(f: &Fixture) {
    f.runtime.activate();
    f.runtime
        .submit(
            f.session,
            Uuid::new_v4(),
            "Fetch the project rules and edit the nested target.".into(),
        )
        .await
        .unwrap();
}

async fn done(f: &Fixture) {
    f.runtime.drain(Duration::from_secs(8)).await;
    assert!(
        f.runtime
            .lock()
            .sessions
            .get(&f.session)
            .unwrap()
            .owner
            .is_none(),
        "runner did not drain"
    );
    assert!(
        !f.runtime.poisoned.load(std::sync::atomic::Ordering::SeqCst),
        "runtime unexpectedly poisoned"
    );
}

async fn waiting(f: &Fixture, previous: Option<Uuid>) -> Uuid {
    waiting_within(f, previous, Duration::from_secs(5)).await
}

async fn waiting_within(f: &Fixture, previous: Option<Uuid>, timeout: Duration) -> Uuid {
    let mut events = f.runtime.events.subscribe();
    tokio::time::timeout(timeout, async {
        loop {
            let id = {
                let c = f.runtime.lock();
                c.sessions
                    .get(&f.session)
                    .and_then(|s| s.owner.as_ref())
                    .and_then(|o| o.waiting.as_ref())
                    .filter(|w| Some(w.id) != previous)
                    .map(|w| w.id)
            };
            if let Some(id) = id {
                return id;
            }
            let _ = events.recv().await;
        }
    })
    .await
    .expect("no approval arrived")
}

async fn events(f: &Fixture) -> Vec<JournalEvent> {
    f.runtime.history(f.session).await.unwrap()
}

async fn exists(path: PathBuf) -> bool {
    tokio::task::spawn_blocking(move || path.exists())
        .await
        .unwrap()
}

fn sha(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn asset_bytes(f: &Fixture, reference: &Value) -> Vec<u8> {
    let reference: AssetRef = serde_json::from_value(reference.clone()).unwrap();
    f.runtime
        .store
        .lock()
        .unwrap()
        .read_asset(&reference)
        .unwrap()
}

fn system_text(body: &Value) -> String {
    body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|message| message["role"] == "system")
        .and_then(|message| message["content"].as_str())
        .unwrap()
        .to_owned()
}

fn main_snapshots(history: &[JournalEvent]) -> Vec<&JournalEvent> {
    history
        .iter()
        .filter(|event| event.kind == "request.snapshot" && event.payload["purpose"] == "main")
        .collect()
}

fn sources(metadata: &Value) -> Vec<&Value> {
    metadata["sources"].as_array().unwrap().iter().collect()
}

fn source<'a>(metadata: &'a Value, path: &str) -> Option<&'a Value> {
    sources(metadata)
        .into_iter()
        .find(|source| source["path"] == path)
}

fn source_paths(metadata: &Value) -> Vec<String> {
    sources(metadata)
        .into_iter()
        .map(|source| source["path"].as_str().unwrap().to_owned())
        .collect()
}

fn scope_dirs(payload: &Value) -> Vec<Value> {
    payload["instruction_scopes"]
        .as_array()
        .cloned()
        .unwrap_or_default()
}

fn has_scope(payload: &Value, kind: &str, dir: &str) -> bool {
    scope_dirs(payload)
        .iter()
        .any(|scope| scope["kind"] == kind && scope["dir"] == dir)
}

fn instruction_text(f: &Fixture, snapshot: &JournalEvent) -> (Vec<u8>, String) {
    let bytes = asset_bytes(f, &snapshot.payload["project_instructions_asset"]);
    let text = String::from_utf8(bytes.clone()).unwrap();
    (bytes, text)
}

#[tokio::test]
async fn no_rule_files_leave_base_raw_prompt_byte_identical() {
    let f = fixture(vec![text("no rules")], RuntimeSettings::default()).await;
    submit(&f).await;
    done(&f).await;

    let history = events(&f).await;
    let snapshots = main_snapshots(&history);
    assert_eq!(snapshots.len(), 1);
    let snapshot = snapshots[0];

    assert_eq!(
        asset_bytes(&f, &snapshot.payload["prompt_asset"]),
        DEFAULT_SYSTEM_PROMPT.as_bytes()
    );
    let system = String::from_utf8(asset_bytes(&f, &snapshot.payload["system_asset"])).unwrap();
    assert!(!system.contains("[Harness instruction sources v1"));
    assert!(system.starts_with(DEFAULT_SYSTEM_PROMPT));
    assert_eq!(
        snapshot.payload["project_instructions"]["sources"],
        json!([])
    );
    assert_eq!(snapshot.payload["project_instructions"]["valid"], true);

    let state = f.runtime.state(f.session).await.unwrap();
    assert_eq!(state["project_instructions"]["available"], true);
    assert_eq!(
        state["project_instructions"]["source"],
        "last_main_request_snapshot"
    );
    assert_eq!(state["project_instructions"]["rendered"], "");
}

#[tokio::test]
async fn ssh_reconnect_allows_chat_but_cannot_confirm_a_write() {
    use crate::workspace_backend::{
        PluginWorkspaceBackend, RemoteConnectionState, WorkspaceLocation,
    };
    use pa_plugin_protocol::workspace::{HandshakeResult, protocol_version};

    let mut f = fixture(vec![], RuntimeSettings::default()).await;
    let (_, supervisor) = crate::workspace_backend::mock_remote_backend(&f._temp).await;
    let backend = Arc::new(PluginWorkspaceBackend::new(
        WorkspaceLocation::ssh("dev-box", "/srv/app").unwrap(),
        "ssh".into(),
        HandshakeResult {
            protocol: protocol_version(),
            backend_id: "ssh".into(),
            plugin_version: "0.1.0".into(),
            capabilities: vec!["fs".into()],
        },
        supervisor.clone(),
        &ToolSettings::default(),
    ));
    Arc::get_mut(&mut f.runtime).unwrap().backend = backend.clone();
    let (before, _) = super::instructions::load_for_prompt(&f.runtime, vec![])
        .await
        .unwrap();
    assert!(before.snapshot().valid && before.shown.is_empty());
    backend.set_connection_state(RemoteConnectionState::Connecting);
    let (chat, _) = super::instructions::load_for_prompt(&f.runtime, vec![])
        .await
        .unwrap();
    assert!(chat.snapshot().valid);
    let outcome = super::instructions::write_rejection_for_shown(
        &f.runtime,
        &[],
        &before.shown,
        &[crate::tools::InstructionScope {
            kind: crate::tools::InstructionScopeKind::Write,
            dir: "nested".into(),
        }],
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(outcome.result["code"], "remote_connecting");
    assert_eq!(outcome.effect, "none");
    supervisor.shutdown().await;
}

#[tokio::test]
async fn ssh_rules_come_from_the_checkout_and_gate_nested_writes() {
    let write = json!({"path": TARGET, "content": "approved", "create_new": true});
    let mut f = fixture(
        vec![
            calls(&[("before", "file.write", write.clone())]),
            calls(&[("after", "file.write", write)]),
            text("done"),
        ],
        RuntimeSettings::default(),
    )
    .await;
    let (backend, supervisor) = crate::workspace_backend::mock_remote_backend(&f._temp).await;
    let remote = backend.clone();
    tokio::task::spawn_blocking(move || {
        for (path, text) in [("AGENTS.md", ROOT_V1), ("nested/AGENTS.md", NESTED_RULE)] {
            remote
                .workspace_file_op(
                    crate::workspace_backend::WorkspaceFileOp::Write,
                    true,
                    json!({"path":path,"content":text,"create":true}),
                )
                .unwrap();
        }
    })
    .await
    .unwrap();
    Arc::get_mut(&mut f.runtime).unwrap().backend = backend;
    std::fs::write(f.workspace.join("AGENTS.md"), ROOT_V3).unwrap();
    let user_path = f._temp.path().join("AGENTS.md");
    std::fs::write(&user_path, USER_RULE).unwrap();
    f.runtime
        .set_instruction_user_file_for_test(Some(user_path));
    let session = f.session;
    let tester = f
        .runtime
        .db(move |store| store.create_member(session, "tester", None, ""))
        .await
        .unwrap();
    let (member, _) = f.runtime.member_system_prompt(&tester, true).await.unwrap();
    assert!(member.contains(USER_RULE) && member.contains(ROOT_V1));
    assert!(!member.contains(ROOT_V3));

    submit(&f).await;
    done(&f).await;
    let history = events(&f).await;
    let snapshots = main_snapshots(&history);
    assert_eq!(snapshots.len(), 3);
    let requests = f.mock.requests.lock().unwrap().clone();
    let first = system_text(&requests[0]);
    assert!(first.contains(USER_RULE) && first.contains(ROOT_V1));
    assert!(!first.contains(ROOT_V3) && !first.contains(NESTED_RULE));
    assert!(system_text(&requests[1]).contains(NESTED_RULE));
    for rule in [USER_RULE, ROOT_V1, NESTED_RULE] {
        assert_eq!(requests[1].to_string().matches(rule.trim()).count(), 1);
    }
    let outcomes: Vec<_> = history.iter().filter(|e| e.kind == "tool.result").collect();
    assert_eq!(outcomes[0].payload["status"], "denied");
    assert_eq!(outcomes[0].payload["effect"], "none");
    assert_eq!(
        history.iter().filter(|e| e.kind == "tool.intent").count(),
        1
    );
    assert_eq!(outcomes[1].payload["status"], "completed");
    supervisor.shutdown().await;
    // The frozen view must remain available without a live helper.
    let state = f.runtime.state(f.session).await.unwrap();
    assert_eq!(
        source_paths(&state["project_instructions"]),
        ["$HOME/.agents/AGENTS.md", "AGENTS.md", "nested/AGENTS.md"]
    );
}

#[tokio::test]
async fn four_request_instruction_vertical_is_rule_gated_and_replay_frozen() {
    let f = fixture(
        vec![
            calls(&[(
                "write-denied",
                "file.write",
                json!({"path":TARGET,"content":"first","create_new":true}),
            )]),
            calls(&[(
                "write-retry",
                "file.write",
                json!({"path":TARGET,"content":"approved content","create_new":true}),
            )]),
            // The approved write is the edit; request three reads it back.
            calls(&[("read-back", "file.read", json!({"path":TARGET}))]),
            text("instruction vertical complete"),
        ],
        RuntimeSettings::default(),
    )
    .await;

    let root = f.workspace.join("AGENTS.md");
    let nested = f.workspace.join("nested/AGENTS.md");
    let deep = f.workspace.join("nested/deep/AGENTS.md");
    std::fs::create_dir_all(f.workspace.join("nested/deep")).unwrap();
    std::fs::write(&root, ROOT_V1).unwrap();
    std::fs::write(&nested, NESTED_RULE).unwrap();
    std::fs::write(&deep, DEEP_RULE).unwrap();

    let user_path = f._temp.path().join("user/AGENTS.md");
    std::fs::create_dir_all(user_path.parent().unwrap()).unwrap();
    std::fs::write(&user_path, USER_RULE).unwrap();
    f.runtime
        .set_instruction_user_file_for_test(Some(user_path.clone()));

    // Keep the first Provider response in flight long enough to update the root
    // file after the first request.snapshot but before the second request.
    *f.mock.delay.lock().unwrap() = Some(Duration::from_millis(300));
    set_read_only(&f).await;
    submit(&f).await;
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if !f.mock.requests.lock().unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("first main request did not start");
    assert_eq!(f.mock.requests.lock().unwrap().len(), 1);
    assert!(system_text(&f.mock.requests.lock().unwrap()[0]).contains(ROOT_V1));
    std::fs::write(&root, ROOT_V2).unwrap();

    let approval_id = waiting(&f, None).await;
    assert_eq!(f.mock.requests.lock().unwrap().len(), 2);
    assert!(!exists(f.workspace.join(TARGET)).await);

    let before = events(&f).await;
    let before_snapshots = main_snapshots(&before);
    assert_eq!(before_snapshots.len(), 2);
    let r1_metadata = &before_snapshots[0].payload["project_instructions"];
    let r2_metadata = &before_snapshots[1].payload["project_instructions"];
    assert_eq!(
        source_paths(r1_metadata),
        vec!["$HOME/.agents/AGENTS.md".to_owned(), "AGENTS.md".to_owned()]
    );
    assert_eq!(source(r1_metadata, "nested/deep/AGENTS.md"), None);
    assert_eq!(
        source_paths(r2_metadata),
        vec![
            "$HOME/.agents/AGENTS.md".to_owned(),
            "AGENTS.md".to_owned(),
            "nested/AGENTS.md".to_owned(),
            "nested/deep/AGENTS.md".to_owned()
        ]
    );
    assert_eq!(
        source(r1_metadata, "AGENTS.md").unwrap()["sha256"],
        sha(ROOT_V1.as_bytes())
    );
    assert_eq!(
        source(r2_metadata, "AGENTS.md").unwrap()["sha256"],
        sha(ROOT_V2.as_bytes())
    );
    assert_ne!(
        source(r1_metadata, "AGENTS.md").unwrap()["sha256"],
        source(r2_metadata, "AGENTS.md").unwrap()["sha256"]
    );
    assert_eq!(r1_metadata["shown"]["nested/AGENTS.md"], Value::Null);
    assert_eq!(
        r2_metadata["shown"]["nested/AGENTS.md"],
        json!(sha(NESTED_RULE.as_bytes()))
    );

    let denied = before
        .iter()
        .find(|event| event.kind == "tool.result")
        .unwrap();
    assert_eq!(denied.payload["status"], "denied");
    assert_eq!(denied.payload["effect"], "none");
    assert_eq!(denied.payload["format_error"], false);
    let denied_content: Value =
        serde_json::from_str(denied.payload["message"]["content"].as_str().unwrap()).unwrap();
    assert_eq!(denied_content["status"], "denied");
    assert_eq!(denied_content["effect"], "none");
    assert_eq!(
        denied_content["result"]["code"],
        "project_instructions_required"
    );
    assert_eq!(
        denied_content["result"]["project_instructions"]["scope_dirs"],
        json!([{"kind": "write", "dir": "nested/deep"}])
    );
    assert_eq!(
        denied.payload["instruction_scopes"],
        denied_content["result"]["project_instructions"]["scope_dirs"]
    );
    assert_eq!(
        before
            .iter()
            .filter(|event| event.kind == "tool.intent")
            .count(),
        1,
        "the rejected request must not have an intent"
    );
    assert_eq!(
        before
            .iter()
            .filter(|event| event.kind == "tool.started")
            .count(),
        0
    );
    assert_eq!(
        before
            .iter()
            .filter(|event| event.kind == "approval.requested")
            .count(),
        1
    );
    let denied_seq = denied.seq.parse::<u64>().unwrap();
    assert!(
        before
            .iter()
            .filter(|event| {
                event.seq.parse::<u64>().unwrap() < denied_seq
                    && matches!(
                        event.kind.as_str(),
                        "tool.intent" | "tool.started" | "approval.requested"
                    )
            })
            .count()
            == 0,
        "denial must precede intent, approval, and execution"
    );

    let pending = f
        .runtime
        .db(move |store| store.list_approvals(f.session))
        .await
        .unwrap();
    assert_eq!(
        pending.len(),
        1,
        "only the write retry may request approval"
    );
    assert_eq!(pending[0].id, approval_id);
    assert_eq!(pending[0].status, "pending");
    let write_intent = before
        .iter()
        .find(|event| event.kind == "tool.intent")
        .unwrap();
    assert_eq!(
        pending[0].call_id.to_string(),
        write_intent.payload["call_id"]
    );
    assert!(has_scope(&write_intent.payload, "write", "nested/deep"));

    f.runtime
        .approve(
            f.session,
            approval_id,
            true,
            "approve only the shown instruction-scoped write".into(),
        )
        .await
        .unwrap();
    done(&f).await;

    assert_eq!(
        std::fs::read_to_string(f.workspace.join(TARGET)).unwrap(),
        "approved content"
    );

    let requests = f.mock.requests.lock().unwrap().clone();
    assert_eq!(
        requests.len(),
        4,
        "four main requests, no approval model call"
    );
    let r1_system = system_text(&requests[0]);
    let r2_system = system_text(&requests[1]);
    let r3_system = system_text(&requests[2]);
    let r4_system = system_text(&requests[3]);
    assert!(r1_system.contains(USER_RULE));
    assert!(r1_system.contains(ROOT_V1));
    assert!(!r1_system.contains(ROOT_V2));
    assert!(!r1_system.contains(NESTED_RULE));
    assert!(r2_system.contains(ROOT_V2));
    assert!(!r2_system.contains(ROOT_V1));
    assert!(r2_system.contains(NESTED_RULE));
    assert!(r2_system.contains(DEEP_RULE));
    for system in [&r3_system, &r4_system] {
        assert!(system.contains(USER_RULE));
        assert!(system.contains(ROOT_V2));
        assert!(system.contains(NESTED_RULE));
        assert!(system.contains(DEEP_RULE));
        assert!(system.contains(PRIORITY));
    }
    assert!(r2_system.contains(PRIORITY));
    assert!(r2_system.contains(DEPTH));
    assert!(r2_system.contains(NO_PERMISSION));
    let user_at = r2_system.find(USER_RULE).unwrap();
    let root_at = r2_system.find(ROOT_V2).unwrap();
    let nested_at = r2_system.find(NESTED_RULE).unwrap();
    let deep_at = r2_system.find(DEEP_RULE).unwrap();
    assert!(user_at < root_at && root_at < nested_at && nested_at < deep_at);
    assert!(r2_system.find(PRIORITY).unwrap() < user_at);

    let history = events(&f).await;
    let snapshots = main_snapshots(&history);
    assert_eq!(snapshots.len(), 4);
    let final_model = history
        .iter()
        .rfind(|event| event.kind == "model.response")
        .unwrap();
    assert_eq!(
        final_model.payload["message"]["content"],
        "instruction vertical complete"
    );
    assert_eq!(final_model.payload["call_slots"], json!([]));
    for snapshot in &snapshots {
        assert_eq!(
            asset_bytes(&f, &snapshot.payload["prompt_asset"]),
            DEFAULT_SYSTEM_PROMPT.as_bytes(),
            "the selected base raw prompt must remain byte-identical"
        );
    }

    let r2_instruction = instruction_text(&f, snapshots[1]);
    let r3_instruction = instruction_text(&f, snapshots[2]);
    let r4_instruction = instruction_text(&f, snapshots[3]);
    assert_eq!(r2_instruction.0, r3_instruction.0);
    assert_eq!(r2_instruction.0, r4_instruction.0);
    assert_eq!(
        snapshots[1].payload["project_instructions_sha256"],
        snapshots[2].payload["project_instructions_sha256"]
    );
    assert_eq!(
        snapshots[1].payload["project_instructions_sha256"],
        snapshots[3].payload["project_instructions_sha256"]
    );
    assert_eq!(
        snapshots[2].payload["project_instructions"]["scope_dirs"],
        json!(["nested/deep"])
    );
    assert_eq!(
        snapshots[3].payload["project_instructions"]["scope_dirs"],
        json!(["nested/deep"])
    );

    let intents: Vec<&JournalEvent> = history
        .iter()
        .filter(|event| event.kind == "tool.intent")
        .collect();
    assert_eq!(intents.len(), 2);
    assert!(
        intents
            .iter()
            .any(|event| event.payload["plan"]["name"] == "file.write")
    );
    let read_intent = intents
        .iter()
        .find(|event| event.payload["plan"]["name"] == "file.read")
        .unwrap();
    assert!(has_scope(&read_intent.payload, "read", "nested/deep"));
    let read_call = read_intent.payload["call_id"].clone();
    let read_result = history
        .iter()
        .find(|event| event.kind == "tool.result" && event.payload["call_id"] == read_call)
        .unwrap();
    assert_eq!(read_result.payload["status"], "completed");
    let read_content: Value =
        serde_json::from_str(read_result.payload["message"]["content"].as_str().unwrap()).unwrap();
    assert!(
        read_content["result"]["preview"]
            .as_str()
            .unwrap()
            .contains("approved content"),
        "the read-back must observe the approved write"
    );
    assert_eq!(
        history
            .iter()
            .filter(|event| event.kind == "tool.started")
            .count(),
        2
    );
    assert_eq!(
        history
            .iter()
            .filter(|event| event.kind == "approval.requested")
            .count(),
        1,
        "only the write retry approval may exist"
    );
    let final_approval = history
        .iter()
        .find(|event| event.kind == "approval.requested")
        .unwrap();
    assert_eq!(
        final_approval.payload["call_id"],
        write_intent.payload["call_id"]
    );

    let latest = snapshots[3];
    let latest_sha = latest.payload["project_instructions_sha256"]
        .as_str()
        .unwrap()
        .to_owned();
    let state = f.runtime.state(f.session).await.unwrap();
    assert_eq!(state["project_instructions"]["available"], true);
    assert_eq!(
        state["project_instructions"]["source"],
        "last_main_request_snapshot"
    );
    assert_eq!(
        state["project_instructions"]["snapshot_event_id"],
        latest.event_id.to_string()
    );
    assert_eq!(state["project_instructions"]["rendered_sha256"], latest_sha);
    assert_eq!(state["project_instructions"]["rendered"], r4_instruction.1);
    assert_eq!(
        state["project_instructions"]["scope_dirs"],
        json!(["nested/deep"])
    );

    // The latest snapshot and every older request asset are immutable. Change
    // every live rule file after the run; replay/state must keep using assets.
    let old_assets: Vec<Vec<u8>> = snapshots
        .iter()
        .map(|snapshot| asset_bytes(&f, &snapshot.payload["project_instructions_asset"]))
        .collect();
    std::fs::write(&root, ROOT_V3).unwrap();
    std::fs::write(&nested, NESTED_RULE_V3).unwrap();
    std::fs::write(&deep, DEEP_RULE_V3).unwrap();
    std::fs::write(
        &user_path,
        "USER RULE V2: must never enter an old request.\n",
    )
    .unwrap();

    for (snapshot, old) in snapshots.iter().zip(&old_assets) {
        assert_eq!(
            asset_bytes(&f, &snapshot.payload["project_instructions_asset"]),
            *old
        );
    }
    let state_after = f.runtime.state(f.session).await.unwrap();
    assert_eq!(
        state_after["project_instructions"], state["project_instructions"],
        "state must project the latest frozen snapshot, not live files"
    );
    let replay = f.runtime.replay(f.session).await.unwrap();
    assert_eq!(replay["replayable"], true);
    assert_eq!(replay["requests"].as_array().unwrap().len(), 4);
    assert!(
        replay["requests"]
            .as_array()
            .unwrap()
            .iter()
            .all(|entry| entry["matches"] == true)
    );
    assert_eq!(replay["network_called"], false);
    assert_eq!(replay["tools_called"], false);
}

#[tokio::test]
async fn nested_rule_added_during_approval_blocks_start_until_a_fresh_request() {
    let f = fixture(
        vec![
            calls(&[(
                "stale-write",
                "file.write",
                json!({"path":TARGET,"content":"stale content","create_new":true}),
            )]),
            calls(&[(
                "fresh-write",
                "file.write",
                json!({"path":TARGET,"content":"fresh content","create_new":true}),
            )]),
            text("approved write completed"),
        ],
        RuntimeSettings::default(),
    )
    .await;
    let parent = f.workspace.join("nested/deep");
    let target = f.workspace.join(TARGET);
    std::fs::create_dir_all(&parent).unwrap();

    set_read_only(&f).await;
    submit(&f).await;
    let stale = waiting(&f, None).await;
    assert!(!exists(target.clone()).await);
    assert!(!system_text(&f.mock.requests.lock().unwrap()[0]).contains(DEEP_RULE));

    std::fs::write(parent.join("AGENTS.md"), DEEP_RULE).unwrap();
    f.runtime
        .approve(f.session, stale, true, "approve the original plan".into())
        .await
        .unwrap();

    let fresh = waiting(&f, Some(stale)).await;
    assert!(!exists(target.clone()).await);
    {
        let requests = f.mock.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert!(system_text(&requests[1]).contains(DEEP_RULE));
    }

    let before = events(&f).await;
    let rejected = before
        .iter()
        .find(|event| {
            event.kind == "tool.result" && event.payload["provider_tool_id"] == "stale-write"
        })
        .unwrap();
    assert_eq!(rejected.payload["status"], "denied");
    assert_eq!(rejected.payload["effect"], "none");
    assert!(has_scope(&rejected.payload, "write", "nested/deep"));
    let content: Value =
        serde_json::from_str(rejected.payload["message"]["content"].as_str().unwrap()).unwrap();
    assert_eq!(content["result"]["code"], "project_instructions_required");
    assert!(!before.iter().any(|event| event.kind == "tool.started"));

    f.runtime
        .approve(
            f.session,
            fresh,
            true,
            "approve with the new rule shown".into(),
        )
        .await
        .unwrap();
    done(&f).await;
    assert_eq!(std::fs::read_to_string(target).unwrap(), "fresh content");
    let after = events(&f).await;
    assert_eq!(
        after
            .iter()
            .filter(|event| event.kind == "tool.started")
            .count(),
        1
    );
    let written = after
        .iter()
        .find(|event| {
            event.kind == "tool.result" && event.payload["provider_tool_id"] == "fresh-write"
        })
        .unwrap();
    assert_eq!(written.payload["status"], "completed");
    assert_eq!(written.payload["effect"], "confirmed");
}

#[tokio::test]
async fn invalid_rule_file_fails_before_a_request_and_projects_static_diagnostics() {
    let f = fixture(
        vec![text("this response must not be requested")],
        RuntimeSettings::default(),
    )
    .await;
    std::fs::write(f.workspace.join("AGENTS.md"), [0xff, 0xfe]).unwrap();
    submit(&f).await;
    done(&f).await;

    assert!(f.mock.requests.lock().unwrap().is_empty());
    let history = events(&f).await;
    assert!(main_snapshots(&history).is_empty());
    let audit = history
        .iter()
        .find(|event| {
            event.kind == "audit.note"
                && event.payload["action"] == "project_instructions_unavailable"
        })
        .unwrap();
    assert_eq!(audit.payload["project_instructions"]["valid"], false);
    assert_eq!(
        audit.payload["project_instructions"]["diagnostics"][0]["code"],
        "not_utf8"
    );
    assert_eq!(
        audit.payload["project_instructions"]["diagnostics"][0]["source"],
        "AGENTS.md"
    );
    assert!(
        !serde_json::to_string(&history)
            .unwrap()
            .contains(f.workspace.to_str().unwrap())
    );

    let state = f.runtime.state(f.session).await.unwrap();
    let view = &state["project_instructions"];
    assert_eq!(view["available"], true);
    assert_eq!(view["source"], "instruction_load_error");
    assert_eq!(view["valid"], false);
    assert_eq!(view["rendered"], "");
    assert_eq!(view["diagnostics"][0]["code"], "not_utf8");
}

#[tokio::test]
async fn file_edit_command_execute_and_job_start_are_gated_before_intent() {
    let original = "target original\n";
    let expected = sha(original.as_bytes());
    let f = fixture_with_tools(
        vec![
            calls(&[
                (
                    "edit-gated",
                    "file.edit",
                    json!({
                        "path":"nested/target.txt",
                        "expected_sha256":expected,
                        "edits":[{"old":"original","new":"changed"}]
                    }),
                ),
                (
                    "command-gated",
                    "command.execute",
                    json!({"scripts":[{"executor":"touch","args":["command-output.txt"],"cwd":"nested"}]}),
                ),
                (
                    "background-gated",
                    "job.start",
                    json!({"scripts":[{"executor":"touch","args":["background-output.txt"],"cwd":"nested"}]}),
                ),
            ]),
            text("rules now visible"),
        ],
        RuntimeSettings::default(),
        ToolSettings {
            executors: BTreeMap::from([(
                "touch".to_owned(),
                ExecutorSpec {
                    program: PathBuf::from("/usr/bin/touch"),
                    env_allowlist: Vec::new(),
                },
            )]),
            ..ToolSettings::default()
        },
    )
    .await;

    let target = f.workspace.join("nested/target.txt");
    let nested_rule = f.workspace.join("nested/AGENTS.md");
    let command_output = f.workspace.join("nested/command-output.txt");
    let background_output = f.workspace.join("nested/background-output.txt");
    std::fs::create_dir_all(f.workspace.join("nested")).unwrap();
    std::fs::write(&target, original).unwrap();
    std::fs::write(&nested_rule, NESTED_RULE).unwrap();

    submit(&f).await;
    done(&f).await;

    let requests = f.mock.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 2);
    let r1_system = system_text(&requests[0]);
    let r2_system = system_text(&requests[1]);
    assert!(
        !r1_system.contains(NESTED_RULE),
        "the nested rule was not shown in R1"
    );
    assert!(
        r2_system.contains(NESTED_RULE),
        "the denied scopes must make the nested rule visible in R2"
    );
    assert_eq!(
        requests[1].to_string().matches(NESTED_RULE.trim()).count(),
        1
    );

    let history = events(&f).await;
    let snapshots = main_snapshots(&history);
    assert_eq!(snapshots.len(), 2);
    let r1_metadata = &snapshots[0].payload["project_instructions"];
    let r2_metadata = &snapshots[1].payload["project_instructions"];
    assert!(r1_metadata["shown"]["nested/AGENTS.md"].is_null());
    assert_eq!(
        source_paths(r2_metadata),
        vec!["nested/AGENTS.md".to_owned()]
    );
    assert_eq!(r1_metadata["scope_dirs"], json!([]));
    assert_eq!(r2_metadata["scope_dirs"], json!(["nested"]));
    assert_eq!(
        r2_metadata["shown"]["nested/AGENTS.md"],
        json!(sha(NESTED_RULE.as_bytes()))
    );

    let results: Vec<&JournalEvent> = history
        .iter()
        .filter(|event| event.kind == "tool.result")
        .collect();
    assert_eq!(results.len(), 3);
    for (event, kind) in results.iter().zip(["write", "cwd", "cwd"]) {
        assert_eq!(event.payload["status"], "denied");
        assert_eq!(event.payload["effect"], "none");
        assert_eq!(event.payload["format_error"], false);
        assert_eq!(event.payload["tool_layer_failure"], false);
        assert!(has_scope(&event.payload, kind, "nested"));
        let content: Value =
            serde_json::from_str(event.payload["message"]["content"].as_str().unwrap()).unwrap();
        assert_eq!(content["status"], "denied");
        assert_eq!(content["effect"], "none");
        assert_eq!(content["result"]["code"], "project_instructions_required");
        assert_eq!(
            content["result"]["project_instructions"],
            json!({"scope_dirs":[{"kind": kind, "dir": "nested"}]})
        );
    }
    assert_eq!(
        history
            .iter()
            .filter(|event| event.kind == "tool.intent")
            .count(),
        0,
        "gated calls must not create an intent"
    );
    assert_eq!(
        history
            .iter()
            .filter(|event| event.kind == "tool.started")
            .count(),
        0
    );
    assert_eq!(
        history
            .iter()
            .filter(|event| event.kind == "approval.requested")
            .count(),
        0
    );
    assert_eq!(std::fs::read_to_string(&target).unwrap(), original);
    assert!(!exists(command_output).await);
    assert!(!exists(background_output).await);

    let final_model = history
        .iter()
        .rfind(|event| event.kind == "model.response")
        .unwrap();
    assert_eq!(
        final_model.payload["message"]["content"],
        "rules now visible"
    );
}

#[tokio::test]
async fn nine_scope_history_is_bounded_by_recency_and_source_budget() {
    let mut replies = Vec::new();
    for index in 0..9 {
        let id = format!("list-{index}");
        let path = format!("d{index}");
        replies.push(calls(&[(&id, "file.list", json!({"path":path}))]));
    }
    replies.push(text("scope pruning complete"));

    let f = fixture(replies, RuntimeSettings::default()).await;
    let user_path = f._temp.path().join("user/AGENTS.md");
    std::fs::create_dir_all(user_path.parent().unwrap()).unwrap();
    std::fs::write(&user_path, USER_RULE).unwrap();
    f.runtime
        .set_instruction_user_file_for_test(Some(user_path));
    std::fs::write(f.workspace.join("AGENTS.md"), ROOT_V2).unwrap();
    for index in 0..9 {
        let directory = f.workspace.join(format!("d{index}"));
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(
            directory.join("AGENTS.md"),
            format!("DIRECTORY d{index} RULE\n"),
        )
        .unwrap();
    }

    submit(&f).await;
    done(&f).await;

    assert_eq!(f.mock.requests.lock().unwrap().len(), 10);
    let history = events(&f).await;
    let snapshots = main_snapshots(&history);
    assert_eq!(snapshots.len(), 10);
    let final_snapshot = snapshots[9];
    let final_metadata = &final_snapshot.payload["project_instructions"];
    assert_eq!(
        final_metadata["scope_dirs"],
        json!(["d3", "d4", "d5", "d6", "d7", "d8"])
    );
    assert_eq!(
        source_paths(final_metadata),
        vec![
            "$HOME/.agents/AGENTS.md".to_owned(),
            "AGENTS.md".to_owned(),
            "d3/AGENTS.md".to_owned(),
            "d4/AGENTS.md".to_owned(),
            "d5/AGENTS.md".to_owned(),
            "d6/AGENTS.md".to_owned(),
            "d7/AGENTS.md".to_owned(),
            "d8/AGENTS.md".to_owned(),
        ]
    );
    assert_eq!(final_metadata["budget"]["source_count"], json!(8));
    assert_eq!(final_metadata["budget"]["scope_dir_count"], json!(6));
    let final_system = system_text(&f.mock.requests.lock().unwrap()[9]);
    for index in 0..9 {
        let rule = format!("DIRECTORY d{index} RULE");
        if index <= 2 {
            assert!(
                !final_system.contains(&rule),
                "pruned d{index} must not remain in the final request"
            );
        } else {
            assert!(final_system.contains(&rule));
        }
    }
    assert_eq!(
        history
            .iter()
            .filter(|event| {
                event.kind == "audit.note"
                    && event.payload["action"] == "project_instructions_unavailable"
            })
            .count(),
        0
    );
    assert_eq!(
        history
            .iter()
            .filter(|event| event.kind == "tool.intent")
            .count(),
        9
    );
    let final_model = history
        .iter()
        .rfind(|event| event.kind == "model.response")
        .unwrap();
    assert_eq!(
        final_model.payload["message"]["content"],
        "scope pruning complete"
    );
}

#[tokio::test]
async fn ninth_write_target_is_denied_once_then_loadable() {
    let mut replies = Vec::new();
    for index in 0..8 {
        let id = format!("list-{index}");
        let path = format!("d{index}");
        replies.push(calls(&[(&id, "file.list", json!({"path":path}))]));
    }
    replies.push(calls(&[(
        "write-d8",
        "file.write",
        json!({"path":"d8/out.txt","content":"must not execute","create_new":true}),
    )]));
    replies.push(calls(&[(
        "write-d8-retry",
        "file.write",
        json!({"path":"d8/out.txt","content":"approved retry","create_new":true}),
    )]));
    replies.push(text("write target retry succeeded"));

    let f = fixture(
        replies,
        RuntimeSettings {
            // This fixture exercises instruction-scope eviction over eleven
            // requests. Preserve its history budget after adding progress tools.
            context_budget_tokens: Some(
                RuntimeSettings::default()
                    .context_budget_tokens
                    .unwrap_or(ModelDefinition::default().context_window as usize)
                    + super::tests::R01_MAIN_SCHEMA_BUDGET_DELTA,
            ),
            ..RuntimeSettings::default()
        },
    )
    .await;
    for index in 0..9 {
        let directory = f.workspace.join(format!("d{index}"));
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(
            directory.join("AGENTS.md"),
            format!("DIRECTORY d{index} RULE\n"),
        )
        .unwrap();
    }

    set_read_only(&f).await;
    submit(&f).await;
    // Ten serial model/tool/journal rounds precede this approval. This test
    // checks scope eviction, not a five-second performance requirement.
    let approval = waiting_within(&f, None, Duration::from_secs(15)).await;
    assert_eq!(f.mock.requests.lock().unwrap().len(), 10);
    assert!(!exists(f.workspace.join("d8/out.txt")).await);
    f.runtime
        .approve(f.session, approval, true, "retry sees d8 rules".into())
        .await
        .unwrap();
    done(&f).await;

    assert_eq!(f.mock.requests.lock().unwrap().len(), 11);
    assert_eq!(
        std::fs::read_to_string(f.workspace.join("d8/out.txt")).unwrap(),
        "approved retry"
    );
    let history = events(&f).await;
    let snapshots = main_snapshots(&history);
    assert_eq!(snapshots.len(), 11);
    let final_metadata = &snapshots[10].payload["project_instructions"];
    assert_eq!(
        final_metadata["scope_dirs"],
        json!(["d1", "d2", "d3", "d4", "d5", "d6", "d7", "d8"])
    );
    assert_eq!(
        source_paths(final_metadata),
        (1..=8)
            .map(|index| format!("d{index}/AGENTS.md"))
            .collect::<Vec<_>>()
    );
    assert_eq!(final_metadata["budget"]["source_count"], json!(8));
    assert_eq!(final_metadata["budget"]["scope_dir_count"], json!(8));
    let final_system = system_text(&f.mock.requests.lock().unwrap()[10]);
    assert!(!final_system.contains("DIRECTORY d0 RULE"));
    assert!(final_system.contains("DIRECTORY d8 RULE"));

    let denied = history
        .iter()
        .find(|event| event.kind == "tool.result" && event.payload["status"] == "denied")
        .unwrap();
    assert_eq!(denied.payload["effect"], "none");
    assert_eq!(denied.payload["format_error"], false);
    assert_eq!(denied.payload["tool_layer_failure"], false);
    let denied_content: Value =
        serde_json::from_str(denied.payload["message"]["content"].as_str().unwrap()).unwrap();
    assert_eq!(
        denied_content["result"]["code"],
        "project_instructions_required"
    );
    assert_eq!(denied_content["result"]["retryable"], true);
    assert_eq!(denied_content["result"]["retry_after"], "next_request");
    assert_eq!(
        denied_content["result"]["project_instructions"]["scope_dirs"],
        json!([{"kind": "write", "dir": "d8"}])
    );
    assert_eq!(
        denied.payload["instruction_scopes"],
        json!([{"kind": "write", "dir": "d8"}])
    );

    let intents: Vec<&JournalEvent> = history
        .iter()
        .filter(|event| event.kind == "tool.intent")
        .collect();
    assert_eq!(intents.len(), 9);
    assert_eq!(
        intents
            .iter()
            .filter(|event| event.payload["plan"]["name"] == "file.list")
            .count(),
        8
    );
    assert_eq!(
        intents
            .iter()
            .filter(|event| event.payload["plan"]["name"] == "file.write")
            .count(),
        1
    );
    assert_eq!(
        history
            .iter()
            .filter(|event| event.kind == "tool.started")
            .count(),
        9
    );
    assert_eq!(
        history
            .iter()
            .filter(|event| event.kind == "approval.requested")
            .count(),
        1
    );
    assert_eq!(
        history
            .iter()
            .filter(|event| {
                event.kind == "audit.note"
                    && event.payload["action"] == "project_instructions_unavailable"
            })
            .count(),
        0
    );
    let final_model = history
        .iter()
        .rfind(|event| event.kind == "model.response")
        .unwrap();
    assert_eq!(
        final_model.payload["message"]["content"],
        "write target retry succeeded"
    );
}

#[tokio::test]
async fn legacy_partial_and_offset_tampered_snapshots_are_distinguished() {
    let f = fixture(vec![text("frozen")], RuntimeSettings::default()).await;
    std::fs::write(f.workspace.join("AGENTS.md"), "root instruction\n").unwrap();
    submit(&f).await;
    done(&f).await;
    let history = events(&f).await;
    let snapshot = main_snapshots(&history)[0].clone();
    const FIELDS: [&str; 4] = [
        "project_instructions_version",
        "project_instructions_asset",
        "project_instructions_sha256",
        "project_instructions",
    ];

    let mut legacy = snapshot.clone();
    for field in FIELDS {
        legacy.payload.as_object_mut().unwrap().remove(field);
    }
    let state = super::instructions::projection(&f.runtime, &[legacy])
        .await
        .unwrap();
    assert_eq!(state["available"], false);
    assert_eq!(state["reason"], "not_recorded");

    let mut partial = snapshot.clone();
    partial
        .payload
        .as_object_mut()
        .unwrap()
        .remove("project_instructions_version");
    assert!(
        super::instructions::projection(&f.runtime, &[partial])
            .await
            .is_err()
    );

    let mut tampered = history.clone();
    let snapshot = tampered
        .iter_mut()
        .find(|event| event.kind == "request.snapshot" && event.payload["purpose"] == "main")
        .unwrap();
    let offset = snapshot.payload["project_instructions"]["system_offset"]
        .as_u64()
        .unwrap();
    snapshot.payload["project_instructions"]["system_offset"] = json!(offset + 1);
    assert!(
        super::instructions::projection(&f.runtime, &tampered)
            .await
            .is_err()
    );
    let session = f.session;
    let replay = f
        .runtime
        .db(move |store| {
            crate::projection::replay_events(session, &tampered, &|reference| {
                store.read_asset(reference)
            })
        })
        .await;
    assert!(replay.is_err());
}

#[tokio::test]
async fn unrepresentable_read_scopes_do_not_wedge_and_writes_fail_closed() {
    let backslash = "bad\\dir";
    let newline = "bad\ndir";
    let target = format!("{backslash}/out.txt");
    let f = fixture(
        vec![
            calls(&[
                ("list-backslash", "file.list", json!({"path":backslash})),
                ("list-newline", "file.list", json!({"path":newline})),
            ]),
            calls(&[(
                "write-unrepresentable",
                "file.write",
                json!({"path":target,"content":"must not exist","create_new":true}),
            )]),
            text("session remains usable"),
        ],
        RuntimeSettings::default(),
    )
    .await;
    for directory in [backslash, newline] {
        std::fs::create_dir_all(f.workspace.join(directory)).unwrap();
        std::fs::write(
            f.workspace.join(directory).join("AGENTS.md"),
            "unrepresentable",
        )
        .unwrap();
    }
    set_read_only(&f).await;
    submit(&f).await;
    done(&f).await;

    assert_eq!(f.mock.requests.lock().unwrap().len(), 3);
    assert!(!f.workspace.join(&target).exists());
    let history = events(&f).await;
    assert_eq!(main_snapshots(&history).len(), 3);
    assert!(
        main_snapshots(&history)
            .iter()
            .all(|snapshot| snapshot.payload["project_instructions"]["valid"] == true)
    );
    assert!(!history.iter().any(|event| {
        event.kind == "audit.note" && event.payload["action"] == "project_instructions_unavailable"
    }));
    let intents: Vec<_> = history
        .iter()
        .filter(|event| event.kind == "tool.intent")
        .collect();
    assert_eq!(intents.len(), 2);
    assert!(
        intents
            .iter()
            .all(|event| event.payload["instruction_scopes"] == json!([]))
    );
    assert!(
        !history
            .iter()
            .any(|event| event.kind == "approval.requested")
    );

    let denied = history
        .iter()
        .find(|event| event.kind == "tool.result" && event.payload["status"] == "denied")
        .unwrap();
    assert_eq!(denied.payload["instruction_scopes"], json!([]));
    let content: Value =
        serde_json::from_str(denied.payload["message"]["content"].as_str().unwrap()).unwrap();
    assert_eq!(content["effect"], "none");
    assert_eq!(
        content["result"]["code"],
        "project_instructions_unavailable"
    );
    assert_eq!(content["result"]["retryable"], false);
    assert_eq!(content["result"]["retry_after"], "after_instruction_fix");
    assert_eq!(
        content["result"]["project_instructions"]["scope_dirs"],
        json!([])
    );
    assert_eq!(
        content["result"]["project_instructions"]["diagnostics"][0]["code"],
        "invalid_scope_path"
    );
}
