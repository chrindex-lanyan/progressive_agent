#![cfg(target_os = "linux")]
//! End-to-end team RPC slice with one real loopback provider. The mock counts
//! every inference request so each member.invoke can be proven to make exactly
//! one provider call. No external network or real credential is used.
use axum::{
    Json, Router,
    extract::State,
    http::{StatusCode, header},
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
use progressive_agent::tools::{ToolHost, ToolSettings};
use progressive_agent::wire::{self, RpcError};
use serde_json::{Value, json};
use std::collections::{BTreeMap, VecDeque};
use std::os::unix::fs::PermissionsExt;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use uuid::Uuid;

const KEY: &str = "fake-team-invoke-key";

#[derive(Clone)]
struct MockState {
    requests: Arc<Mutex<Vec<Value>>>,
    rejected: Arc<Mutex<Vec<Value>>>,
    replies: Arc<Mutex<VecDeque<String>>>,
    gates: Arc<Mutex<VecDeque<Arc<tokio::sync::Semaphore>>>>,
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
            rejected: Arc::new(Mutex::new(Vec::new())),
            gates: Arc::new(Mutex::new(VecDeque::new())),
            replies: Arc::new(Mutex::new(
                ["reply-1", "reply-2", "reply-3"]
                    .into_iter()
                    .map(str::to_owned)
                    .collect(),
            )),
        };
        let router = Router::new()
            .route("/chat/completions", post(mock_chat))
            .route("/bad/chat/completions", post(mock_reject))
            .with_state(state.clone());
        let task = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        Self { url, state, task }
    }

    fn gate_next(&self) -> Arc<tokio::sync::Semaphore> {
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        self.state.gates.lock().unwrap().push_back(gate.clone());
        gate
    }

    fn count(&self) -> usize {
        self.state.requests.lock().unwrap().len()
    }

    fn rejected(&self) -> usize {
        self.state.rejected.lock().unwrap().len()
    }

    fn last_request(&self) -> Value {
        self.state
            .requests
            .lock()
            .unwrap()
            .last()
            .cloned()
            .expect("a provider request")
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

async fn mock_chat(State(state): State<MockState>, Json(body): Json<Value>) -> Response {
    let slow = body["messages"]
        .as_array()
        .and_then(|messages| messages.last())
        .is_some_and(|message| message["content"] == "slow");
    let gate = state.gates.lock().unwrap().pop_front();
    state.requests.lock().unwrap().push(body);
    if let Some(gate) = gate {
        gate.acquire().await.unwrap().forget();
    }
    if slow {
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let reply = state
        .replies
        .lock()
        .unwrap()
        .pop_front()
        .unwrap_or_else(|| "default-reply".into());
    let event = json!({
        "id": "mock",
        "model": "mock-wire",
        "choices": [{"index":0,"delta":{"role":"assistant","content":reply},"finish_reason":"stop"}],
        "usage": {"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}
    });
    (
        [(header::CONTENT_TYPE, "text/event-stream")],
        format!("data: {event}\n\ndata: [DONE]\n\n"),
    )
        .into_response()
}

async fn mock_reject(State(state): State<MockState>, Json(body): Json<Value>) -> Response {
    let slow = body["messages"]
        .as_array()
        .and_then(|messages| messages.last())
        .is_some_and(|message| message["content"] == "slow");
    state.rejected.lock().unwrap().push(body);
    if slow {
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    (StatusCode::UNAUTHORIZED, "rejected").into_response()
}

struct Fixture {
    _temp: tempfile::TempDir,
    data: std::path::PathBuf,
    core: Arc<Core>,
    owner: Uuid,
    client: Value,
    mock: Mock,
}

async fn fixture() -> Fixture {
    seeded_fixture(false, |_| {}).await
}

fn mock_catalog(mock: &Mock, key_path: &std::path::Path, leader_tools: bool) -> ProviderCatalog {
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
    let mut mock_model = ModelDefinition::default();
    mock_model.wire_model = "mock-wire".into();
    mock_model.max_output_tokens = 128;
    mock_model.context_window = 32768;
    mock_model.tools = leader_tools;
    provider.models.insert("mock".into(), mock_model);
    let mut bad = provider.clone();
    bad.name = "bad".into();
    bad.base_url = format!("{}/bad", mock.url);
    let mut bad_model = ModelDefinition::default();
    bad_model.wire_model = "bad-wire".into();
    bad_model.max_output_tokens = 128;
    bad_model.context_window = 32768;
    bad_model.tools = false;
    bad.models.insert("bad".into(), bad_model);
    ProviderCatalog {
        default: Some(ModelSelection {
            provider_id: "mock".into(),
            model_id: "mock".into(),
        }),
        providers: BTreeMap::from([("mock".into(), provider), ("bad".into(), bad)]),
    }
}

async fn seeded_fixture(leader_tools: bool, seed: impl FnOnce(&mut Storage)) -> Fixture {
    let temp = tempfile::tempdir().unwrap();
    let data = temp.path().join("data");
    let workspace = temp.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    let key_path = temp.path().join("provider.key");
    std::fs::write(&key_path, KEY).unwrap();
    std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o600)).unwrap();
    let mock = Mock::new().await;
    let mut store = Storage::open(&data, &workspace).unwrap();
    seed(&mut store);
    let tools = Arc::new(ToolHost::new(&workspace, ToolSettings::default()).unwrap());
    let core = Core::new(store, 8);
    core.configure_catalog_runtime(
        tools,
        mock_catalog(&mock, &key_path, leader_tools),
        PromptSettings::default(),
        RuntimeSettings::default(),
    )
    .await
    .unwrap();
    core.initialized();
    let owner = Uuid::new_v4();
    let client = core
        .handle(owner, "client.open", json!({"key":"team-invoke"}))
        .await
        .unwrap()["client_ref"]
        .clone();
    Fixture {
        _temp: temp,
        data,
        core,
        owner,
        client,
        mock,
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
                json!({"operation_id":Uuid::new_v4(),"title":"team invoke"}),
            )
            .await
            .unwrap();
        serde_json::from_value(created["id"].clone()).unwrap()
    }

    async fn member(
        &self,
        session: Uuid,
        name: &str,
        selection: Option<ModelSelection>,
        context: &str,
    ) -> Uuid {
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
}

#[tokio::test]
async fn member_invoke_makes_exactly_one_provider_call_and_persists_history() {
    let fixture = fixture().await;
    let session = fixture.session().await;
    let before = fixture
        .call("team.get", json!({"session_id":session}))
        .await
        .unwrap();
    assert!(before["team"].is_null());
    assert_eq!(before["members"].as_array().unwrap().len(), 0);
    assert_eq!(before["capabilities"]["single_turn"], true);
    assert_eq!(before["capabilities"]["tools"], false);
    assert_eq!(before["capabilities"]["auto_dispatch"], false);

    let frozen = ModelSelection {
        provider_id: "mock".into(),
        model_id: "mock".into(),
    };
    let alpha = fixture
        .member(session, "alpha", Some(frozen.clone()), "You are alpha.")
        .await;
    let beta = fixture.member(session, "beta", None, "").await;
    let view = fixture
        .call("team.get", json!({"session_id":session}))
        .await
        .unwrap();
    assert_eq!(view["members"].as_array().unwrap().len(), 3);
    assert_eq!(view["leader"]["name"], "leader");
    assert_eq!(view["leader"]["role"], "leader");
    assert_eq!(view["team"]["leader_member_id"], view["leader"]["id"]);

    assert!(!fixture.core.completion_read_ready());
    let mut events = fixture.core.events();
    let first = fixture
        .call(
            "team.member.invoke",
            json!({"session_id":session,"member_id":alpha,"input":"hello"}),
        )
        .await
        .unwrap();
    assert_eq!(first["content"], "reply-1");
    assert_eq!(first["mode"], "single_turn");
    assert_eq!(first["tools"], false);
    assert_eq!(first["selection"]["provider_id"], "mock");
    assert_eq!(first["run"]["status"], "completed");
    assert_eq!(first["run"]["output"], "reply-1");
    let activity: Vec<_> = std::iter::from_fn(|| events.try_recv().ok())
        .filter(|event| event["method"] == "team.activity")
        .collect();
    assert_eq!(activity.len(), 2);
    for (event, (kind, status)) in activity
        .iter()
        .zip([("run", "running"), ("completion", "completed")])
    {
        assert_eq!(
            event["params"],
            json!({"session_id":session,"member_id":alpha,"run_id":first["run"]["id"],
                "kind":kind,"status":status,"task_id":null,"dispatch_id":null}),
        );
    }
    assert_eq!(
        fixture.mock.count(),
        1,
        "one invocation means one provider call"
    );
    let request = fixture.mock.last_request();
    let messages = request["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[0]["role"], "system");
    assert_eq!(messages[0]["content"], "You are alpha.");
    assert_eq!(messages[1]["role"], "user");
    assert_eq!(messages[1]["content"], "hello");
    assert!(request.get("tools").is_none());

    // A second invocation sees the independent member history and makes exactly
    // one additional provider request.
    let second = fixture
        .call(
            "team.member.invoke",
            json!({"session_id":session,"member_id":alpha,"input":"again"}),
        )
        .await
        .unwrap();
    assert_eq!(second["content"], "reply-2");
    assert_eq!(fixture.mock.count(), 2);
    let request = fixture.mock.last_request();
    let messages = request["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 4);
    assert_eq!(messages[1]["content"], "hello");
    assert_eq!(messages[2]["role"], "assistant");
    assert_eq!(messages[2]["content"], "reply-1");
    assert_eq!(messages[3]["content"], "again");

    // No frozen selection: the session model is the current default registry model.
    let third = fixture
        .call(
            "team.member.invoke",
            json!({"session_id":session,"member_id":beta,"input":"hi beta"}),
        )
        .await
        .unwrap();
    assert_eq!(third["content"], "reply-3");
    assert_eq!(fixture.mock.count(), 3);
    let system = fixture.mock.last_request()["messages"][0]["content"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(system.contains("beta"));

    // Stopped members are refused before any provider call.
    fixture
        .call(
            "team.member.stop",
            json!({"session_id":session,"member_id":alpha}),
        )
        .await
        .unwrap();
    let stopped = fixture
        .call(
            "team.member.invoke",
            json!({"session_id":session,"member_id":alpha,"input":"should not run"}),
        )
        .await
        .unwrap_err();
    assert_eq!(stopped.code, wire::CONFLICT);
    assert_eq!(fixture.mock.count(), 3, "a stopped member is never invoked");

    // Both turns of alpha and the one beta turn are persisted conversation rows.
    let messages = fixture
        .call(
            "team.message.list",
            json!({"session_id":session,"member_id":alpha,"limit":100}),
        )
        .await
        .unwrap();
    assert_eq!(messages.as_array().unwrap().len(), 4);
    assert_eq!(messages[3]["content"], "reply-2");
    let all = fixture
        .call(
            "team.message.list",
            json!({"session_id":session,"limit":100}),
        )
        .await
        .unwrap();
    assert_eq!(all.as_array().unwrap().len(), 6);

    // Team task, board, and personal plan share the same durable session but
    // remain separate stores.
    let task = fixture
        .call(
            "team.task.save",
            json!({"session_id":session,"task":{
                "subject":"draft conclusion",
                "description":"task board row",
                "owner_member_id":beta,
                "write_scopes":["src/team.rs"]
            }}),
        )
        .await
        .unwrap();
    assert_eq!(task["revision"], 0);
    assert_eq!(task["status"], "pending");
    let task_revision = task["revision"].clone();
    let plan_write = fixture
        .call(
            "session.plan.set",
            json!({"session_id":session,"items":[
                {"title":"must not be accepted","status":"in_progress"}
            ]}),
        )
        .await
        .unwrap_err();
    assert_eq!(plan_write.code, -32601);
    let tasknode_write = fixture
        .call(
            "tasknode.set",
            json!({"session_id":session,"items":[
                {"title":"must not be accepted","status":"in_progress"}
            ]}),
        )
        .await
        .unwrap_err();
    assert_eq!(tasknode_write.code, -32601);
    let plan = fixture
        .call("session.plan.get", json!({"session_id":session}))
        .await
        .unwrap();
    assert_eq!(plan["revision"], 0);
    assert_eq!(plan["reminder_interval_sec"], 600);
    assert!(plan["last_reminded_at"].is_null());
    assert!(plan["last_checked_turn_id"].is_null());
    assert_eq!(plan["items"].as_array().unwrap().len(), 0);
    let listed = fixture
        .call("tasknode.list", json!({"session_id":session}))
        .await
        .unwrap();
    assert_eq!(
        listed, plan,
        "tasknode.list must be the same read-only Plan view"
    );
    let team_view = fixture
        .call("team.get", json!({"session_id":session}))
        .await
        .unwrap();
    assert_eq!(
        team_view["plan"], plan,
        "team.get.plan remains a compatible read-only projection"
    );
    let info = fixture.call("system.info", json!({})).await.unwrap();
    assert!(
        info["capabilities"]
            .as_array()
            .unwrap()
            .iter()
            .any(|capability| capability == "tasknode.list")
    );
    assert!(
        !info["capabilities"]
            .as_array()
            .unwrap()
            .iter()
            .any(|capability| capability == "tasknode.set" || capability == "session.plan.set")
    );
    assert!(
        info["capabilities"]
            .as_array()
            .unwrap()
            .iter()
            .any(|capability| capability == "tasknode.reminder.configure")
    );
    let configured = fixture
        .call(
            "tasknode.reminder.configure",
            json!({"session_id":session,"interval_sec":120,"expected_interval_sec":600}),
        )
        .await
        .unwrap();
    assert_eq!(configured["revision"], 0);
    assert_eq!(configured["reminder_interval_sec"], 120);
    assert!(configured["last_reminded_at"].is_null());
    assert_eq!(configured["items"].as_array().unwrap().len(), 0);
    let reread = fixture
        .call("session.plan.get", json!({"session_id":session}))
        .await
        .unwrap();
    assert_eq!(reread, configured);
    let conflict = fixture
        .call(
            "tasknode.reminder.configure",
            json!({"session_id":session,"interval_sec":90,"expected_interval_sec":600}),
        )
        .await
        .unwrap_err();
    assert_eq!(conflict.code, wire::CONFLICT);
    assert_eq!(conflict.data.unwrap()["current_interval_sec"], 120);
    for invalid in [
        json!({"session_id":session,"interval_sec":59,"expected_interval_sec":120}),
        json!({"session_id":session,"interval_sec":86_401,"expected_interval_sec":120}),
        json!({"session_id":session,"interval_sec":120,"expected_interval_sec":120,"revision":0}),
        json!({"session_id":session,"interval_sec":120}),
    ] {
        assert_eq!(
            fixture
                .call("tasknode.reminder.configure", invalid)
                .await
                .unwrap_err()
                .code,
            -32602
        );
    }
    assert_eq!(
        fixture
            .call("session.plan.get", json!({"session_id":session}))
            .await
            .unwrap(),
        configured,
        "configure is read-only apart from the interval"
    );
    assert_eq!(
        info["team"]["persistence"],
        format!(
            "sqlite_v{}",
            progressive_agent::storage::DATABASE_SCHEMA_VERSION
        )
    );
    let tasks_after = fixture
        .call("team.task.list", json!({"session_id":session}))
        .await
        .unwrap();
    assert_eq!(tasks_after[0]["revision"], task_revision);
    let _queued = fixture
        .call(
            "team.task.save",
            json!({"session_id":session,"task":{
                "subject":"queued internal work",
                "description":"saved through the real Core RPC",
                "priority":5
            }}),
        )
        .await
        .unwrap();
    let lock = fixture
        .call(
            "team.board.acquire",
            json!({"session_id":session,"key":"finding","owner_member_id":beta}),
        )
        .await
        .unwrap();
    let entry = fixture
        .call(
            "team.board.put",
            json!({
                "session_id":session,
                "key":"finding",
                "expected_revision":0,
                "text":"team conclusion",
                "lock_token":lock["lock_token"],
                "member_id":beta
            }),
        )
        .await
        .unwrap();
    assert_eq!(entry["revision"], 1);
    let history = fixture
        .call(
            "team.board.history",
            json!({"session_id":session,"key":"finding"}),
        )
        .await
        .unwrap();
    assert_eq!(history.as_array().unwrap().len(), 1);
    let full = fixture
        .call("team.get", json!({"session_id":session}))
        .await
        .unwrap();
    assert_eq!(full["tasks"].as_array().unwrap().len(), 2);
    assert_eq!(full["board"]["entries"].as_array().unwrap().len(), 1);
    assert_eq!(full["plan"]["revision"], 0);
    assert_eq!(full["capabilities"]["single_turn"], true);
    assert_eq!(full["capabilities"]["queue_stealing"], false);
    assert_eq!(full["capabilities"]["auto_dispatch"], false);

    // Provider failures are sanitized, persist a failed run/message, and still
    // perform exactly one provider call per invocation.
    let bad_selection = ModelSelection {
        provider_id: "bad".into(),
        model_id: "bad".into(),
    };
    let gamma = fixture
        .member(session, "gamma", Some(bad_selection), "")
        .await;
    let failed = fixture
        .call(
            "team.member.invoke",
            json!({"session_id":session,"member_id":gamma,"input":"secret input"}),
        )
        .await
        .unwrap_err();
    assert_eq!(failed.code, wire::NOT_READY);
    assert_eq!(failed.message, "member provider invocation failed");
    let data = failed.data.clone().unwrap();
    assert_eq!(data["http_status"], 401);
    assert!(data.get("kind").is_some());
    assert!(!failed.data.unwrap().to_string().contains(KEY));
    assert_eq!(fixture.mock.rejected(), 1);
    let gamma_messages = fixture
        .call(
            "team.message.list",
            json!({"session_id":session,"member_id":gamma,"limit":100}),
        )
        .await
        .unwrap();
    assert_eq!(gamma_messages.as_array().unwrap().len(), 1);
    assert_eq!(gamma_messages[0]["status"], "failed");
    let failed_again = fixture
        .call(
            "team.member.invoke",
            json!({"session_id":session,"member_id":gamma,"input":"second"}),
        )
        .await
        .unwrap_err();
    assert_eq!(failed_again.code, wire::NOT_READY);
    assert_eq!(fixture.mock.rejected(), 2);

    // No credential or provider body leaks into any normal read projection.
    let info = fixture.call("system.info", json!({})).await.unwrap();
    let view = fixture
        .call("team.get", json!({"session_id":session}))
        .await
        .unwrap();
    let listed = fixture
        .call(
            "team.message.list",
            json!({"session_id":session,"limit":100}),
        )
        .await
        .unwrap();
    for value in [&info, &view, &listed] {
        assert!(!value.to_string().contains(KEY));
    }

    fixture.core.shutdown();
    fixture.core.drain_runtime(Duration::from_secs(2)).await;
}

#[tokio::test]
async fn concurrent_member_invoke_has_one_running_turn_and_one_provider_call() {
    let fixture = fixture().await;
    let session = fixture.session().await;
    let member = fixture.member(session, "alpha", None, "").await;
    let first = fixture.call(
        "team.member.invoke",
        json!({"session_id":session,"member_id":member,"input":"slow"}),
    );
    let second = fixture.call(
        "team.member.invoke",
        json!({"session_id":session,"member_id":member,"input":"duplicate"}),
    );
    let (first, second) = tokio::join!(first, second);
    let (winner, loser) = match (first, second) {
        (Ok(winner), Err(loser)) | (Err(loser), Ok(winner)) => (winner, loser),
        (Ok(_), Ok(_)) => panic!("both concurrent invocations succeeded"),
        (Err(first), Err(second)) => {
            panic!("both concurrent invocations failed: {first:?}, {second:?}")
        }
    };
    assert_eq!(winner["run"]["status"], "completed");
    assert_eq!(loser.code, wire::CONFLICT);
    assert_eq!(
        fixture.mock.count(),
        1,
        "a busy member is rejected before a second provider request"
    );

    let third = fixture
        .call(
            "team.member.invoke",
            json!({"session_id":session,"member_id":member,"input":"after completion"}),
        )
        .await
        .unwrap();
    assert_eq!(third["run"]["status"], "completed");
    assert_eq!(fixture.mock.count(), 2);
}

impl Fixture {
    async fn start_team(&self) {
        self.core.recover_team_dispatches().await.unwrap();
        self.core.activate_services().unwrap();
        self.core.start_team_coordinator().await.unwrap();
        self.core.mark_initialized().unwrap();
        assert!(self.core.completion_read_ready());
        assert!(self.core.team_dispatch_ready());
    }

    async fn wait_count(&self, expected: usize) {
        for _ in 0..200 {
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

    async fn task(&self, session: Uuid, id: Uuid) -> Value {
        let tasks = self
            .call("team.task.list", json!({"session_id":session}))
            .await
            .unwrap();
        tasks
            .as_array()
            .unwrap()
            .iter()
            .find(|task| task["id"] == json!(id))
            .cloned()
            .expect("task")
    }

    async fn manual_task(
        &self,
        session: Uuid,
        member_id: Uuid,
        subject: &str,
        description: &str,
        tools: bool,
    ) -> Value {
        self.call(
            "team.task.save",
            json!({
                "session_id":session,
                "subject":subject,
                "description":description,
                "status":"in_progress",
                "assignment_mode":"manual",
                "owner_member_id":member_id,
                "tools":tools,
            }),
        )
        .await
        .unwrap()
    }

    async fn task_completions(&self, session: Uuid, task_id: Uuid) -> Vec<Value> {
        self.call(
            "team.completion.list",
            json!({"session_id":session,"limit":100}),
        )
        .await
        .unwrap()
        .as_array()
        .unwrap()
        .iter()
        .filter(|completion| completion["task_id"] == json!(task_id))
        .cloned()
        .collect()
    }
}

#[tokio::test]
async fn m5a_manual_stop_finish_race_has_one_stopped_completion_without_assistant() {
    let fixture = fixture().await;
    fixture.start_team().await;
    let session = fixture.session().await;
    let alpha = fixture.member(session, "alpha", None, "alpha").await;
    let mut events = fixture.core.events();
    let invoke = fixture.call(
        "team.member.invoke",
        json!({"session_id":session,"member_id":alpha,"input":"slow"}),
    );
    let stopper = async {
        tokio::time::sleep(Duration::from_millis(50)).await;
        fixture
            .call(
                "team.member.stop",
                json!({"session_id":session,"member_id":alpha}),
            )
            .await
            .unwrap()
    };
    let (invoked, _) = tokio::join!(invoke, stopper);
    let stopped = invoked.expect("stop returns a stable invocation");
    assert_eq!(stopped["outcome"], "stopped");
    assert_eq!(stopped["content"], "");
    assert_eq!(stopped["finish_reason"], "stopped");
    assert_eq!(stopped["run"]["status"], "failed");
    assert_eq!(stopped["run"]["error_kind"], "cancelled");

    let completions = fixture
        .call(
            "team.completion.list",
            json!({"session_id":session,"limit":10}),
        )
        .await
        .unwrap();
    assert_eq!(completions.as_array().unwrap().len(), 1);
    assert_eq!(completions[0]["status"], "stopped");
    assert_eq!(completions[0]["task_id"], Value::Null);
    let mut event_status = None;
    for _ in 0..10 {
        let event = tokio::time::timeout(Duration::from_secs(1), events.recv())
            .await
            .expect("stop activity event")
            .unwrap();
        if event["method"] == "team.activity" && event["params"]["kind"] == "completion" {
            event_status = event["params"]["status"].as_str().map(str::to_owned);
            break;
        }
    }
    assert_eq!(event_status.as_deref(), Some("stopped"));
    let messages = fixture
        .call(
            "team.message.list",
            json!({"session_id":session,"member_id":alpha,"limit":100}),
        )
        .await
        .unwrap();
    assert_eq!(messages.as_array().unwrap().len(), 1);
    assert_eq!(messages[0]["role"], "user");
    assert_eq!(messages[0]["status"], "failed");
    assert_eq!(fixture.mock.count(), 1);
}

#[tokio::test]
async fn m5a_no_runtime_keeps_recovery_history_readable_with_auto_false() {
    let temp = tempfile::tempdir().unwrap();
    let data = temp.path().join("data");
    let workspace = temp.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    let (session, member_id) = {
        let mut storage = Storage::open(&data, &workspace).unwrap();
        let info = storage
            .create_session(Uuid::new_v4(), "no runtime readiness")
            .unwrap();
        let session = info.id;
        storage.ensure_team(session).unwrap();
        let member = storage
            .create_member(session, "alpha", None, "alpha")
            .unwrap();
        storage
            .start_member_run(session, member.id, None, "orphan me")
            .unwrap();
        (session, member.id)
    };
    let core = Core::new(Storage::open(&data, &workspace).unwrap(), 8);
    core.recover_team_dispatches().await.unwrap();
    core.activate_services().unwrap();
    core.start_team_coordinator().await.unwrap();
    core.mark_initialized().unwrap();
    assert!(core.completion_read_ready());
    assert!(!core.team_dispatch_ready());

    let owner = Uuid::new_v4();
    let client = core
        .handle(owner, "client.open", json!({"key":"no-runtime-readiness"}))
        .await
        .unwrap()["client_ref"]
        .clone();
    let call = |method: &'static str, params: Value| {
        let core = core.clone();
        let client = client.clone();
        async move {
            let response = core
                .handle(
                    owner,
                    "rpc.dispatch",
                    json!({
                        "client_ref": client,
                        "request": wire::request(1, method, params),
                    }),
                )
                .await
                .unwrap();
            let response = &response["response"];
            if let Some(error) = response.get("error") {
                return Err(serde_json::from_value::<RpcError>(error.clone()).unwrap());
            }
            Ok(response.get("result").cloned().unwrap_or(Value::Null))
        }
    };

    let info = call("system.info", json!({})).await.unwrap();
    assert_eq!(info["team"]["auto_dispatch"], false);
    assert_eq!(
        info["team"]["persistence"],
        format!(
            "sqlite_v{}",
            progressive_agent::storage::DATABASE_SCHEMA_VERSION
        )
    );
    assert!(
        info["capabilities"]
            .as_array()
            .unwrap()
            .iter()
            .any(|value| value == "team.completion.list")
    );
    assert!(
        info["capabilities"]
            .as_array()
            .unwrap()
            .iter()
            .all(|value| value != "team.activity" && value != "team.auto_dispatch")
    );
    let completions = call(
        "team.completion.list",
        json!({"session_id":session,"limit":10}),
    )
    .await
    .unwrap();
    assert_eq!(completions.as_array().unwrap().len(), 1);
    assert_eq!(completions[0]["status"], "orphaned");
    assert_eq!(completions[0]["member_id"], json!(member_id));
    let view = call("team.get", json!({"session_id":session}))
        .await
        .unwrap();
    assert_eq!(view["capabilities"]["auto_dispatch"], false);
    assert_eq!(
        view["activity"]["recent_completions"][0]["status"],
        "orphaned"
    );
    assert_eq!(view["activity"]["active_runs"].as_array().unwrap().len(), 0);
}

#[tokio::test]
async fn direct_leader_message_wakes_once_and_requires_operation_id() {
    let fixture = fixture().await;
    fixture.start_team().await;
    let session = fixture.session().await;
    let sender = fixture
        .member(
            session,
            "alpha",
            Some(ModelSelection {
                provider_id: "mock".into(),
                model_id: "mock".into(),
            }),
            "alpha",
        )
        .await;
    let view = fixture
        .call("team.get", json!({"session_id":session}))
        .await
        .unwrap();
    let leader: Uuid = serde_json::from_value(view["leader"]["id"].clone()).unwrap();
    assert_eq!(view["capabilities"]["message_wake"], true);
    let operation = Uuid::new_v4();
    let first = fixture
        .call(
            "team.message.send",
            json!({"session_id":session,"sender_member_id":sender,
                "recipient_member_id":leader,"content":"please triage","operation_id":operation}),
        )
        .await
        .unwrap();
    assert_eq!(first["id"], json!(operation));
    fixture.wait_count(1).await;
    for _ in 0..200 {
        let state = fixture
            .call("session.state", json!({"session_id":session}))
            .await
            .unwrap();
        if state["active_run_id"].is_null()
            && state["inputs"]
                .as_array()
                .is_some_and(|inputs| !inputs.is_empty() && inputs[0]["consumed_by"].is_string())
        {
            assert_eq!(state["inputs"][0]["origin"], "team_message");
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let duplicate = fixture
        .call(
            "team.message.send",
            json!({"session_id":session,"sender_member_id":sender,
                "recipient_member_id":leader,"content":"please triage","operation_id":operation}),
        )
        .await
        .unwrap();
    assert_eq!(duplicate["id"], json!(operation));
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(
        fixture.mock.count(),
        1,
        "duplicate operation must not wake twice"
    );
    let reused = fixture
        .call(
            "team.message.send",
            json!({"session_id":session,"sender_member_id":sender,
                "recipient_member_id":leader,"content":"different","operation_id":operation}),
        )
        .await
        .unwrap_err();
    assert_eq!(
        reused.data.as_ref().unwrap()["code"],
        "team_message_operation_reused"
    );
    let missing = fixture
        .call(
            "team.message.send",
            json!({"session_id":session,"sender_member_id":sender,
                "recipient_member_id":leader,"content":"missing operation"}),
        )
        .await
        .unwrap_err();
    assert_eq!(missing.code, -32602);
    let messages_before = fixture
        .call(
            "team.message.list",
            json!({"session_id":session,"limit":100}),
        )
        .await
        .unwrap();
    let undirected = fixture
        .call(
            "team.message.send",
            json!({"session_id":session,"sender_member_id":sender,
                "recipient_member_id":Value::Null,"content":"external note"}),
        )
        .await
        .unwrap_err();
    assert_eq!(undirected.code, -32602);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(fixture.mock.count(), 1, "recipient NULL does not wake");
    let messages_after = fixture
        .call(
            "team.message.list",
            json!({"session_id":session,"limit":100}),
        )
        .await
        .unwrap();
    assert_eq!(
        messages_after.as_array().unwrap().len(),
        messages_before.as_array().unwrap().len()
    );
    let user_operation = Uuid::new_v4();
    fixture
        .call(
            "session.submit",
            json!({"session_id":session,"operation_id":user_operation,
                "text":"real user input"}),
        )
        .await
        .unwrap();
    fixture.wait_count(2).await;
}

async fn leader_message(fixture: &Fixture, session: Uuid, sender: Uuid, content: &str) -> Value {
    let team = fixture
        .call("team.get", json!({"session_id":session}))
        .await
        .unwrap();
    json!({"session_id":session,"sender_member_id":sender,
        "recipient_member_id":team["leader"]["id"],"content":content,"operation_id":Uuid::new_v4()})
}

async fn wait_idle_consumed_message(fixture: &Fixture, session: Uuid, id: &Value) -> Value {
    for _ in 0..200 {
        let state = fixture
            .call("session.state", json!({"session_id":session}))
            .await
            .unwrap();
        if state["active_run_id"].is_null()
            && state["inputs"]
                .as_array()
                .unwrap()
                .iter()
                .any(|input| &input["id"] == id && input["consumed_by"].is_string())
        {
            return state;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("message {id} was not consumed by an idle leader");
}

#[tokio::test]
async fn fresh_leader_message_wakes_stopped_leader_once_but_retry_cannot_undo_new_stop() {
    let fixture = fixture().await;
    fixture.start_team().await;
    let session = fixture.session().await;
    let sender = fixture.member(session, "sender", None, "sender").await;
    fixture
        .call(
            "session.stop",
            json!({"session_id":session,"mode":"immediate"}),
        )
        .await
        .unwrap();
    let args = leader_message(&fixture, session, sender, "fresh after stop").await;
    let gate = fixture.mock.gate_next();
    fixture
        .call("team.message.send", args.clone())
        .await
        .unwrap();
    fixture.wait_count(1).await;
    let running = fixture
        .call("session.state", json!({"session_id":session}))
        .await
        .unwrap();
    assert_eq!(running["controls"]["user_stopped"], false);
    assert!(running["active_run_id"].is_string());
    for _ in 0..3 {
        fixture
            .call("team.message.send", args.clone())
            .await
            .unwrap();
    }
    assert_eq!(
        fixture.mock.count(),
        1,
        "duplicates cannot start a concurrent owner"
    );
    gate.add_permits(1);
    wait_idle_consumed_message(&fixture, session, &args["operation_id"]).await;

    fixture
        .call(
            "session.stop",
            json!({"session_id":session,"mode":"immediate"}),
        )
        .await
        .unwrap();
    for _ in 0..3 {
        fixture
            .call("team.message.send", args.clone())
            .await
            .unwrap();
        fixture
            .core
            .retry_team_input_notify_for_test(session)
            .await
            .unwrap();
    }
    tokio::time::sleep(Duration::from_millis(150)).await;
    let stopped = fixture
        .call("session.state", json!({"session_id":session}))
        .await
        .unwrap();
    assert_eq!(stopped["controls"]["user_stopped"], true);
    assert!(stopped["active_run_id"].is_null());
    assert_eq!(fixture.mock.count(), 1);

    // A different operation after the newer Stop receives fresh authority.
    let fresh = leader_message(&fixture, session, sender, "fresh after newer stop").await;
    fixture
        .call("team.message.send", fresh.clone())
        .await
        .unwrap();
    fixture.wait_count(2).await;
    let state = wait_idle_consumed_message(&fixture, session, &fresh["operation_id"]).await;
    assert_eq!(state["controls"]["user_stopped"], false);
    fixture.call("team.message.send", fresh).await.unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(fixture.mock.count(), 2);
}

#[tokio::test]
async fn pending_old_message_and_completion_notify_cannot_undo_new_stop() {
    let fixture = fixture().await;
    fixture.start_team().await;
    let session = fixture.session().await;
    let sender = fixture.member(session, "sender", None, "sender").await;
    let task = fixture
        .manual_task(session, sender, "completion before stop", "", false)
        .await;
    fixture.core.fail_next_team_input_notify_for_test();
    fixture
        .call(
            "team.member.invoke",
            json!({"session_id":session,"member_id":sender,
        "task_id":task["id"],"input":"completion before stop"}),
        )
        .await
        .unwrap();
    assert_eq!(fixture.mock.count(), 1);
    let old = leader_message(&fixture, session, sender, "committed before stop").await;
    fixture.core.fail_next_team_input_notify_for_test();
    fixture
        .call("team.message.send", old.clone())
        .await
        .unwrap();
    fixture
        .call(
            "session.stop",
            json!({"session_id":session,"mode":"immediate"}),
        )
        .await
        .unwrap();
    for _ in 0..3 {
        fixture
            .call("team.message.send", old.clone())
            .await
            .unwrap();
        fixture
            .core
            .retry_team_input_notify_for_test(session)
            .await
            .unwrap();
    }
    tokio::time::sleep(Duration::from_millis(150)).await;
    let state = fixture
        .call("session.state", json!({"session_id":session}))
        .await
        .unwrap();
    assert_eq!(state["controls"]["user_stopped"], true);
    assert!(state["active_run_id"].is_null());
    assert_eq!(
        fixture.mock.count(),
        1,
        "only the member ran; neither notice may undo Stop"
    );
    let inputs = state["inputs"].as_array().unwrap();
    assert_eq!(inputs.len(), 2);
    assert!(inputs.iter().all(|input| input["consumed_by"].is_null()));
    assert!(
        inputs
            .iter()
            .any(|input| input["id"] == old["operation_id"] && input["origin"] == "team_message")
    );
    assert!(
        inputs
            .iter()
            .any(|input| input["origin"] == "team_manual_completion")
    );
}

#[tokio::test]
async fn fresh_leader_message_does_not_clear_review_or_budget_gate() {
    for (budget, review) in [(true, false), (false, true)] {
        let fixture = fixture().await;
        fixture.start_team().await;
        let session = fixture.session().await;
        // Seed durable safety controls before the first runtime hydrate. This
        // isolates each gate without manufacturing an unknown external effect.
        let db = rusqlite::Connection::open(fixture.data.join("storage.sqlite3")).unwrap();
        db.execute(
            "INSERT INTO session_controls(session_id,revision,user_stopped,budget_exhausted,needs_review)
             VALUES (?1,1,0,?2,?3) ON CONFLICT(session_id) DO UPDATE SET
             revision=revision+1,budget_exhausted=?2,needs_review=?3",
            rusqlite::params![session.to_string(), budget, review],
        ).unwrap();
        drop(db);
        fixture
            .core
            .retry_team_input_notify_for_test(session)
            .await
            .unwrap();
        let sender = fixture.member(session, "sender", None, "sender").await;
        fixture
            .call(
                "session.stop",
                json!({"session_id":session,"mode":"immediate"}),
            )
            .await
            .unwrap();
        let fresh = leader_message(&fixture, session, sender, "cannot clear safety gate").await;
        fixture
            .call("team.message.send", fresh.clone())
            .await
            .unwrap();
        fixture
            .call("team.message.send", fresh.clone())
            .await
            .unwrap();
        fixture
            .core
            .retry_team_input_notify_for_test(session)
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        let state = fixture
            .call("session.state", json!({"session_id":session}))
            .await
            .unwrap();
        assert_eq!(state["controls"]["user_stopped"], true);
        assert_eq!(state["controls"]["budget_exhausted"], budget);
        assert_eq!(state["controls"]["needs_review"], review);
        assert!(state["active_run_id"].is_null());
        assert_eq!(fixture.mock.count(), 0);
        assert!(state["inputs"].as_array().unwrap().iter().any(|input| {
            input["id"] == fresh["operation_id"] && input["consumed_by"].is_null()
        }));
    }
}

#[tokio::test]
async fn t35_manual_notice_survives_notify_failure_and_later_task_edits() {
    let fixture = seeded_fixture(true, |_| {}).await;
    fixture.start_team().await;
    let session = fixture.session().await;
    let member = fixture.member(session, "alpha", None, "alpha").await;
    let task = fixture
        .manual_task(session, member, "manual notify retry", "canonical", false)
        .await;
    let task_id: Uuid = serde_json::from_value(task["id"].clone()).unwrap();
    fixture.core.fail_next_team_input_notify_for_test();
    let invoked = fixture
        .call(
            "team.member.invoke",
            json!({"session_id":session,"member_id":member,
                "input":"manual notify retry\n\ncanonical","task_id":task_id}),
        )
        .await
        .unwrap();
    assert_eq!(invoked["run"]["status"], "completed");
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(
        fixture.mock.count(),
        1,
        "notify failure leaves the member call committed"
    );
    let completions = fixture
        .call(
            "team.completion.list",
            json!({"session_id":session,"limit":10}),
        )
        .await
        .unwrap();
    let completion = completions[0].clone();
    let completion_id: Uuid = serde_json::from_value(completion["id"].clone()).unwrap();
    assert_eq!(completion["notice_input_id"], completion["id"]);
    let state = fixture
        .call("session.state", json!({"session_id":session}))
        .await
        .unwrap();
    assert!(state["inputs"].as_array().unwrap().iter().any(|input| {
        input["id"] == json!(completion_id)
            && input["origin"] == "team_manual_completion"
            && input["consumed_by"].is_null()
    }));

    // Mutable task fields are not execution-time notice authority. The frozen
    // manual run provenance remains valid even after a later task edit.
    let connection =
        rusqlite::Connection::open(fixture._temp.path().join("data/storage.sqlite3")).unwrap();
    connection
        .execute(
            "UPDATE team_tasks SET assignment_mode='auto',status='blocked',
             subject='edited later',description='edited later',revision=revision+1 WHERE id=?1",
            [task_id.to_string()],
        )
        .unwrap();
    drop(connection);
    fixture
        .core
        .retry_team_input_notify_for_test(session)
        .await
        .unwrap();
    fixture.wait_count(2).await;
    wait_consumed_manual_input(&fixture, session, completion_id).await;
    assert_manual_completion_leader_request(&fixture.mock.request(1), &completion, "completed");
    let events = fixture
        .call(
            "session.events",
            json!({"session_id":session,"after_seq":"0"}),
        )
        .await
        .unwrap();
    assert_one_manual_completion_event(&events, completion_id);
    for _ in 0..3 {
        fixture
            .core
            .retry_team_input_notify_for_test(session)
            .await
            .unwrap();
    }
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(
        fixture.mock.count(),
        2,
        "duplicate notify must not add a leader turn"
    );
}

async fn wait_consumed_manual_input(fixture: &Fixture, session: Uuid, input_id: Uuid) {
    for _ in 0..200 {
        let state = fixture
            .call("session.state", json!({"session_id":session}))
            .await
            .unwrap();
        if state["active_run_id"].is_null()
            && state["inputs"].as_array().is_some_and(|inputs| {
                inputs.iter().any(|input| {
                    input["id"] == json!(input_id)
                        && input["origin"] == "team_manual_completion"
                        && input["consumed_by"].is_string()
                })
            })
        {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("manual completion input {input_id} was not consumed");
}

fn assert_manual_completion_leader_request(
    request: &Value,
    completion: &Value,
    expected_status: &str,
) {
    assert_eq!(completion["notice_input_id"], completion["id"]);
    let completion_id = completion["id"].as_str().unwrap();
    let member_id = completion["member_id"].as_str().unwrap();
    let run_id = completion["run_id"].as_str().unwrap();
    let task_id = completion["task_id"].as_str().unwrap();
    let blob = request["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|message| message["role"] == "user")
        .filter_map(|message| message["content"].as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(blob.contains("source=team_manual_completion"), "{blob}");
    assert!(blob.contains("manual_notice_version=1"));
    assert!(blob.contains("producer=manual_member_invoke"));
    assert!(blob.contains("Harness-recorded manual task-linked member run terminal result"));
    assert!(!blob.contains("Harness-recorded automatic member run terminal result"));
    assert!(!blob.contains("dispatch_id"));
    for expected in [completion_id, member_id, run_id, task_id] {
        assert!(blob.contains(expected), "missing {expected} in {blob}");
    }
    assert!(blob.contains("attempt=1"));
    assert!(blob.contains(&format!("status={expected_status}")));
    assert!(blob.contains(&format!("\"status\":\"{expected_status}\"")));
    assert!(blob.contains(completion["summary"].as_str().unwrap()));
    if expected_status == "failed" {
        assert!(blob.contains(completion["error_kind"].as_str().unwrap()));
        assert!(blob.contains(completion["error_code"].as_str().unwrap()));
    }
    let empty: Vec<Value> = Vec::new();
    let tools = request["tools"].as_array().unwrap_or(&empty);
    let names: std::collections::BTreeSet<String> = tools
        .iter()
        .filter_map(|tool| tool["function"]["name"].as_str())
        .map(str::to_owned)
        .collect();
    for forbidden in [
        "file_write",
        "file_edit",
        "command_execute",
        "task_plan_set",
        "kb_proposal_create",
    ] {
        assert!(
            !names.contains(forbidden),
            "manual completion exposed {forbidden}"
        );
    }
    if !tools.is_empty() {
        for required in ["file_read", "file_list", "file_glob", "file_search", "help"] {
            assert!(names.contains(required), "manual registry lacks {required}");
        }
    }
}

fn assert_one_manual_completion_event(fixture_events: &Value, completion_id: Uuid) {
    let events = fixture_events["events"].as_array().unwrap();
    let notices: Vec<_> = events
        .iter()
        .filter(|event| {
            event["type"] == "user.message"
                && event["payload"]["origin"] == "team_manual_completion"
                && event["payload"]["input_id"] == json!(completion_id)
        })
        .collect();
    assert_eq!(notices.len(), 1, "events response: {fixture_events}");
    let metadata = &notices[0]["payload"]["team_manual_completion"];
    assert_eq!(metadata["completion_id"], json!(completion_id));
    assert_eq!(metadata["manual_notice_version"], 1);
    assert_eq!(metadata["producer"], "manual_member_invoke");
    assert_eq!(metadata["attempt"], 1);
    assert!(notices[0]["payload"].get("team_completion").is_none());
    let snapshots: Vec<_> = events
        .iter()
        .filter(|event| {
            event["type"] == "request.snapshot"
                && event["payload"]["input_ids"]
                    .as_array()
                    .is_some_and(|ids| ids.contains(&json!(completion_id)))
        })
        .collect();
    assert_eq!(snapshots.len(), 1);
    assert_eq!(snapshots[0]["payload"]["input_ids"], json!([completion_id]));
}

#[tokio::test]
async fn t32a_capability_legacy_invoke_and_manual_task_success() {
    let fixture = fixture().await;
    let session = fixture.session().await;
    let member = fixture.member(session, "alpha", None, "alpha").await;
    let task = fixture
        .manual_task(session, member, "exact task", "  keep whitespace\n", false)
        .await;
    let task_id: Uuid = serde_json::from_value(task["id"].clone()).unwrap();
    let input = progressive_agent::team::task_input("exact task", "  keep whitespace\n");

    let info = fixture.call("system.info", json!({})).await.unwrap();
    assert!(
        !info["capabilities"]
            .as_array()
            .unwrap()
            .contains(&json!("team.member.task_invoke"))
    );
    assert_eq!(info["team"]["task_invoke"], false);
    let view = fixture
        .call("team.get", json!({"session_id":session}))
        .await
        .unwrap();
    assert_eq!(view["capabilities"]["task_invoke"], false);
    let not_ready = fixture
        .call(
            "team.member.invoke",
            json!({"session_id":session,"member_id":member,"input":input,"task_id":task_id}),
        )
        .await
        .unwrap_err();
    assert_eq!(not_ready.code, wire::NOT_READY);
    assert_eq!(fixture.mock.count(), 0);

    // Omitting task_id remains the original task-less producer even when the
    // new capability is not ready.
    let legacy = fixture
        .call(
            "team.member.invoke",
            json!({"session_id":session,"member_id":member,"input":"legacy"}),
        )
        .await
        .unwrap();
    assert_eq!(legacy["run"]["task_id"], Value::Null);
    assert_eq!(legacy["run"]["dispatch_id"], Value::Null);
    assert_eq!(fixture.mock.count(), 1);
    assert_eq!(
        fixture.task(session, task_id).await["status"],
        "in_progress"
    );

    fixture.start_team().await;
    assert!(fixture.core.task_invoke_ready());
    let info = fixture.call("system.info", json!({})).await.unwrap();
    assert!(
        info["capabilities"]
            .as_array()
            .unwrap()
            .contains(&json!("team.member.task_invoke"))
    );
    assert_eq!(info["team"]["task_invoke"], true);
    let view = fixture
        .call("team.get", json!({"session_id":session}))
        .await
        .unwrap();
    assert_eq!(view["capabilities"]["task_invoke"], true);

    let invoked = fixture
        .call(
            "team.member.invoke",
            json!({"session_id":session,"member_id":member,"input":input,"task_id":task_id}),
        )
        .await
        .unwrap();
    assert_eq!(invoked["run"]["task_id"], json!(task_id));
    assert_eq!(invoked["run"]["dispatch_id"], Value::Null);
    assert_eq!(invoked["run"]["status"], "completed");
    fixture.wait_count(3).await;
    let settled = fixture.task(session, task_id).await;
    assert_eq!(settled["status"], "completed");
    assert_eq!(settled["owner_member_id"], Value::Null);
    assert_eq!(
        settled["revision"],
        json!(task["revision"].as_u64().unwrap() + 1)
    );
    let completions = fixture.task_completions(session, task_id).await;
    assert_eq!(completions.len(), 1);
    assert_eq!(completions[0]["status"], "completed");
    assert_eq!(completions[0]["notice_input_id"], completions[0]["id"]);
    let completion_id: Uuid = serde_json::from_value(completions[0]["id"].clone()).unwrap();
    assert_manual_completion_leader_request(&fixture.mock.request(2), &completions[0], "completed");
    wait_consumed_manual_input(&fixture, session, completion_id).await;
    let events = fixture
        .call(
            "session.events",
            json!({"session_id":session,"after_seq":"0"}),
        )
        .await
        .unwrap();
    assert_one_manual_completion_event(&events, completion_id);
}

#[tokio::test]
async fn t32a_manual_task_failure_blocks_and_denies_history_retry() {
    let fixture = fixture().await;
    fixture.start_team().await;
    let session = fixture.session().await;
    let bad = ModelSelection {
        provider_id: "bad".into(),
        model_id: "bad".into(),
    };
    let member = fixture
        .member(session, "bad-member", Some(bad), "bad")
        .await;
    let task = fixture
        .manual_task(session, member, "will fail", "canonical", false)
        .await;
    let task_id: Uuid = serde_json::from_value(task["id"].clone()).unwrap();
    let error = fixture
        .call(
            "team.member.invoke",
            json!({"session_id":session,"member_id":member,"input":"will fail\n\ncanonical","task_id":task_id}),
        )
        .await
        .unwrap_err();
    assert_eq!(error.code, wire::NOT_READY);
    assert_eq!(fixture.mock.rejected(), 1);
    assert_eq!(fixture.mock.count(), 0);
    let blocked = fixture.task(session, task_id).await;
    assert_eq!(blocked["status"], "blocked");
    assert_eq!(blocked["owner_member_id"], Value::Null);
    assert_eq!(
        blocked["revision"],
        json!(task["revision"].as_u64().unwrap() + 1)
    );
    let completions = fixture.task_completions(session, task_id).await;
    assert_eq!(completions.len(), 1);
    assert_eq!(completions[0]["status"], "failed");
    assert_eq!(completions[0]["notice_input_id"], completions[0]["id"]);
    fixture.wait_count(1).await;
    let completion_id: Uuid = serde_json::from_value(completions[0]["id"].clone()).unwrap();
    assert_manual_completion_leader_request(&fixture.mock.request(0), &completions[0], "failed");
    wait_consumed_manual_input(&fixture, session, completion_id).await;
    let events = fixture
        .call(
            "session.events",
            json!({"session_id":session,"after_seq":"0"}),
        )
        .await
        .unwrap();
    assert_one_manual_completion_event(&events, completion_id);

    let retry = fixture
        .call(
            "team.task.save",
            json!({
                "session_id":session,
                "id":task_id,
                "expected_revision":blocked["revision"],
                "subject":"will fail",
                "description":"canonical",
                "status":"pending",
                "assignment_mode":"manual",
                "tools":false,
                "clear_owner":true,
            }),
        )
        .await
        .unwrap_err();
    assert_eq!(retry.code, wire::CONFLICT);
    assert!(format!("{retry:?}").contains("manual_history_unsupported"));
    assert_eq!(fixture.task(session, task_id).await, blocked);
    assert_eq!(fixture.mock.rejected(), 1);
}

#[tokio::test]
async fn t32a_manual_task_admission_rejects_without_side_effects() {
    let fixture = fixture().await;
    fixture.start_team().await;
    let session = fixture.session().await;
    let alpha = fixture.member(session, "alpha", None, "alpha").await;
    let beta = fixture.member(session, "beta", None, "beta").await;
    let gamma = fixture.member(session, "gamma", None, "gamma").await;
    let delta = fixture.member(session, "delta", None, "delta").await;
    let epsilon = fixture.member(session, "epsilon", None, "epsilon").await;

    let wrong_input = fixture
        .manual_task(session, alpha, "canonical", "body", false)
        .await;
    let wrong_input_id: Uuid = serde_json::from_value(wrong_input["id"].clone()).unwrap();
    let error = fixture
        .call(
            "team.member.invoke",
            json!({"session_id":session,"member_id":alpha,"input":"canonical\n\nBODY","task_id":wrong_input_id}),
        )
        .await
        .unwrap_err();
    assert_eq!(error.code, wire::CONFLICT);
    assert!(format!("{error:?}").contains("team_task_input_mismatch"));

    let wrong_owner = fixture
        .manual_task(session, beta, "owned by beta", "", false)
        .await;
    let wrong_owner_id: Uuid = serde_json::from_value(wrong_owner["id"].clone()).unwrap();
    let error = fixture
        .call(
            "team.member.invoke",
            json!({"session_id":session,"member_id":alpha,"input":"owned by beta","task_id":wrong_owner_id}),
        )
        .await
        .unwrap_err();
    assert_eq!(error.code, wire::CONFLICT);

    let pending = fixture
        .call(
            "team.task.save",
            json!({"session_id":session,"subject":"pending","assignment_mode":"manual","owner_member_id":gamma}),
        )
        .await
        .unwrap();
    let error = fixture
        .call(
            "team.member.invoke",
            json!({"session_id":session,"member_id":gamma,"input":"pending","task_id":pending["id"]}),
        )
        .await
        .unwrap_err();
    assert_eq!(error.code, wire::CONFLICT);

    let tools = fixture
        .manual_task(session, delta, "tools policy", "", true)
        .await;
    let error = fixture
        .call(
            "team.member.invoke",
            json!({"session_id":session,"member_id":delta,"input":"tools policy","task_id":tools["id"],"tools":false}),
        )
        .await
        .unwrap_err();
    assert_eq!(error.code, wire::CONFLICT);
    assert!(format!("{error:?}").contains("team_task_tools_mismatch"));

    // A blocked auto task cannot be taken by the coordinator while this test
    // proves that the manual producer rejects its assignment mode first.
    let auto = fixture
        .call(
            "team.task.save",
            json!({"session_id":session,"subject":"auto","status":"blocked","assignment_mode":"auto","owner_member_id":epsilon}),
        )
        .await
        .unwrap();
    let error = fixture
        .call(
            "team.member.invoke",
            json!({"session_id":session,"member_id":epsilon,"input":"auto","task_id":auto["id"]}),
        )
        .await
        .unwrap_err();
    assert_eq!(error.code, wire::CONFLICT);
    assert!(format!("{error:?}").contains("team_task_manual_binding_denied"));

    assert_eq!(fixture.mock.count(), 0);
    for task in [wrong_input, wrong_owner, pending, tools, auto] {
        let id: Uuid = serde_json::from_value(task["id"].clone()).unwrap();
        assert_eq!(fixture.task(session, id).await, task);
        assert!(fixture.task_completions(session, id).await.is_empty());
    }
}

#[tokio::test]
async fn t32a_concurrent_manual_invoke_and_task_save_have_one_winner() {
    let fixture = fixture().await;
    fixture.start_team().await;
    let session = fixture.session().await;
    let member = fixture.member(session, "alpha", None, "alpha").await;
    let task = fixture
        .manual_task(session, member, "slow", "", false)
        .await;
    let task_id: Uuid = serde_json::from_value(task["id"].clone()).unwrap();
    let first = fixture.call(
        "team.member.invoke",
        json!({"session_id":session,"member_id":member,"input":"slow","task_id":task_id}),
    );
    let second = fixture.call(
        "team.member.invoke",
        json!({"session_id":session,"member_id":member,"input":"slow","task_id":task_id}),
    );
    let (first, second) = tokio::join!(first, second);
    let (winner, loser) = match (first, second) {
        (Ok(winner), Err(loser)) | (Err(loser), Ok(winner)) => (winner, loser),
        other => panic!("expected exactly one invocation winner: {other:?}"),
    };
    assert_eq!(winner["run"]["status"], "completed");
    assert_eq!(loser.code, wire::CONFLICT);
    fixture.wait_count(2).await;
    assert_eq!(fixture.task(session, task_id).await["status"], "completed");
    let completions = fixture.task_completions(session, task_id).await;
    assert_eq!(completions.len(), 1);
    let completion_id: Uuid = serde_json::from_value(completions[0]["id"].clone()).unwrap();
    wait_consumed_manual_input(&fixture, session, completion_id).await;
    assert_eq!(
        fixture.mock.count(),
        2,
        "one member and one manual leader request"
    );

    let active = fixture
        .manual_task(session, member, "slow", "", false)
        .await;
    let active_id: Uuid = serde_json::from_value(active["id"].clone()).unwrap();
    let invoke = fixture.call(
        "team.member.invoke",
        json!({"session_id":session,"member_id":member,"input":"slow","task_id":active_id}),
    );
    let save = async {
        tokio::time::sleep(Duration::from_millis(20)).await;
        fixture
            .call(
                "team.task.save",
                json!({
                    "session_id":session,"id":active_id,"expected_revision":active["revision"],
                    "subject":"changed while active","status":"pending","assignment_mode":"auto",
                    "clear_owner":true,"tools":true,
                }),
            )
            .await
    };
    let (invoked, save) = tokio::join!(invoke, save);
    invoked.expect("manual invocation completes");
    let save = save.expect_err("active task execution intent is locked");
    assert_eq!(save.code, wire::CONFLICT);
    assert!(format!("{save:?}").contains("team_task_busy"));
    let settled = fixture.task(session, active_id).await;
    assert_eq!(settled["status"], "completed");
    assert_eq!(settled["subject"], "slow");
    assert_eq!(settled["assignment_mode"], "manual");
    assert_eq!(settled["tools"], false);
    fixture.wait_count(4).await;
    assert_eq!(
        fixture.mock.count(),
        4,
        "two member and two manual leader requests"
    );
}

#[tokio::test]
async fn t32a_stop_and_startup_recovery_block_manual_task_without_notice() {
    let fixture = fixture().await;
    fixture.start_team().await;
    let session = fixture.session().await;
    let member = fixture.member(session, "alpha", None, "alpha").await;
    let stopped = fixture
        .manual_task(session, member, "slow", "", false)
        .await;
    let stopped_id: Uuid = serde_json::from_value(stopped["id"].clone()).unwrap();
    let invoke = fixture.call(
        "team.member.invoke",
        json!({"session_id":session,"member_id":member,"input":"slow","task_id":stopped_id}),
    );
    let stop = async {
        tokio::time::sleep(Duration::from_millis(20)).await;
        fixture
            .call(
                "team.member.stop",
                json!({"session_id":session,"member_id":member}),
            )
            .await
    };
    let (invoked, stopped_result) = tokio::join!(invoke, stop);
    stopped_result.expect("stop succeeds");
    let invoked = invoked.expect("stopped invocation returns its durable outcome");
    assert_eq!(invoked["outcome"], "stopped");
    assert_eq!(invoked["run"]["dispatch_id"], Value::Null);
    let task = fixture.task(session, stopped_id).await;
    assert_eq!(task["status"], "blocked");
    assert_eq!(task["owner_member_id"], Value::Null);
    let completions = fixture.task_completions(session, stopped_id).await;
    assert_eq!(completions.len(), 1);
    assert_eq!(completions[0]["status"], "stopped");
    assert_eq!(completions[0]["notice_input_id"], Value::Null);
    assert_eq!(fixture.mock.count(), 1);

    // A fresh member/task exercises process-loss recovery rather than stop.
    let orphan_member = fixture.member(session, "orphan", None, "orphan").await;
    let orphan = fixture
        .manual_task(session, orphan_member, "slow", "", false)
        .await;
    let orphan_id: Uuid = serde_json::from_value(orphan["id"].clone()).unwrap();
    let mut invoke = Box::pin(fixture.call(
        "team.member.invoke",
        json!({"session_id":session,"member_id":orphan_member,"input":"slow","task_id":orphan_id}),
    ));
    let mut waited = Box::pin(fixture.wait_count(2));
    tokio::select! {
        _ = waited.as_mut() => {}
        result = invoke.as_mut() => panic!("orphan invocation returned before process loss: {result:?}"),
    }
    // Dropping the client futures simulates process loss: the durable running
    // row remains for startup recovery instead of becoming a normal stop.
    drop(waited);
    drop(invoke);
    let Fixture { _temp, core, .. } = fixture;
    core.begin_shutdown();
    drop(core);
    tokio::time::sleep(Duration::from_millis(400)).await;
    let data = _temp.path().join("data");
    let workspace = _temp.path().join("workspace");
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let report = storage.recover_team_dispatches("t32a-restart").unwrap();
    assert_eq!(report.orphaned_runs, 1);
    assert_eq!(report.orphaned_dispatches, 0);
    let task = storage
        .tasks(session)
        .unwrap()
        .into_iter()
        .find(|candidate| candidate.id == orphan_id)
        .unwrap();
    assert_eq!(task.status, "blocked");
    assert_eq!(task.owner_member_id, None);
    let completions = storage.completion_list(session, 100).unwrap();
    let completion = completions
        .iter()
        .find(|completion| completion.task_id == Some(orphan_id))
        .expect("orphan completion");
    assert_eq!(completion.status, "orphaned");
    assert_eq!(completion.notice_input_id, None);
}

#[tokio::test]
async fn pr3_queued_member_delivery_survives_restart_and_respects_stop() {
    use progressive_agent::team::MemberWaitTarget;

    let fixture = fixture().await;
    fixture.core.disable_skill_user_dir_for_test();
    fixture.core.recover_team_dispatches().await.unwrap();
    fixture.core.mark_initialized().unwrap();
    assert!(!fixture.core.team_dispatch_ready());

    // The cold scan's single inbox worker receives session IDs in sorted order.
    // Observe the runnable sample after the stopped session's admission check.
    let mut sessions = [fixture.session().await, fixture.session().await];
    sessions.sort_unstable();
    let [stopped_session, ready_session] = sessions;
    let accept = async |session, content| {
        let member = fixture.member(session, "recipient", None, "").await;
        let id = Uuid::new_v4();
        let accepted = fixture
            .call(
                "team.message.send",
                json!({"session_id":session,"recipient_member_id":member,
                    "operation_id":id,"content":content}),
            )
            .await
            .unwrap();
        assert_eq!(accepted["id"], json!(id));
        assert_eq!(accepted["recipient_member_id"], json!(member));
        assert_eq!(accepted["status"], "delivered");
        (member, id, accepted)
    };
    let (stopped_member, stopped_id, stopped_ack) = accept(stopped_session, "still waiting").await;
    let (ready_member, ready_id, ready_ack) = accept(ready_session, "first delivery").await;
    let stopped = fixture
        .call(
            "session.stop",
            json!({"session_id":stopped_session,"mode":"immediate"}),
        )
        .await
        .unwrap();
    assert_eq!(stopped["controls"]["user_stopped"], true);
    let workspace_id = fixture
        .call("session.get", json!({"session_id":ready_session}))
        .await
        .unwrap()["workspace_id"]
        .clone();
    assert_eq!(fixture.mock.count(), 0);
    fixture.core.drain_runtime(Duration::from_secs(2)).await;
    drop(fixture.core);

    let workspace = fixture._temp.path().join("workspace");
    let key_path = fixture._temp.path().join("provider.key");
    let store = Storage::open(&fixture.data, &workspace).unwrap();
    let original = |store: &Storage, session, member, id, accepted: &Value| {
        assert_eq!(
            json!(store.get_session(session).unwrap().workspace_id),
            workspace_id
        );
        let message = store
            .messages(session, Some(member), 10)
            .unwrap()
            .into_iter()
            .find(|row| row.id == id)
            .expect("the original accepted message");
        assert_eq!(json!(message), *accepted);
    };
    let queued = |store: &Storage, session, member, id, accepted: &Value| {
        original(store, session, member, id, accepted);
        // Unlike message_receipt, the wait lookup requires the delivery row
        // and distinguishes an unbound row from a bound, uninjected delivery.
        let wait = store
            .member_wait_result(session, MemberWaitTarget::Message(id))
            .unwrap();
        assert_eq!(wait["status"], "queued");
        assert_eq!(wait["message_id"], json!(id));
        assert_eq!(wait["member_id"], json!(member));
        assert!(wait["run_id"].is_null());
        assert!(wait["injected_at"].is_null());
        assert!(store.member_runs(session, member).unwrap().is_empty());
        assert!(store.completion_list(session, 10).unwrap().is_empty());
    };
    queued(
        &store,
        stopped_session,
        stopped_member,
        stopped_id,
        &stopped_ack,
    );
    queued(&store, ready_session, ready_member, ready_id, &ready_ack);
    let stopped_before = store.controls_versioned(stopped_session).unwrap();
    assert!(stopped_before.controls.user_stopped);
    assert_eq!(store.pending_member_delivery_sessions().unwrap(), sessions);
    assert!(
        store
            .pending_member_delivery(stopped_session, &Default::default())
            .unwrap()
            .is_none()
    );

    let core = Core::new(store, 8);
    core.configure_catalog_runtime(
        Arc::new(ToolHost::new(&workspace, ToolSettings::default()).unwrap()),
        mock_catalog(&fixture.mock, &key_path, false),
        PromptSettings::default(),
        RuntimeSettings::default(),
    )
    .await
    .unwrap();
    core.disable_skill_user_dir_for_test();
    let report = core.recover_team_dispatches().await.unwrap();
    assert_eq!(
        (
            report.orphaned_runs,
            report.orphaned_dispatches,
            report.completions
        ),
        (0, 0, 0)
    );
    core.activate_services().unwrap();
    core.start_team_coordinator().await.unwrap();
    assert!(!core.team_dispatch_ready());
    assert_eq!(fixture.mock.count(), 0);
    for member in [ready_member, stopped_member] {
        assert_eq!(member_run_count(&fixture.data, member), 0);
    }

    // This is the same-build startup behavior, not per-record cutover approval.
    // No caller resubmits either original message.
    core.mark_initialized().unwrap();
    let client = core
        .handle(fixture.owner, "client.open", json!({"key":"team-invoke"}))
        .await
        .unwrap()["client_ref"]
        .clone();
    let fixture = Fixture {
        core,
        client,
        ..fixture
    };
    let completion = tokio::time::timeout(Duration::from_secs(4), async {
        loop {
            let rows = fixture
                .call("team.completion.list", json!({"session_id":ready_session}))
                .await
                .unwrap();
            if let [completion] = rows.as_array().unwrap().as_slice() {
                break completion.clone();
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("one completion for the original queued delivery");
    assert_eq!(completion["status"], "completed");
    assert_eq!(completion["member_id"], json!(ready_member));
    fixture.core.drain_runtime(Duration::from_secs(2)).await;
    drop(fixture.core);
    let store = Storage::open(&fixture.data, &workspace).unwrap();
    queued(
        &store,
        stopped_session,
        stopped_member,
        stopped_id,
        &stopped_ack,
    );
    let stopped_after = store.controls_versioned(stopped_session).unwrap();
    assert!(stopped_after.controls.user_stopped);
    assert_eq!(stopped_after.revision, stopped_before.revision);
    original(&store, ready_session, ready_member, ready_id, &ready_ack);
    let runs = store.member_runs(ready_session, ready_member).unwrap();
    let [run] = runs.as_slice() else {
        panic!("expected one first run: {runs:?}")
    };
    assert_eq!(run.status, "completed");
    assert_eq!(json!(run.id), completion["run_id"]);
    assert_eq!((run.task_id, run.dispatch_id), (None, None));
    assert_eq!((run.steps_used, run.requests_used), (1, 1));
    let (bound_run, injected_at) = store.message_receipt(ready_id).unwrap();
    assert_eq!(bound_run, Some(run.id));
    let injected_at = injected_at.expect("durable first injection");
    assert!(
        store
            .pending_member_delivery(ready_session, &Default::default())
            .unwrap()
            .is_none()
    );
    assert_eq!(
        store.pending_member_delivery_sessions().unwrap(),
        vec![stopped_session]
    );

    // The existing completion notice can reach the leader as a separate
    // request. Count operator-to-worker headers instead of all model requests.
    let requests = fixture.mock.state.requests.lock().unwrap();
    let mut member_requests = requests.iter().filter_map(|request| {
        let text = request["messages"]
            .as_array()?
            .iter()
            .filter(|message| message["role"] == "user")
            .filter_map(|message| message["content"].as_str())
            .find(|text| {
                text.starts_with("[Harness-added metadata: source=team_message; message_id=")
                    && text
                        .lines()
                        .next()
                        .unwrap()
                        .contains("; sender_member_id=operator;")
            })?;
        Some((request, text))
    });
    let (request, text) = member_requests
        .next()
        .expect("the original message reached the mock");
    assert!(member_requests.next().is_none());
    assert!(request["tools"].as_array().is_none_or(Vec::is_empty));
    let header = text.lines().next().unwrap();
    assert!(header.contains(&format!("message_id={ready_id};")));
    assert!(header.contains(&format!(
        "; team_id={};",
        ready_ack["team_id"].as_str().unwrap()
    )));
    assert!(header.contains(&format!("; member_id={ready_member};")));
    assert!(header.contains(&format!("; injected_at={injected_at};")));
    assert!(text.ends_with("first delivery"));
    assert_eq!(fixture.mock.rejected(), 0);
}

fn member_run_count(data: &std::path::Path, member_id: Uuid) -> i64 {
    rusqlite::Connection::open(data.join("storage.sqlite3"))
        .unwrap()
        .query_row(
            "SELECT COUNT(*) FROM team_member_runs WHERE member_id=?1",
            [member_id.to_string()],
            |row| row.get(0),
        )
        .unwrap()
}
