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
    let queued = fixture
        .call(
            "team.task.save",
            json!({"session_id":session,"task":{
                "subject":"queued internal work",
                "description":"claim through the real Core RPC",
                "priority":5
            }}),
        )
        .await
        .unwrap();
    let claimed = fixture
        .call(
            "team.task.claim_next",
            json!({"session_id":session,"member_id":beta}),
        )
        .await
        .unwrap();
    assert_eq!(claimed["id"], queued["id"]);
    assert_eq!(claimed["owner_member_id"], beta.to_string());
    assert_eq!(claimed["status"], "in_progress");
    assert_eq!(claimed["revision"], 1);
    let busy = fixture
        .call(
            "team.task.claim_next",
            json!({"session_id":session,"member_id":beta}),
        )
        .await
        .unwrap_err();
    assert_eq!(busy.code, wire::CONFLICT);
    let delta = fixture.member(session, "delta", None, "").await;
    let no_ready_task = fixture
        .call(
            "team.task.claim_next",
            json!({"session_id":session,"member_id":delta}),
        )
        .await
        .unwrap();
    assert!(no_ready_task.is_null(), "an owned task is not queue-stolen");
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
    assert_eq!(full["capabilities"]["queue_stealing"], true);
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

    async fn wait_rejected(&self, expected: usize) {
        for _ in 0..200 {
            if self.mock.rejected() >= expected {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!(
            "rejected provider count did not reach {expected}: {}",
            self.mock.rejected()
        );
    }

    async fn wait_task_status(&self, session: Uuid, id: Uuid, expected: &str) -> Value {
        for _ in 0..400 {
            let task = self.task(session, id).await;
            if task["status"] == json!(expected) {
                return task;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!(
            "task {id} did not reach {expected}: {}",
            self.task(session, id).await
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
async fn m5a_auto_dispatch_requires_explicit_auto_and_completes_task() {
    let fixture = fixture().await;
    fixture.start_team().await;
    let session = fixture.session().await;
    fixture.member(session, "alpha", None, "alpha").await;

    let manual = fixture
        .call(
            "team.task.save",
            json!({"session_id":session,"subject":"manual task"}),
        )
        .await
        .unwrap();
    assert_eq!(manual["assignment_mode"], "manual");
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(fixture.mock.count(), 0);

    let auto = fixture
        .call(
            "team.task.save",
            json!({"session_id":session,"subject":"auto task","assignment_mode":"auto"}),
        )
        .await
        .unwrap();
    assert_eq!(auto["assignment_mode"], "auto");
    fixture.wait_count(1).await;
    let auto_id: Uuid = serde_json::from_value(auto["id"].clone()).unwrap();

    let admitted = fixture
        .wait_task_status(session, auto_id, "completed")
        .await;
    assert_eq!(admitted["owner_member_id"], Value::Null);
    assert_eq!(
        admitted["revision"],
        json!(auto["revision"].as_u64().unwrap() + 2),
        "admission and terminal closure each bump the task revision once"
    );
    let info = fixture.call("system.info", json!({})).await.unwrap();
    assert_eq!(info["team"]["auto_dispatch"], true);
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
    tokio::time::sleep(Duration::from_millis(80)).await;
    let task = fixture.task(session, auto_id).await;
    assert_eq!(
        task["status"], "completed",
        "auto dispatch closes the task on a successful finalize"
    );
    assert_eq!(task["owner_member_id"], Value::Null);
    fixture.wait_count(2).await;
    assert_eq!(
        fixture.mock.count(),
        2,
        "one member call and one completion notice; the task is not redispatched"
    );
    assert_eq!(
        fixture
            .task(
                session,
                serde_json::from_value(manual["id"].clone()).unwrap()
            )
            .await["status"],
        "pending"
    );

    let completions = fixture
        .call(
            "team.completion.list",
            json!({"session_id":session,"limit":10}),
        )
        .await
        .unwrap();
    assert_eq!(completions.as_array().unwrap().len(), 1);
    assert_eq!(completions[0]["status"], "completed");
    assert_eq!(completions[0]["task_id"], json!(auto_id));
    let activity = fixture
        .call("team.get", json!({"session_id":session}))
        .await
        .unwrap();
    assert_eq!(activity["capabilities"]["auto_dispatch"], true);
    assert_eq!(
        activity["activity"]["recent_completions"][0]["task_id"],
        json!(auto_id)
    );

    let beta = fixture.member(session, "beta", None, "beta").await;
    let reserved = fixture
        .call(
            "team.task.save",
            json!({"session_id":session,"subject":"reserved","assignment_mode":"auto","owner_member_id":beta}),
        )
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        fixture.mock.count(),
        2,
        "leader owner reservation is not auto-dispatched and adds no third request"
    );
    assert_eq!(reserved["owner_member_id"], json!(beta));
    assert_eq!(
        fixture
            .task(
                session,
                serde_json::from_value(reserved["id"].clone()).unwrap()
            )
            .await["status"],
        "pending"
    );
}

#[tokio::test]
async fn m5a_auto_two_idle_members_unique_dependencies_and_duplicate_notify() {
    let fixture = fixture().await;
    fixture.start_team().await;
    let session = fixture.session().await;
    let alpha = fixture.member(session, "alpha", None, "alpha").await;
    let beta = fixture.member(session, "beta", None, "beta").await;
    let first = fixture
        .call(
            "team.task.save",
            json!({"session_id":session,"subject":"slow","assignment_mode":"auto"}),
        )
        .await
        .unwrap();
    let second = fixture
        .call(
            "team.task.save",
            json!({"session_id":session,"subject":"slow","assignment_mode":"auto"}),
        )
        .await
        .unwrap();
    let first_id: Uuid = serde_json::from_value(first["id"].clone()).unwrap();
    let second_id: Uuid = serde_json::from_value(second["id"].clone()).unwrap();
    fixture.wait_count(2).await;
    tokio::time::sleep(Duration::from_millis(20)).await;

    let first_task = fixture.task(session, first_id).await;
    let second_task = fixture.task(session, second_id).await;
    assert_eq!(first_task["status"], "in_progress");
    assert_eq!(second_task["status"], "in_progress");
    let mut owners = vec![
        first_task["owner_member_id"].clone(),
        second_task["owner_member_id"].clone(),
    ];
    owners.sort_by_key(|value| value.to_string());
    let mut expected = vec![json!(alpha), json!(beta)];
    expected.sort_by_key(|value| value.to_string());
    assert_eq!(owners, expected);
    assert_eq!(fixture.mock.count(), 2);

    for _ in 0..5 {
        fixture.core.notify_team_session(session);
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        fixture.mock.count(),
        2,
        "duplicate notify does not duplicate runs"
    );

    let dependent = fixture
        .call(
            "team.task.save",
            json!({"session_id":session,"subject":"dependent","assignment_mode":"auto","blocked_by":[first_id]}),
        )
        .await
        .unwrap();
    let dependent_id: Uuid = serde_json::from_value(dependent["id"].clone()).unwrap();
    assert_eq!(dependent["status"], "pending");
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        fixture.mock.count(),
        2,
        "dependency blocks admission while the first task runs"
    );
    assert_eq!(
        fixture.task(session, dependent_id).await["status"],
        "pending"
    );

    let first_done = fixture
        .wait_task_status(session, first_id, "completed")
        .await;
    assert_eq!(first_done["owner_member_id"], Value::Null);
    let second_done = fixture
        .wait_task_status(session, second_id, "completed")
        .await;
    assert_eq!(second_done["owner_member_id"], Value::Null);
    fixture.wait_count(3).await;
    let dependent_done = fixture
        .wait_task_status(session, dependent_id, "completed")
        .await;
    assert_eq!(dependent_done["owner_member_id"], Value::Null);
    assert_eq!(fixture.mock.count(), 3);
}

#[tokio::test]
async fn m5a_auto_failure_blocks_without_redispatch_and_explicit_requeue_dispatches() {
    let fixture = fixture().await;
    fixture.start_team().await;
    let mut events = fixture.core.events();
    let session = fixture.session().await;
    let bad_selection = ModelSelection {
        provider_id: "bad".into(),
        model_id: "bad".into(),
    };
    let alpha = fixture
        .member(session, "alpha", Some(bad_selection), "alpha")
        .await;
    let task = fixture
        .call(
            "team.task.save",
            json!({"session_id":session,"subject":"will fail","assignment_mode":"auto"}),
        )
        .await
        .unwrap();
    let task_id: Uuid = serde_json::from_value(task["id"].clone()).unwrap();
    fixture.wait_rejected(1).await;
    let blocked = fixture.wait_task_status(session, task_id, "blocked").await;
    assert_eq!(blocked["owner_member_id"], Value::Null);
    assert_eq!(
        blocked["revision"],
        json!(task["revision"].as_u64().unwrap() + 2),
        "admission and failed closure each bump the task revision once"
    );
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(
        fixture.mock.rejected(),
        1,
        "a failed auto task is never redispatched automatically"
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
    assert_eq!(completions[0]["task_id"], json!(task_id));
    assert_eq!(completions[0]["member_id"], json!(alpha));

    let mut completion_event = false;
    for _ in 0..20 {
        let Ok(Ok(event)) = tokio::time::timeout(Duration::from_millis(500), events.recv()).await
        else {
            break;
        };
        if event["method"] == "team.activity" && event["params"]["kind"] == "completion" {
            let params = &event["params"];
            assert!(params.get("prompt").is_none());
            assert!(params.get("output").is_none());
            assert_eq!(params["status"], "failed");
            assert_eq!(params["task_status"], "blocked");
            completion_event = true;
            break;
        }
    }
    assert!(
        completion_event,
        "a failed auto finalize broadcasts one completion activity event"
    );

    let revision = blocked["revision"].as_u64().unwrap();
    let requeued = fixture
        .call(
            "team.task.save",
            json!({"session_id":session,"id":task_id,"expected_revision":revision,
                   "subject":"will fail","status":"pending","assignment_mode":"auto"}),
        )
        .await
        .unwrap();
    assert_eq!(requeued["status"], "pending");
    assert_eq!(requeued["owner_member_id"], Value::Null);
    assert_eq!(requeued["revision"], json!(revision + 1));
    fixture.wait_rejected(2).await;
    let blocked_again = fixture.wait_task_status(session, task_id, "blocked").await;
    assert_eq!(blocked_again["owner_member_id"], Value::Null);
    assert_eq!(
        blocked_again["revision"],
        json!(revision + 3),
        "explicit save, admission and failed closure each bump the revision once"
    );
    let database = rusqlite::Connection::open(fixture.data.join("storage.sqlite3")).unwrap();
    let run_attempts: Vec<i64> = {
        let mut statement = database
            .prepare(
                "SELECT attempt FROM team_member_runs WHERE task_id=?1
                 ORDER BY created_at,rowid,id",
            )
            .unwrap();
        statement
            .query_map([task_id.to_string()], |row| row.get(0))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
    };
    assert_eq!(
        run_attempts,
        vec![1, 2],
        "real Core persists attempt=2 on the redispatch run"
    );
    let dispatch_attempts: Vec<i64> = {
        let mut statement = database
            .prepare(
                "SELECT attempt FROM team_task_dispatches WHERE task_id=?1
                 ORDER BY created_at,rowid,id",
            )
            .unwrap();
        statement
            .query_map([task_id.to_string()], |row| row.get(0))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
    };
    assert_eq!(
        dispatch_attempts,
        vec![1, 2],
        "dispatch attempt matches the run attempt"
    );
    drop(database);
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(
        fixture.mock.rejected(),
        2,
        "explicit re-enqueue dispatches exactly once more"
    );
    let completions = fixture
        .call(
            "team.completion.list",
            json!({"session_id":session,"limit":10}),
        )
        .await
        .unwrap();
    assert_eq!(completions.as_array().unwrap().len(), 2);
    assert!(
        completions
            .as_array()
            .unwrap()
            .iter()
            .all(|completion| completion["status"] == "failed")
    );
    let denied = fixture
        .call(
            "team.task.save",
            json!({"session_id":session,"id":task_id,
                   "expected_revision":blocked_again["revision"].as_u64().unwrap(),
                   "subject":"will fail","status":"pending","assignment_mode":"auto"}),
        )
        .await
        .unwrap_err();
    assert_eq!(
        denied.data.as_ref().unwrap()["code"],
        "team_task_redispatch_denied"
    );
    assert_eq!(
        denied.data.as_ref().unwrap()["reasons"],
        json!(["attempt_limit"])
    );
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(
        fixture.mock.rejected(),
        2,
        "a second failed attempt cannot be requeued and makes no third provider request"
    );
}

#[tokio::test]
async fn m5a_auto_failure_task_trigger_mismatch_keeps_cancelled_and_completes_once() {
    let fixture = fixture().await;
    fixture.start_team().await;
    let mut events = fixture.core.events();
    let session = fixture.session().await;
    let bad_selection = ModelSelection {
        provider_id: "bad".into(),
        model_id: "bad".into(),
    };
    let alpha = fixture
        .member(session, "alpha", Some(bad_selection), "alpha")
        .await;
    let db_path = fixture._temp.path().join("data/storage.sqlite3");
    let db = rusqlite::Connection::open(&db_path).unwrap();
    // Test-only schema trigger: the failure finalizer updates the run first, so
    // this moves the task to cancelled before the finalizer's own
    // status/owner CAS. The CAS must then miss without turning the finalize late.
    db.execute_batch(
        "CREATE TRIGGER m5a_task_cancel_on_run_failure
         AFTER UPDATE OF status ON team_member_runs
         WHEN OLD.status='running' AND NEW.status='failed' AND NEW.task_id IS NOT NULL
         BEGIN
           UPDATE team_tasks SET status='cancelled',revision=revision+1,
             updated_at=NEW.finished_at
           WHERE id=NEW.task_id AND status='in_progress';
         END;",
    )
    .unwrap();
    drop(db);

    let task = fixture
        .call(
            "team.task.save",
            json!({"session_id":session,"subject":"slow","assignment_mode":"auto"}),
        )
        .await
        .unwrap();
    let task_id: Uuid = serde_json::from_value(task["id"].clone()).unwrap();
    let initial_revision = task["revision"].as_u64().unwrap();
    fixture.wait_rejected(1).await;
    let cancelled = fixture
        .wait_task_status(session, task_id, "cancelled")
        .await;
    assert_eq!(cancelled["owner_member_id"], json!(alpha));
    assert_eq!(
        cancelled["revision"],
        json!(initial_revision + 2),
        "admission and the test trigger each bump the task revision once; the finalize CAS misses"
    );

    let mut completion = None;
    for _ in 0..50 {
        let event = tokio::time::timeout(Duration::from_secs(2), events.recv())
            .await
            .expect("team.activity completion event")
            .unwrap();
        if event["method"] == "team.activity" && event["params"]["kind"] == "completion" {
            completion = Some(event["params"].clone());
            break;
        }
    }
    let completion = completion.expect("the failed auto finalize broadcasts one completion");
    assert_eq!(completion["session_id"], json!(session));
    assert_eq!(completion["status"], "failed");
    assert_eq!(
        completion["task_status"], "cancelled",
        "the activity reports the actual task row, not the skipped blocked write"
    );
    assert_eq!(completion["task_id"], json!(task_id));
    assert_eq!(completion["member_id"], json!(alpha));
    assert!(completion.get("prompt").is_none());
    assert!(completion.get("output").is_none());
    assert!(
        !completion.to_string().contains("slow"),
        "the completion activity never leaks the task prompt"
    );

    let completions = fixture
        .call(
            "team.completion.list",
            json!({"session_id":session,"limit":10}),
        )
        .await
        .unwrap();
    let completions = completions.as_array().unwrap();
    assert_eq!(completions.len(), 1);
    let completion_row = &completions[0];
    assert_eq!(completion_row["status"], "failed");
    assert_eq!(completion_row["task_id"], json!(task_id));
    assert_eq!(completion_row["member_id"], json!(alpha));
    assert_eq!(completion_row["error_kind"], "http");
    assert_eq!(completion_row["error_code"], "http_status");
    let run_id: Uuid = serde_json::from_value(completion_row["run_id"].clone()).unwrap();
    assert_eq!(completion["run_id"], json!(run_id));

    let db = rusqlite::Connection::open(&db_path).unwrap();
    let (dispatch_id, dispatch_run_id, dispatch_status): (String, String, String) = db
        .query_row(
            "SELECT id,run_id,status FROM team_task_dispatches WHERE task_id=?1",
            [task_id.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(dispatch_status, "failed");
    assert_eq!(dispatch_run_id, run_id.to_string());
    assert_eq!(completion["dispatch_id"], json!(dispatch_id));
    let (run_status, run_error_kind, run_error_code, http_status, output): (
        String,
        Option<String>,
        Option<String>,
        Option<i64>,
        Option<String>,
    ) = db
        .query_row(
            "SELECT status,error_kind,error_code,http_status,output
             FROM team_member_runs WHERE id=?1",
            [run_id.to_string()],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )
        .unwrap();
    assert_eq!(run_status, "failed");
    assert_eq!(run_error_kind.as_deref(), Some("http"));
    assert_eq!(run_error_code.as_deref(), Some("http_status"));
    assert_eq!(http_status, Some(401));
    assert_eq!(output, None);
    drop(db);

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

    tokio::time::sleep(Duration::from_millis(600)).await;
    let mut extra_completions = 0;
    while let Ok(event) = events.try_recv() {
        if event["method"] == "team.activity" && event["params"]["kind"] == "completion" {
            extra_completions += 1;
        }
    }
    assert_eq!(
        extra_completions, 0,
        "no second completion activity follows the mismatched task CAS"
    );
    assert_eq!(
        fixture.mock.rejected(),
        1,
        "the cancelled task is never redispatched automatically"
    );
    assert_eq!(
        fixture.mock.count(),
        1,
        "the externally cancelled task still emits its single failed completion notice"
    );
    let settled = fixture.task(session, task_id).await;
    assert_eq!(settled["status"], "cancelled");
    assert_eq!(settled["owner_member_id"], json!(alpha));
    assert_eq!(settled["revision"], json!(initial_revision + 2));
    let completions = fixture
        .call(
            "team.completion.list",
            json!({"session_id":session,"limit":10}),
        )
        .await
        .unwrap();
    assert_eq!(completions.as_array().unwrap().len(), 1);
    assert_eq!(completions[0]["status"], "failed");
    let view = fixture
        .call("team.get", json!({"session_id":session}))
        .await
        .unwrap();
    assert!(
        view["activity"]["active_dispatches"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert!(
        view["activity"]["active_runs"]
            .as_array()
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn m5a_auto_late_result_after_stop_writes_no_second_completion_or_event() {
    let fixture = fixture().await;
    fixture.start_team().await;
    let mut events = fixture.core.events();
    let session = fixture.session().await;
    let alpha = fixture.member(session, "alpha", None, "alpha").await;
    let task = fixture
        .call(
            "team.task.save",
            json!({"session_id":session,"subject":"slow","assignment_mode":"auto"}),
        )
        .await
        .unwrap();
    let task_id: Uuid = serde_json::from_value(task["id"].clone()).unwrap();
    let admitted = fixture
        .wait_task_status(session, task_id, "in_progress")
        .await;
    let admitted_revision = admitted["revision"].as_u64().unwrap();
    fixture.wait_count(1).await;
    tokio::time::sleep(Duration::from_millis(20)).await;
    fixture
        .call(
            "team.member.stop",
            json!({"session_id":session,"member_id":alpha}),
        )
        .await
        .unwrap();
    let mut completions = Vec::new();
    for _ in 0..100 {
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
    tokio::time::sleep(Duration::from_millis(600)).await;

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
        "a late provider result never writes a second completion"
    );
    assert_eq!(completions[0]["status"], "stopped");
    let task = fixture.task(session, task_id).await;
    assert_eq!(task["status"], "blocked");
    assert_eq!(task["owner_member_id"], Value::Null);
    assert_eq!(
        task["revision"],
        json!(admitted_revision + 1),
        "stopping an active auto dispatch blocks the task for review once"
    );

    let mut completion_events = 0;
    while let Ok(event) = events.try_recv() {
        if event["method"] == "team.activity" && event["params"]["kind"] == "completion" {
            completion_events += 1;
            assert_eq!(event["params"]["status"], "stopped");
        }
    }
    assert_eq!(
        completion_events, 1,
        "the late finalize must not repeat the stop completion notification"
    );
    assert_eq!(fixture.mock.count(), 1);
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
async fn m5a_auto_dispatch_is_scoped_to_one_team_and_has_no_tools() {
    let fixture = fixture().await;
    fixture.start_team().await;
    let first_session = fixture.session().await;
    let second_session = fixture.session().await;
    let first_member = fixture.member(first_session, "alpha", None, "alpha").await;
    let second_member = fixture.member(second_session, "beta", None, "beta").await;
    let first_task = fixture
        .call(
            "team.task.save",
            json!({"session_id":first_session,"subject":"first team task","assignment_mode":"auto"}),
        )
        .await
        .unwrap();
    let second_task = fixture
        .call(
            "team.task.save",
            json!({"session_id":second_session,"subject":"second team task","assignment_mode":"auto"}),
        )
        .await
        .unwrap();
    let first_task_id: Uuid = serde_json::from_value(first_task["id"].clone()).unwrap();
    let second_task_id: Uuid = serde_json::from_value(second_task["id"].clone()).unwrap();
    fixture.wait_count(4).await;
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(
        fixture.mock.count(),
        4,
        "two teams each produce one member request and one leader completion notice"
    );
    let request = fixture.mock.last_request();
    assert!(
        request.get("tools").is_none(),
        "auto member turn has no tools loop"
    );
    let first_completions = fixture
        .call(
            "team.completion.list",
            json!({"session_id":first_session,"limit":10}),
        )
        .await
        .unwrap();
    let second_completions = fixture
        .call(
            "team.completion.list",
            json!({"session_id":second_session,"limit":10}),
        )
        .await
        .unwrap();
    assert_eq!(first_completions.as_array().unwrap().len(), 1);
    assert_eq!(second_completions.as_array().unwrap().len(), 1);
    assert_eq!(first_completions[0]["task_id"], json!(first_task_id));
    assert_eq!(second_completions[0]["task_id"], json!(second_task_id));
    assert_eq!(first_completions[0]["member_id"], json!(first_member));
    assert_eq!(second_completions[0]["member_id"], json!(second_member));
}

#[tokio::test]
async fn m5a_team_activity_is_ephemeral_and_carries_no_prompt_output() {
    let fixture = fixture().await;
    fixture.start_team().await;
    let mut events = fixture.core.events();
    let session = fixture.session().await;
    fixture.member(session, "alpha", None, "alpha").await;
    let task = fixture
        .call(
            "team.task.save",
            json!({"session_id":session,"subject":"activity task","assignment_mode":"auto"}),
        )
        .await
        .unwrap();
    let task_id: Uuid = serde_json::from_value(task["id"].clone()).unwrap();
    let mut seen = Vec::new();
    let mut completion_status = None;
    let mut completion_task_status = None;
    for _ in 0..50 {
        let event = tokio::time::timeout(Duration::from_secs(2), events.recv())
            .await
            .expect("team.activity event")
            .unwrap();
        if event["method"] == "team.activity" {
            let params = &event["params"];
            assert!(params.get("prompt").is_none());
            assert!(params.get("output").is_none());
            assert_eq!(params["session_id"], json!(session));
            let kind = params["kind"].as_str().unwrap_or("").to_owned();
            if kind == "completion" {
                completion_status = params["status"].as_str().map(str::to_owned);
                completion_task_status = params["task_status"].as_str().map(str::to_owned);
            }
            seen.push(kind);
            if seen.iter().any(|kind| kind == "completion") {
                break;
            }
        }
    }
    assert!(
        seen.iter().any(|kind| kind == "dispatch"),
        "dispatch event: {seen:?}"
    );
    assert!(
        seen.iter().any(|kind| kind == "completion"),
        "completion event: {seen:?}"
    );
    assert_eq!(completion_status.as_deref(), Some("completed"));
    assert_eq!(
        completion_task_status.as_deref(),
        Some("completed"),
        "completion payload reports the task status read after the finalize"
    );
    let closed = fixture.task(session, task_id).await;
    assert_eq!(closed["status"], "completed");
    assert_eq!(closed["owner_member_id"], Value::Null);
}

#[tokio::test]
async fn m5a_begin_shutdown_writes_no_completion_and_restart_orphans_the_active_run() {
    let fixture = fixture().await;
    fixture.start_team().await;
    let session = fixture.session().await;
    fixture.member(session, "alpha", None, "alpha").await;
    let task = fixture
        .call(
            "team.task.save",
            json!({"session_id":session,"subject":"slow","assignment_mode":"auto"}),
        )
        .await
        .unwrap();
    let task_id: Uuid = serde_json::from_value(task["id"].clone()).unwrap();
    fixture.wait_count(1).await;
    tokio::time::sleep(Duration::from_millis(20)).await;

    let Fixture { _temp, core, .. } = fixture;
    core.begin_shutdown();
    assert!(!core.completion_read_ready());
    assert!(!core.team_dispatch_ready());
    let mut events = core.events();
    drop(core);
    tokio::time::sleep(Duration::from_millis(400)).await;
    while let Ok(event) = events.try_recv() {
        assert!(
            event["method"] != "team.activity" || event["params"]["kind"] != "completion",
            "shutdown must not broadcast a completion activity event"
        );
    }
    let data = _temp.path().join("data");
    let workspace = _temp.path().join("workspace");
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let report = storage.recover_team_dispatches("restart-epoch").unwrap();
    assert_eq!(report.orphaned_runs, 1);
    let completions = storage.completion_list(session, 10).unwrap();
    assert_eq!(completions.len(), 1);
    assert_eq!(completions[0].status, "orphaned");
    assert_eq!(completions[0].task_id, Some(task_id));
    let task = storage
        .tasks(session)
        .unwrap()
        .into_iter()
        .find(|candidate| candidate.id == task_id)
        .unwrap();
    assert_eq!(task.status, "blocked");
    assert_eq!(task.owner_member_id, None);
}

#[tokio::test]
async fn m5a_startup_auto_waits_for_mark_and_then_dispatches_pending_task() {
    let fixture = fixture().await;
    let session = fixture.session().await;
    fixture.member(session, "alpha", None, "alpha").await;
    fixture
        .call(
            "team.task.save",
            json!({"session_id":session,"subject":"startup","assignment_mode":"auto"}),
        )
        .await
        .unwrap();
    fixture.core.recover_team_dispatches().await.unwrap();
    fixture.core.activate_services().unwrap();
    fixture.core.start_team_coordinator().await.unwrap();
    assert!(!fixture.core.team_dispatch_ready());
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(fixture.mock.count(), 0, "no dispatch before mark");
    fixture.core.mark_initialized().unwrap();
    assert!(fixture.core.team_dispatch_ready());
    fixture.wait_count(1).await;
    assert_eq!(fixture.mock.count(), 1);
}

#[tokio::test]
async fn m5a_manual_success_wakes_coordinator_for_a_task_saved_while_busy() {
    let fixture = fixture().await;
    fixture.start_team().await;
    let session = fixture.session().await;
    let alpha = fixture.member(session, "alpha", None, "alpha").await;
    let invoke = fixture.call(
        "team.member.invoke",
        json!({"session_id":session,"member_id":alpha,"input":"slow"}),
    );
    let save = async {
        tokio::time::sleep(Duration::from_millis(20)).await;
        fixture
            .call(
                "team.task.save",
                json!({"session_id":session,"subject":"after manual success","assignment_mode":"auto"}),
            )
            .await
            .unwrap()
    };
    let (manual, task) = tokio::join!(invoke, save);
    let manual = manual.expect("manual success");
    assert_eq!(manual["outcome"], "completed");
    let task_id: Uuid = serde_json::from_value(task["id"].clone()).unwrap();
    fixture.wait_count(2).await;
    let closed = fixture
        .wait_task_status(session, task_id, "completed")
        .await;
    assert_eq!(closed["owner_member_id"], Value::Null);
    assert_eq!(fixture.mock.count(), 2);
}

#[tokio::test]
async fn m5a_manual_empty_text_terminal_wakes_coordinator() {
    let fixture = fixture().await;
    fixture
        .mock
        .state
        .replies
        .lock()
        .unwrap()
        .push_front(String::new());
    fixture.start_team().await;
    let session = fixture.session().await;
    let alpha = fixture.member(session, "alpha", None, "alpha").await;
    let invoke = fixture.call(
        "team.member.invoke",
        json!({"session_id":session,"member_id":alpha,"input":"slow"}),
    );
    let save = async {
        tokio::time::sleep(Duration::from_millis(20)).await;
        fixture
            .call(
                "team.task.save",
                json!({"session_id":session,"subject":"after manual empty","assignment_mode":"auto"}),
            )
            .await
            .unwrap()
    };
    let (manual, task) = tokio::join!(invoke, save);
    let error = manual.expect_err("empty text is a protocol failure");
    assert_eq!(error.code, wire::NOT_READY);
    assert_eq!(error.data.as_ref().unwrap()["code"], "member_no_text");
    let task_id: Uuid = serde_json::from_value(task["id"].clone()).unwrap();
    fixture.wait_count(2).await;
    let closed = fixture
        .wait_task_status(session, task_id, "completed")
        .await;
    assert_eq!(closed["owner_member_id"], Value::Null);
    assert_eq!(fixture.mock.count(), 2);
}

#[tokio::test]
async fn m5a_auto_provider_sees_running_dispatch_activity() {
    let fixture = fixture().await;
    fixture.start_team().await;
    let session = fixture.session().await;
    fixture.member(session, "alpha", None, "alpha").await;
    let task = fixture
        .call(
            "team.task.save",
            json!({"session_id":session,"subject":"slow","assignment_mode":"auto"}),
        )
        .await
        .unwrap();
    let task_id: Uuid = serde_json::from_value(task["id"].clone()).unwrap();
    fixture.wait_count(1).await;
    let view = fixture
        .call("team.get", json!({"session_id":session}))
        .await
        .unwrap();
    assert_eq!(
        view["activity"]["active_dispatches"][0]["status"],
        "running"
    );
    assert_eq!(
        view["activity"]["active_dispatches"][0]["task_id"],
        json!(task_id)
    );
    tokio::time::sleep(Duration::from_millis(250)).await;
}

#[tokio::test]
async fn m5a_dispatch_cancelled_between_admission_and_running_never_calls_provider() {
    let fixture = fixture().await;
    fixture.start_team().await;
    let session = fixture.session().await;
    fixture.member(session, "alpha", None, "alpha").await;
    let db_path = fixture._temp.path().join("data/storage.sqlite3");
    let db = rusqlite::Connection::open(db_path).unwrap();
    db.execute_batch(
        "CREATE TRIGGER m5a_cancel_after_dispatch AFTER INSERT ON team_task_dispatches
         BEGIN
           UPDATE team_task_dispatches SET status='cancelled' WHERE id=NEW.id;
           UPDATE team_member_runs SET status='failed',error_kind='cancelled',
             error_code='test_window',finished_at=NEW.created_at WHERE id=NEW.run_id;
         END;",
    )
    .unwrap();
    drop(db);
    let task = fixture
        .call(
            "team.task.save",
            json!({"session_id":session,"subject":"window","assignment_mode":"auto"}),
        )
        .await
        .unwrap();
    let task_id: Uuid = serde_json::from_value(task["id"].clone()).unwrap();
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(
        fixture.mock.count(),
        0,
        "mark running false must not call provider"
    );
    assert_eq!(
        fixture.task(session, task_id).await["status"],
        "in_progress"
    );
    let completions = fixture
        .call(
            "team.completion.list",
            json!({"session_id":session,"limit":10}),
        )
        .await
        .unwrap();
    assert!(completions.as_array().unwrap().is_empty());
    let view = fixture
        .call("team.get", json!({"session_id":session}))
        .await
        .unwrap();
    assert!(
        view["activity"]["active_dispatches"]
            .as_array()
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn m5a_manual_provider_failure_terminal_wakes_coordinator() {
    let fixture = fixture().await;
    fixture.start_team().await;
    let session = fixture.session().await;
    let bad = ModelSelection {
        provider_id: "bad".into(),
        model_id: "bad".into(),
    };
    let alpha = fixture.member(session, "alpha", Some(bad), "alpha").await;
    let invoke = fixture.call(
        "team.member.invoke",
        json!({"session_id":session,"member_id":alpha,"input":"slow"}),
    );
    let save = async {
        tokio::time::sleep(Duration::from_millis(20)).await;
        fixture
            .call(
                "team.task.save",
                json!({"session_id":session,"subject":"after manual failure","assignment_mode":"auto"}),
            )
            .await
            .unwrap()
    };
    let (manual, task) = tokio::join!(invoke, save);
    assert_eq!(
        manual.expect_err("manual provider failure").code,
        wire::NOT_READY
    );
    let task_id: Uuid = serde_json::from_value(task["id"].clone()).unwrap();
    for _ in 0..200 {
        if fixture.mock.rejected() >= 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
        fixture.mock.rejected(),
        2,
        "failed manual run wakes auto dispatch"
    );
    let failed = fixture.wait_task_status(session, task_id, "blocked").await;
    assert_eq!(failed["owner_member_id"], Value::Null);
}

#[tokio::test]
async fn m5a_dispatch_cancelled_after_mark_before_spawn_never_calls_provider() {
    let fixture = fixture().await;
    fixture.start_team().await;
    let session = fixture.session().await;
    fixture.member(session, "alpha", None, "alpha").await;
    let db_path = fixture._temp.path().join("data/storage.sqlite3");
    let db = rusqlite::Connection::open(db_path).unwrap();
    db.execute_batch(
        "CREATE TRIGGER m5a_cancel_after_running AFTER UPDATE OF status ON team_task_dispatches
         WHEN NEW.status='running'
         BEGIN
           UPDATE team_task_dispatches SET status='cancelled' WHERE id=NEW.id;
           UPDATE team_member_runs SET status='failed',error_kind='cancelled',
             error_code='test_running_window',finished_at=NEW.updated_at WHERE id=NEW.run_id;
         END;",
    )
    .unwrap();
    drop(db);
    let task = fixture
        .call(
            "team.task.save",
            json!({"session_id":session,"subject":"running window","assignment_mode":"auto"}),
        )
        .await
        .unwrap();
    let task_id: Uuid = serde_json::from_value(task["id"].clone()).unwrap();
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(
        fixture.mock.count(),
        0,
        "cancelled running dispatch must not call provider"
    );
    assert_eq!(
        fixture.task(session, task_id).await["status"],
        "in_progress"
    );
    let completions = fixture
        .call(
            "team.completion.list",
            json!({"session_id":session,"limit":10}),
        )
        .await
        .unwrap();
    assert!(completions.as_array().unwrap().is_empty());
}

#[tokio::test]
async fn m5a_coordinator_dispatch_none_continues_with_next_safe_task() {
    let fixture = fixture().await;
    let session = fixture.session().await;
    let _member = fixture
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
    let first = fixture
        .call(
            "team.task.save",
            json!({"session_id":session,"subject":"refuse first",
                   "assignment_mode":"auto","priority":10}),
        )
        .await
        .unwrap();
    let second = fixture
        .call(
            "team.task.save",
            json!({"session_id":session,"subject":"admit second",
                   "assignment_mode":"auto","priority":0}),
        )
        .await
        .unwrap();
    let first_id: Uuid = serde_json::from_value(first["id"].clone()).unwrap();
    let second_id: Uuid = serde_json::from_value(second["id"].clone()).unwrap();
    let database = rusqlite::Connection::open(fixture.data.join("storage.sqlite3")).unwrap();
    database
        .execute_batch(&format!(
            "CREATE TRIGGER refuse_first_dispatch
             BEFORE UPDATE OF status ON team_tasks
             WHEN OLD.id='{first_id}'
             BEGIN SELECT RAISE(IGNORE); END;"
        ))
        .unwrap();
    drop(database);

    fixture.start_team().await;
    fixture.wait_count(1).await;
    let second_after = fixture
        .wait_task_status(session, second_id, "completed")
        .await;
    assert_eq!(second_after["owner_member_id"], Value::Null);
    let first_after = fixture.task(session, first_id).await;
    assert_eq!(
        first_after["status"], "pending",
        "the refused candidate stays pending and is retried by a later notify"
    );
    assert_eq!(first_after["revision"], first["revision"]);
    assert_eq!(
        fixture.mock.count(),
        1,
        "only the second task reaches the provider"
    );
    let completions = fixture
        .call(
            "team.completion.list",
            json!({"session_id":session,"limit":10}),
        )
        .await
        .unwrap();
    assert_eq!(completions.as_array().unwrap().len(), 1);
    assert_eq!(completions[0]["task_id"], json!(second_id));
    let database = rusqlite::Connection::open(fixture.data.join("storage.sqlite3")).unwrap();
    let first_runs: i64 = database
        .query_row(
            "SELECT COUNT(*) FROM team_member_runs WHERE task_id=?1",
            [first_id.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    let first_dispatches: i64 = database
        .query_row(
            "SELECT COUNT(*) FROM team_task_dispatches WHERE task_id=?1",
            [first_id.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(first_runs, 0);
    assert_eq!(first_dispatches, 0);
}

fn set_member_selection_json(data: &std::path::Path, member_id: Uuid, selection: &ModelSelection) {
    let database = rusqlite::Connection::open(data.join("storage.sqlite3")).unwrap();
    let selection = serde_json::to_string(selection).unwrap();
    let changed = database
        .execute(
            "UPDATE team_members SET model_selection_json=?1 WHERE id=?2",
            rusqlite::params![selection, member_id.to_string()],
        )
        .unwrap();
    assert_eq!(changed, 1);
}

fn task_dispatches(data: &std::path::Path, task_id: Uuid) -> Vec<(String, i64)> {
    let database = rusqlite::Connection::open(data.join("storage.sqlite3")).unwrap();
    let mut stmt = database
        .prepare(
            "SELECT member_id,attempt FROM team_task_dispatches WHERE task_id=?1 ORDER BY attempt",
        )
        .unwrap();
    let rows = stmt
        .query_map([task_id.to_string()], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap();
    rows.collect::<rusqlite::Result<Vec<_>>>().unwrap()
}

fn member_run_count(data: &std::path::Path, member_id: Uuid) -> i64 {
    let database = rusqlite::Connection::open(data.join("storage.sqlite3")).unwrap();
    database
        .query_row(
            "SELECT COUNT(*) FROM team_member_runs WHERE member_id=?1",
            [member_id.to_string()],
            |row| row.get(0),
        )
        .unwrap()
}

/// TA-002: the member creation froze mock/mock, then the provider catalog lost
/// that model. Automatic dispatch must check the live catalog, skip the stale
/// worker (no dispatch, run, attempt or completion) and use the next idle one.
#[tokio::test]
async fn m5a_auto_dispatch_skips_a_member_whose_catalog_model_was_withdrawn() {
    let fixture = fixture().await;
    fixture.start_team().await;
    let session = fixture.session().await;
    let supported = ModelSelection {
        provider_id: "mock".into(),
        model_id: "mock".into(),
    };
    let alpha = fixture
        .member(session, "alpha", Some(supported), "alpha")
        .await;
    let beta = fixture.member(session, "beta", None, "beta").await;
    assert_ne!(alpha, beta);
    set_member_selection_json(
        &fixture.data,
        alpha,
        &ModelSelection {
            provider_id: "retired".into(),
            model_id: "removed".into(),
        },
    );

    let auto = fixture
        .call(
            "team.task.save",
            json!({"session_id":session,"subject":"catalog drift","assignment_mode":"auto"}),
        )
        .await
        .unwrap();
    let auto_id: Uuid = serde_json::from_value(auto["id"].clone()).unwrap();
    fixture.wait_count(1).await;
    let completed = fixture
        .wait_task_status(session, auto_id, "completed")
        .await;
    assert_eq!(completed["id"], json!(auto_id));
    assert_eq!(
        fixture.mock.count(),
        1,
        "the stale worker must never reach the provider"
    );
    let dispatches = task_dispatches(&fixture.data, auto_id);
    assert_eq!(dispatches.len(), 1, "exactly one real attempt");
    assert_eq!(
        dispatches[0].0,
        beta.to_string(),
        "the supported idle worker owns the attempt"
    );
    assert_eq!(dispatches[0].1, 1);
    assert_eq!(
        member_run_count(&fixture.data, alpha),
        0,
        "the skipped worker starts no run"
    );
    assert_eq!(member_run_count(&fixture.data, beta), 1);
    let completions = fixture.task_completions(session, auto_id).await;
    assert_eq!(completions.len(), 1);
    assert_eq!(completions[0]["member_id"], json!(beta));
    assert_eq!(completions[0]["status"], "completed");
}

/// TA-002: with every idle worker stale the task stays pending. No provider
/// call, dispatch row, run row or attempt is produced, and repairing the
/// selection still dispatches the first attempt on the next notify.
#[tokio::test]
async fn m5a_auto_dispatch_all_stale_members_keep_the_task_pending_without_spending_an_attempt() {
    let fixture = fixture().await;
    fixture.start_team().await;
    let session = fixture.session().await;
    let supported = ModelSelection {
        provider_id: "mock".into(),
        model_id: "mock".into(),
    };
    let alpha = fixture
        .member(session, "alpha", Some(supported.clone()), "alpha")
        .await;
    set_member_selection_json(
        &fixture.data,
        alpha,
        &ModelSelection {
            provider_id: "retired".into(),
            model_id: "removed".into(),
        },
    );

    let mut activity = fixture.core.events();
    let auto = fixture
        .call(
            "team.task.save",
            json!({"session_id":session,"subject":"no usable worker","assignment_mode":"auto"}),
        )
        .await
        .unwrap();
    let auto_id: Uuid = serde_json::from_value(auto["id"].clone()).unwrap();
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let event = activity.recv().await.unwrap();
            if event["method"] == "team.activity"
                && event["params"]["kind"] == "dispatch_skip"
                && event["params"]["session_id"] == json!(session)
            {
                break;
            }
        }
    })
    .await
    .expect("coordinator observed the unavailable candidate");
    let view = fixture
        .call("team.get", json!({"session_id":session}))
        .await
        .unwrap();
    assert_eq!(
        view["activity"]["recent_dispatch_skips"],
        json!([{
            "task_id":auto_id, "member_id":alpha, "reason":"configuration/unknown_provider",
        }])
    );
    assert_eq!(
        fixture.mock.count(),
        0,
        "a configuration drift must not become a provider call"
    );
    let task = fixture.task(session, auto_id).await;
    assert_eq!(task["status"], json!("pending"));
    assert_eq!(task["owner_member_id"], Value::Null);
    assert_eq!(task["revision"], auto["revision"]);
    assert!(task_dispatches(&fixture.data, auto_id).is_empty());
    assert_eq!(member_run_count(&fixture.data, alpha), 0);
    assert!(fixture.task_completions(session, auto_id).await.is_empty());

    // Repair the selection. The skipped pass spent no attempt, so the first
    // real dispatch is attempt 1 and completes normally.
    set_member_selection_json(&fixture.data, alpha, &supported);
    fixture.core.notify_team_session(session);
    fixture.wait_count(1).await;
    fixture
        .wait_task_status(session, auto_id, "completed")
        .await;
    let dispatches = task_dispatches(&fixture.data, auto_id);
    assert_eq!(dispatches.len(), 1);
    assert_eq!(
        dispatches[0].1, 1,
        "the skipped pass did not consume the first attempt"
    );
    assert_eq!(dispatches[0].0, alpha.to_string());
}

fn insert_pending_auto_task(
    data: &std::path::Path,
    team_id: &str,
    subject: &str,
    write_scopes_json: &str,
) -> Uuid {
    let id = Uuid::new_v4();
    let database = rusqlite::Connection::open(data.join("storage.sqlite3")).unwrap();
    database
        .execute(
            "INSERT INTO team_tasks(id,team_id,subject,description,status,assignment_mode,
             owner_member_id,write_scopes_json,priority,revision,created_at,updated_at,tools)
             VALUES (?1,?2,?3,'','pending','auto',NULL,?4,0,1,
             '2026-01-01T00:00:00Z','2026-01-01T00:00:00Z',0)",
            rusqlite::params![id.to_string(), team_id, subject, write_scopes_json],
        )
        .unwrap();
    id
}

fn task_scopes_json(data: &std::path::Path, task_id: Uuid) -> String {
    let database = rusqlite::Connection::open(data.join("storage.sqlite3")).unwrap();
    database
        .query_row(
            "SELECT write_scopes_json FROM team_tasks WHERE id=?1",
            [task_id.to_string()],
            |row| row.get(0),
        )
        .unwrap()
}

fn set_task_scopes_json(data: &std::path::Path, task_id: Uuid, scopes_json: &str) {
    let database = rusqlite::Connection::open(data.join("storage.sqlite3")).unwrap();
    let changed = database
        .execute(
            "UPDATE team_tasks SET write_scopes_json=?1 WHERE id=?2",
            rusqlite::params![scopes_json, task_id.to_string()],
        )
        .unwrap();
    assert_eq!(changed, 1);
}

fn task_is_pending(data: &std::path::Path, task_id: Uuid) -> bool {
    let database = rusqlite::Connection::open(data.join("storage.sqlite3")).unwrap();
    let status: String = database
        .query_row(
            "SELECT status FROM team_tasks WHERE id=?1",
            [task_id.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    status == "pending"
}

#[tokio::test]
async fn m5a_worker_candidate_none_and_storage_error_stop_then_recover() {
    let fixture = fixture().await;
    fixture.start_team().await;
    let session = fixture.session().await;
    let member = fixture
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
    let member_id = member;
    let database = rusqlite::Connection::open(fixture.data.join("storage.sqlite3")).unwrap();
    let team_id: String = database
        .query_row(
            "SELECT team_id FROM team_members WHERE id=?1",
            [member_id.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    drop(database);
    fixture.core.notify_team_session(session);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(fixture.mock.count(), 0, "an empty queue stops the worker");

    let task_id =
        insert_pending_auto_task(&fixture.data, &team_id, "candidate storage", "not-json");
    fixture.core.notify_team_session(session);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(fixture.mock.count(), 0);
    assert!(task_is_pending(&fixture.data, task_id));
    assert_eq!(task_scopes_json(&fixture.data, task_id), "not-json");

    set_task_scopes_json(&fixture.data, task_id, "[]");
    fixture.core.notify_team_session(session);
    fixture.wait_count(1).await;
    let completed = fixture
        .wait_task_status(session, task_id, "completed")
        .await;
    assert_eq!(completed["id"], json!(task_id));
    let database = rusqlite::Connection::open(fixture.data.join("storage.sqlite3")).unwrap();
    let runs: i64 = database
        .query_row(
            "SELECT COUNT(*) FROM team_member_runs WHERE task_id=?1",
            [task_id.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(runs, 1);
}

#[tokio::test]
async fn m5a_worker_dispatch_storage_error_stops_unregisters_and_recovers() {
    let fixture = fixture().await;
    fixture.start_team().await;
    let session = fixture.session().await;
    let member = fixture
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
    let member_id = member;
    let database = rusqlite::Connection::open(fixture.data.join("storage.sqlite3")).unwrap();
    let team_id: String = database
        .query_row(
            "SELECT team_id FROM team_members WHERE id=?1",
            [member_id.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    let task_id = insert_pending_auto_task(&fixture.data, &team_id, "dispatch storage", "[]");
    drop(database);
    fixture.core.set_team_dispatch_error_for_test(true);
    fixture.core.notify_team_session(session);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(fixture.mock.count(), 0);
    assert!(task_is_pending(&fixture.data, task_id));
    let database = rusqlite::Connection::open(fixture.data.join("storage.sqlite3")).unwrap();
    let runs: i64 = database
        .query_row(
            "SELECT COUNT(*) FROM team_member_runs WHERE task_id=?1",
            [task_id.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    let dispatches: i64 = database
        .query_row(
            "SELECT COUNT(*) FROM team_task_dispatches WHERE task_id=?1",
            [task_id.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(runs, 0, "an injected dispatch error writes no run");
    assert_eq!(dispatches, 0);
    drop(database);
    fixture.core.set_team_dispatch_error_for_test(false);
    fixture.core.notify_team_session(session);
    fixture.wait_count(1).await;
    let completed = fixture
        .wait_task_status(session, task_id, "completed")
        .await;
    assert_eq!(completed["id"], json!(task_id));
    let database = rusqlite::Connection::open(fixture.data.join("storage.sqlite3")).unwrap();
    let runs: i64 = database
        .query_row(
            "SELECT COUNT(*) FROM team_member_runs WHERE task_id=?1",
            [task_id.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(runs, 1);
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

async fn wait_consumed_input(fixture: &Fixture, session: Uuid, input_id: Uuid) {
    for _ in 0..200 {
        let state = fixture
            .call("session.state", json!({"session_id":session}))
            .await
            .unwrap();
        if state["active_run_id"].is_null()
            && state["inputs"].as_array().is_some_and(|inputs| {
                inputs.iter().any(|input| {
                    input["id"] == json!(input_id)
                        && input["origin"] == "team_completion"
                        && input["consumed_by"].is_string()
                })
            })
        {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("completion input {input_id} was not consumed");
}

fn assert_completion_leader_request(request: &Value, completion: &Value, expected_status: &str) {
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
    assert!(blob.contains("source=team_completion"), "{blob}");
    assert!(blob.contains("Harness-recorded automatic member run terminal result"));
    assert!(!blob.contains("delivered through the client/operator"));
    for expected in [completion_id, member_id, run_id, task_id] {
        assert!(blob.contains(expected), "missing {expected} in {blob}");
    }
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
        assert!(!names.contains(forbidden), "completion exposed {forbidden}");
    }
    if !tools.is_empty() {
        for required in ["file_read", "file_list", "file_glob", "file_search", "help"] {
            assert!(
                names.contains(required),
                "completion registry lacks {required}"
            );
        }
    }
}

fn assert_one_completion_event(fixture_events: &Value, completion_id: Uuid) {
    let events = fixture_events["events"].as_array().unwrap();
    let notices: Vec<_> = events
        .iter()
        .filter(|event| {
            event["type"] == "user.message"
                && event["payload"]["origin"] == "team_completion"
                && event["payload"]["input_id"] == json!(completion_id)
        })
        .collect();
    assert_eq!(notices.len(), 1, "events response: {fixture_events}");
    assert_eq!(
        notices[0]["payload"]["team_completion"]["completion_id"],
        json!(completion_id)
    );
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
async fn auto_completion_notice_survives_notify_failure_and_wakes_read_only_leader_once() {
    let fixture = seeded_fixture(true, |_| {}).await;
    fixture.start_team().await;
    let session = fixture.session().await;
    fixture.member(session, "alpha", None, "alpha").await;
    fixture.core.fail_next_team_input_notify_for_test();
    let task = fixture
        .call(
            "team.task.save",
            json!({"session_id":session,"subject":"auto completion notice","assignment_mode":"auto"}),
        )
        .await
        .unwrap();
    let task_id: Uuid = serde_json::from_value(task["id"].clone()).unwrap();
    fixture
        .wait_task_status(session, task_id, "completed")
        .await;
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(
        fixture.mock.count(),
        1,
        "notify failure must not roll back the member call"
    );
    let completions = fixture
        .call(
            "team.completion.list",
            json!({"session_id":session,"limit":10}),
        )
        .await
        .unwrap();
    assert_eq!(completions.as_array().unwrap().len(), 1);
    let completion = completions[0].clone();
    let completion_id: Uuid = serde_json::from_value(completion["id"].clone()).unwrap();
    let state = fixture
        .call("session.state", json!({"session_id":session}))
        .await
        .unwrap();
    assert!(state["inputs"].as_array().unwrap().iter().any(|input| {
        input["id"] == json!(completion_id)
            && input["origin"] == "team_completion"
            && input["consumed_by"].is_null()
    }));

    fixture
        .core
        .retry_team_input_notify_for_test(session)
        .await
        .unwrap();
    fixture.wait_count(2).await;
    wait_consumed_input(&fixture, session, completion_id).await;
    assert_completion_leader_request(&fixture.mock.request(1), &completion, "completed");
    let events = fixture
        .call(
            "session.events",
            json!({"session_id":session,"after_seq":"0"}),
        )
        .await
        .unwrap();
    assert_one_completion_event(&events, completion_id);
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

#[tokio::test]
async fn auto_failure_completion_notice_reaches_leader_without_redispatch() {
    let fixture = fixture().await;
    fixture.start_team().await;
    let session = fixture.session().await;
    fixture
        .member(
            session,
            "bad-alpha",
            Some(ModelSelection {
                provider_id: "bad".into(),
                model_id: "bad".into(),
            }),
            "bad-alpha",
        )
        .await;
    let task = fixture
        .call(
            "team.task.save",
            json!({"session_id":session,"subject":"auto failed completion notice","assignment_mode":"auto"}),
        )
        .await
        .unwrap();
    let task_id: Uuid = serde_json::from_value(task["id"].clone()).unwrap();
    fixture.wait_rejected(1).await;
    fixture.wait_task_status(session, task_id, "blocked").await;
    let completions = fixture
        .call(
            "team.completion.list",
            json!({"session_id":session,"limit":10}),
        )
        .await
        .unwrap();
    assert_eq!(completions.as_array().unwrap().len(), 1);
    let completion = completions[0].clone();
    let completion_id: Uuid = serde_json::from_value(completion["id"].clone()).unwrap();
    fixture.wait_count(1).await;
    wait_consumed_input(&fixture, session, completion_id).await;
    assert_completion_leader_request(&fixture.mock.request(0), &completion, "failed");
    let events = fixture
        .call(
            "session.events",
            json!({"session_id":session,"after_seq":"0"}),
        )
        .await
        .unwrap();
    assert_one_completion_event(&events, completion_id);
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(
        fixture.mock.rejected(),
        1,
        "failed task must not redispatch"
    );
    assert_eq!(
        fixture.mock.count(),
        1,
        "one failed completion means one leader request"
    );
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

#[test]
fn team_capabilities_kb_proposal_is_additive_and_defaults_false() {
    let default = progressive_agent::team::TeamCapabilities::default();
    assert!(!default.kb_proposal);
    let mut wire = serde_json::to_value(&default).unwrap();
    wire.as_object_mut().unwrap().remove("kb_proposal");
    let old: progressive_agent::team::TeamCapabilities = serde_json::from_value(wire).unwrap();
    assert!(!old.kb_proposal);
}

#[tokio::test]
async fn pr3_team_cutover_reconciles_original_ids_and_resumes_only_unstarted_auto_task() {
    let fixture = fixture().await;
    fixture.core.disable_skill_user_dir_for_test();
    fixture.start_team().await;
    let session = fixture.session().await;
    let worker = fixture.member(session, "runner", None, "runner").await;
    let assignee = fixture.member(session, "assignee", None, "").await;
    let claimer = fixture.member(session, "claimer", None, "").await;
    let assigned = fixture
        .manual_task(session, assignee, "manual reservation", "", false)
        .await;
    let claimable = fixture
        .call(
            "team.task.save",
            json!({"session_id":session,"subject":"claim without execution"}),
        )
        .await
        .unwrap();
    let claimed = fixture
        .call(
            "team.task.claim_next",
            json!({"session_id":session,"member_id":claimer}),
        )
        .await
        .unwrap();
    assert_eq!(claimed["id"], claimable["id"]);
    assert_eq!(claimed["status"], "in_progress");
    assert_eq!(claimed["owner_member_id"], json!(claimer));

    let gate = fixture.mock.gate_next();
    let in_flight = fixture
        .call(
            "team.task.save",
            json!({"session_id":session,"subject":"in-flight at cutover","assignment_mode":"auto"}),
        )
        .await
        .unwrap();
    fixture.wait_count(1).await;
    // Only one worker can execute; its reply is held by the loopback mock.
    let approved = fixture
        .call(
            "team.task.save",
            json!({"session_id":session,"subject":"approved unstarted task","assignment_mode":"auto"}),
        )
        .await
        .unwrap();
    let waiting = fixture
        .call(
            "team.task.save",
            json!({
                "session_id":session,"subject":"wait on unfinished dependency","assignment_mode":"auto",
                "priority":100,"blocked_by":[in_flight["id"]],
            }),
        )
        .await
        .unwrap();
    for queued in [&approved, &waiting] {
        assert_eq!(queued["status"], "pending");
        assert_eq!(queued["assignment_mode"], "auto");
        assert_eq!(queued["owner_member_id"], Value::Null);
    }
    assert_eq!(waiting["blocked_by"], json!([in_flight["id"]]));
    assert_eq!(waiting["priority"], 100);
    let view = fixture
        .call("team.get", json!({"session_id":session}))
        .await
        .unwrap();
    let [dispatch] = view["activity"]["active_dispatches"]
        .as_array()
        .unwrap()
        .as_slice()
    else {
        panic!("expected the sole in-flight dispatch: {}", view["activity"]);
    };
    assert_eq!(dispatch["task_id"], in_flight["id"]);
    assert_eq!(dispatch["member_id"], json!(worker));
    assert_eq!(dispatch["status"], "running");
    let id = |value: &Value| serde_json::from_value::<Uuid>(value.clone()).unwrap();
    let (in_flight_id, approved_id, waiting_id) = (
        id(&in_flight["id"]),
        id(&approved["id"]),
        id(&waiting["id"]),
    );
    let (run_id, dispatch_id) = (id(&dispatch["run_id"]), id(&dispatch["id"]));
    assert_eq!(fixture.task(session, approved_id).await, approved);

    fixture.core.drain_runtime(Duration::from_secs(2)).await;
    drop(fixture.core);
    gate.add_permits(1);
    let workspace = fixture._temp.path().join("workspace");
    let mut store = Storage::open(&fixture.data, &workspace).unwrap();
    assert!(store.completion_list(session, 10).unwrap().is_empty());
    let report = store.recover_team_dispatches("cutover-fixture").unwrap();
    assert_eq!((report.orphaned_dispatches, report.orphaned_runs), (1, 1));
    assert_eq!((report.released_claims, report.completions), (1, 1));
    let tasks: BTreeMap<_, _> = store
        .tasks(session)
        .unwrap()
        .into_iter()
        .map(|task| (task.id, task))
        .collect();
    assert_eq!(tasks.len(), 5);
    assert_eq!(json!(tasks[&id(&assigned["id"])]), assigned);
    assert_eq!(json!(tasks[&approved_id]), approved);
    assert_eq!(json!(tasks[&waiting_id]), waiting);
    let released = &tasks[&id(&claimed["id"])];
    assert_eq!(released.assignment_mode, "manual");
    assert_eq!(released.status, "pending");
    assert_eq!(released.owner_member_id, None);
    assert_eq!(tasks[&in_flight_id].status, "blocked");
    assert_eq!(tasks[&in_flight_id].owner_member_id, None);
    assert!(store.member_runs(session, assignee).unwrap().is_empty());
    assert!(store.member_runs(session, claimer).unwrap().is_empty());
    let runs = store.member_runs(session, worker).unwrap();
    assert_eq!(runs.len(), 1, "approved work has never acquired a run");
    assert_eq!(runs[0].id, run_id);
    assert_eq!(runs[0].task_id, Some(in_flight_id));
    assert_eq!(runs[0].dispatch_id, Some(dispatch_id));
    assert_eq!(runs[0].error_kind.as_deref(), Some("orphaned"));
    let completions = store.completion_list(session, 10).unwrap();
    assert_eq!(completions.len(), 1);
    assert_eq!(completions[0].run_id, run_id);
    assert_eq!(completions[0].task_id, Some(in_flight_id));
    assert_eq!(completions[0].status, "orphaned");
    assert!(completions[0].notice_input_id.is_none());

    let selection = ModelSelection {
        provider_id: "mock".into(),
        model_id: "mock".into(),
    };
    assert_eq!(
        store
            .auto_dispatch_candidate(session, Some(&selection))
            .unwrap()
            .unwrap()
            .task
            .id,
        approved_id
    );
    let mut model = ModelDefinition::default();
    model.wire_model = "mock-wire".into();
    model.context_window = 32768;
    model.max_output_tokens = 128;
    let provider = ProviderDefinition {
        name: "mock".into(),
        profile: Profile::OpenAi,
        base_url: fixture.mock.url.clone(),
        api_key_env: String::new(),
        api_key_file: fixture
            ._temp
            .path()
            .join("provider.key")
            .display()
            .to_string(),
        models: BTreeMap::from([("mock".into(), model)]),
        ..ProviderDefinition::default()
    };
    let core = Core::new(store, 8);
    core.configure_catalog_runtime(
        Arc::new(ToolHost::new(&workspace, ToolSettings::default()).unwrap()),
        ProviderCatalog {
            default: Some(selection),
            providers: BTreeMap::from([("mock".into(), provider)]),
        },
        PromptSettings::default(),
        RuntimeSettings::default(),
    )
    .await
    .unwrap();
    core.disable_skill_user_dir_for_test();
    let report = core.recover_team_dispatches().await.unwrap();
    assert_eq!((report.orphaned_runs, report.released_claims), (0, 0));
    core.activate_services().unwrap();
    core.start_team_coordinator().await.unwrap();
    assert!(!core.team_dispatch_ready());
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(fixture.mock.count(), 1, "no new send before initialization");
    for pending in [approved_id, waiting_id] {
        assert!(task_dispatches(&fixture.data, pending).is_empty());
    }

    // Only the dependency-ready auto task can run in this fixture. The orphan
    // remains blocked, so the higher-priority dependent task stays queued.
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
    fixture
        .wait_task_status(session, approved_id, "completed")
        .await;
    let completed = fixture.task_completions(session, approved_id).await;
    assert_eq!(completed.len(), 1);
    assert_eq!(completed[0]["status"], "completed");
    wait_consumed_input(&fixture, session, id(&completed[0]["notice_input_id"])).await;
    assert_eq!(
        task_dispatches(&fixture.data, approved_id),
        vec![(completed[0]["member_id"].as_str().unwrap().to_owned(), 1)],
        "the original queued task received exactly its first attempt"
    );
    assert_eq!(fixture.task(session, waiting_id).await, waiting);
    assert!(task_dispatches(&fixture.data, waiting_id).is_empty());
    assert!(
        fixture
            .task_completions(session, waiting_id)
            .await
            .is_empty()
    );
    assert_eq!(
        fixture.mock.count(),
        3,
        "old request, approved request, approved notice"
    );
    assert_eq!(fixture.mock.rejected(), 0);
    assert_eq!(
        task_dispatches(&fixture.data, in_flight_id),
        vec![(worker.to_string(), 1)],
        "no second attempt for the old task"
    );
    let db = rusqlite::Connection::open(fixture.data.join("storage.sqlite3")).unwrap();
    let old_status: String = db
        .query_row(
            "SELECT status FROM team_task_dispatches WHERE id=?1 AND task_id=?2",
            rusqlite::params![dispatch_id.to_string(), in_flight_id.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(old_status, "orphaned");
    assert_eq!(
        fixture.task_completions(session, in_flight_id).await,
        vec![json!(&completions[0])]
    );
}

#[tokio::test]
async fn pr3_manual_task_settles_without_coordinator_but_auto_intake_remains_open() {
    let fixture = fixture().await;
    fixture.core.disable_skill_user_dir_for_test();
    fixture.core.recover_team_dispatches().await.unwrap();
    fixture.core.activate_services().unwrap();
    // Deliberately leave the coordinator absent while serving normal RPCs.
    fixture.core.mark_initialized().unwrap();
    let info = fixture.call("system.info", json!({})).await.unwrap();
    assert_eq!(info["team"]["auto_dispatch"], false);
    assert_eq!(info["team"]["task_invoke"], true);
    let capabilities = info["capabilities"].as_array().unwrap();
    assert!(!capabilities.contains(&json!("team.auto_dispatch")));
    assert!(capabilities.contains(&json!("team.member.task_invoke")));

    let session = fixture.session().await;
    let member = fixture.member(session, "reviewer", None, "").await;
    let (subject, description) = ("manual review", "check the draft");
    let unassigned = fixture
        .call(
            "team.task.save",
            json!({"session_id":session,"subject":subject,"description":description}),
        )
        .await
        .unwrap();
    assert_eq!(unassigned["assignment_mode"], "manual");
    assert_eq!(unassigned["status"], "pending");
    assert_eq!(unassigned["owner_member_id"], Value::Null);
    let manual_id: Uuid = serde_json::from_value(unassigned["id"].clone()).unwrap();
    // Assign the existing row by revision without taking a queue claim.
    let manual = fixture
        .call(
            "team.task.save",
            json!({
                "session_id":session,"id":manual_id,"expected_revision":unassigned["revision"],
                "subject":subject,"status":"in_progress","owner_member_id":member,
            }),
        )
        .await
        .unwrap();
    assert_eq!(manual["id"], unassigned["id"]);
    assert_eq!(manual["assignment_mode"], "manual");
    assert_eq!(manual["description"], description);
    assert_eq!(manual["tools"], false);
    assert_eq!(manual["status"], "in_progress");
    assert_eq!(manual["owner_member_id"], json!(member));
    assert_eq!(
        manual["revision"],
        unassigned["revision"].as_u64().unwrap() + 1
    );
    assert_eq!(fixture.task(session, manual_id).await, manual);
    let has_claim: bool = rusqlite::Connection::open_with_flags(
        fixture.data.join("storage.sqlite3"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap()
    .query_row(
        "SELECT EXISTS(SELECT 1 FROM team_task_claims WHERE task_id=?1)",
        [manual_id.to_string()],
        |row| row.get(0),
    )
    .unwrap();
    assert!(!has_claim, "explicit assignment is not a queue claim");
    assert_eq!(member_run_count(&fixture.data, member), 0);
    assert!(task_dispatches(&fixture.data, manual_id).is_empty());
    assert!(
        fixture
            .task_completions(session, manual_id)
            .await
            .is_empty()
    );
    assert_eq!(fixture.mock.count(), 0);
    let queued = fixture
        .call(
            "team.task.save",
            json!({"session_id":session,"subject":"auto stays queued","assignment_mode":"auto"}),
        )
        .await
        .unwrap();
    let queued_id: Uuid = serde_json::from_value(queued["id"].clone()).unwrap();
    assert_eq!(queued["assignment_mode"], "auto");
    assert_eq!(queued["status"], "pending");
    assert_eq!(fixture.mock.count(), 0);

    let input = progressive_agent::team::task_input(subject, description);
    let invoked = fixture
        .call(
            "team.member.invoke",
            json!({"session_id":session,"member_id":member,"input":input,"task_id":manual_id}),
        )
        .await
        .unwrap();
    assert_eq!(invoked["run"]["task_id"], json!(manual_id));
    assert_eq!(invoked["run"]["dispatch_id"], Value::Null);
    let settled = fixture.task(session, manual_id).await;
    assert_eq!(settled["status"], "completed");
    assert_eq!(settled["owner_member_id"], Value::Null);
    assert_eq!(
        settled["revision"],
        manual["revision"].as_u64().unwrap() + 1
    );
    let completions = fixture.task_completions(session, manual_id).await;
    assert_eq!(completions.len(), 1);
    let completion = &completions[0];
    assert_eq!(completion["run_id"], invoked["run"]["id"]);
    assert_eq!(completion["status"], "completed");
    let completion_id = serde_json::from_value(completion["id"].clone()).unwrap();
    wait_consumed_manual_input(&fixture, session, completion_id).await;
    assert_eq!(
        fixture.mock.count(),
        2,
        "only the manual run and its notice"
    );
    assert_manual_completion_leader_request(&fixture.mock.request(1), completion, "completed");

    // Absence of dispatch is not admission control. Even after the retained
    // route and its notice finish, the newly accepted auto task is untouched.
    assert_eq!(fixture.task(session, queued_id).await, queued);
    assert!(task_dispatches(&fixture.data, queued_id).is_empty());
    assert!(task_dispatches(&fixture.data, manual_id).is_empty());
    assert_eq!(member_run_count(&fixture.data, member), 1);
    assert_eq!(fixture.mock.rejected(), 0);
}

#[tokio::test]
async fn pr3_accepted_auto_retry_survives_recovery_and_dispatches_once() {
    let fixture = fixture().await;
    fixture.core.disable_skill_user_dir_for_test();
    fixture.start_team().await;
    let session = fixture.session().await;
    let selection = ModelSelection {
        provider_id: "bad".into(),
        model_id: "bad".into(),
    };
    let member = fixture
        .member(session, "retry worker", Some(selection.clone()), "")
        .await;
    let subject = "explicit retry after known rejection";
    let created = fixture
        .call(
            "team.task.save",
            json!({"session_id":session,"subject":subject,"assignment_mode":"auto"}),
        )
        .await
        .unwrap();
    let task_id: Uuid = serde_json::from_value(created["id"].clone()).unwrap();
    let blocked = fixture.wait_task_status(session, task_id, "blocked").await;
    let completions = fixture.task_completions(session, task_id).await;
    let [completion] = completions.as_slice() else {
        panic!("expected exactly one first-attempt completion: {completions:?}");
    };
    assert_eq!(completion["status"], "failed");
    let notice_id: Uuid = serde_json::from_value(completion["notice_input_id"].clone()).unwrap();
    wait_idle_consumed_message(&fixture, session, &completion["notice_input_id"]).await;
    let counts = (fixture.mock.count(), fixture.mock.rejected());
    assert_eq!(
        counts,
        (1, 1),
        "one failed attempt and its settled leader notice"
    );

    fixture.core.drain_runtime(Duration::from_secs(2)).await;
    drop(fixture.core);
    let workspace = fixture._temp.path().join("workspace");
    let store = Storage::open(&fixture.data, &workspace).unwrap();
    let runs = store.member_runs(session, member).unwrap();
    assert_eq!(runs.len(), 1);
    let run = &runs[0];
    assert_eq!(run.status, "failed");
    assert!(!run.tools);
    assert_eq!(
        run.http_status,
        Some(401),
        "loopback rejected the first request"
    );
    assert_eq!(run.attempt, 1);
    assert_eq!(json!(run.id), completion["run_id"]);
    let dispatches = task_dispatches(&fixture.data, task_id);
    assert_eq!(dispatches, vec![(member.to_string(), 1)]);
    let dispatch_id = run.dispatch_id.unwrap();
    let dispatch_record = |data: &std::path::Path, id: Uuid| {
        rusqlite::Connection::open(data.join("storage.sqlite3"))
            .unwrap()
            .query_row(
                "SELECT run_id,status,created_at,updated_at,finished_at
                 FROM team_task_dispatches WHERE id=?1 AND task_id=?2",
                rusqlite::params![id.to_string(), task_id.to_string()],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, Option<String>>(4)?,
                    ))
                },
            )
            .unwrap()
    };
    let original_dispatch = dispatch_record(&fixture.data, dispatch_id);
    assert_eq!(original_dispatch.0, run.id.to_string());
    assert_eq!(original_dispatch.1, "failed");
    let notice_consumer = |store: &Storage| {
        store
            .list_inputs(session)
            .unwrap()
            .into_iter()
            .find(|input| input.id == notice_id)
            .expect("original notice still exists")
            .consumed_by
    };
    let consumed_by = notice_consumer(&store).expect("original notice was consumed");

    let key_path = fixture._temp.path().join("provider.key");
    let open_core = async |store: Storage, mock: &Mock| {
        let core = Core::new(store, 8);
        core.configure_catalog_runtime(
            Arc::new(ToolHost::new(&workspace, ToolSettings::default()).unwrap()),
            mock_catalog(mock, &key_path, false),
            PromptSettings::default(),
            RuntimeSettings::default(),
        )
        .await
        .unwrap();
        core.disable_skill_user_dir_for_test();
        core.recover_team_dispatches().await.unwrap();
        core.activate_services().unwrap();
        core
    };
    let open_client = async |core: &Arc<Core>, owner: Uuid| {
        core.handle(owner, "client.open", json!({"key":"team-invoke"}))
            .await
            .unwrap()["client_ref"]
            .clone()
    };

    // Accept the retry with an active runtime but no Team coordinator.
    let core = open_core(store, &fixture.mock).await;
    core.mark_initialized().unwrap();
    let client = open_client(&core, fixture.owner).await;
    let fixture = Fixture {
        core,
        client,
        ..fixture
    };
    let info = fixture.call("system.info", json!({})).await.unwrap();
    assert_eq!(info["team"]["auto_dispatch"], false);
    assert_eq!(info["team"]["task_invoke"], true);
    let caps = info["capabilities"].as_array().unwrap();
    assert!(!caps.contains(&json!("team.auto_dispatch")));
    assert!(caps.contains(&json!("team.task.redispatch")));
    assert_eq!(fixture.task(session, task_id).await, blocked);
    assert_eq!(
        fixture.task_completions(session, task_id).await,
        completions
    );

    let revision = blocked["revision"].as_u64().unwrap();
    let enqueue = |revision| {
        json!({
            "session_id":session, "id":task_id, "expected_revision":revision,
            "subject":subject, "status":"pending", "assignment_mode":"auto",
        })
    };
    let queued = fixture
        .call("team.task.save", enqueue(revision))
        .await
        .unwrap();
    assert_eq!(queued["status"], "pending");
    assert_eq!(queued["id"], json!(task_id));
    assert_eq!(queued["owner_member_id"], Value::Null);
    assert_eq!(queued["revision"], revision + 1);
    assert_eq!(fixture.task(session, task_id).await, queued);
    assert_eq!(
        fixture.task_completions(session, task_id).await,
        completions
    );

    // Recovery retains the explicit queue entry as a candidate. Read back the
    // original state before enabling dispatch on the recovered fixture.
    fixture.core.drain_runtime(Duration::from_secs(2)).await;
    drop(fixture.core);
    let mut store = Storage::open(&fixture.data, &workspace).unwrap();
    let report = store.recover_team_dispatches("retry-cold-fixture").unwrap();
    assert_eq!(
        (
            report.orphaned_dispatches,
            report.orphaned_runs,
            report.completions
        ),
        (0, 0, 0)
    );
    let candidate = store
        .auto_dispatch_candidate(session, Some(&selection))
        .unwrap()
        .unwrap();
    assert_eq!(json!(candidate.task), queued);
    assert_eq!(candidate.member.id, member);
    assert_eq!(store.member_runs(session, member).unwrap(), runs);
    assert_eq!(
        json!(store.completion_list(session, 10).unwrap()),
        json!(completions)
    );
    assert_eq!(task_dispatches(&fixture.data, task_id), dispatches);
    assert_eq!(
        dispatch_record(&fixture.data, dispatch_id),
        original_dispatch
    );
    assert_eq!(notice_consumer(&store), Some(consumed_by));
    assert_eq!((fixture.mock.count(), fixture.mock.rejected()), counts);

    let core = open_core(store, &fixture.mock).await;
    core.start_team_coordinator().await.unwrap();
    assert!(!core.team_dispatch_ready());
    assert_eq!(task_dispatches(&fixture.data, task_id), dispatches);
    assert_eq!((fixture.mock.count(), fixture.mock.rejected()), counts);

    // Only this fixture enables dispatch; no client submits the retry again.
    core.mark_initialized().unwrap();
    let client = open_client(&core, fixture.owner).await;
    let fixture = Fixture {
        core,
        client,
        ..fixture
    };
    fixture.wait_rejected(counts.1 + 1).await;
    let settled = fixture.wait_task_status(session, task_id, "blocked").await;
    assert_eq!(settled["owner_member_id"], Value::Null);
    let revision = settled["revision"].as_u64().unwrap();
    assert_eq!(revision, queued["revision"].as_u64().unwrap() + 2);
    let after = fixture.task_completions(session, task_id).await;
    assert_eq!(after.len(), 2);
    assert!(after.contains(completion));
    let retry_completion = after
        .iter()
        .find(|entry| entry["id"] != completion["id"])
        .unwrap();
    assert_eq!(retry_completion["status"], "failed");
    assert_ne!(retry_completion["notice_input_id"], json!(notice_id));
    wait_idle_consumed_message(&fixture, session, &retry_completion["notice_input_id"]).await;

    let denied = fixture
        .call("team.task.save", enqueue(revision))
        .await
        .unwrap_err();
    let deny_data = denied.data.unwrap();
    assert_eq!(deny_data["code"], "team_task_redispatch_denied");
    assert_eq!(deny_data["reasons"], json!(["attempt_limit"]));
    assert_eq!(fixture.task(session, task_id).await, settled);
    fixture.core.drain_runtime(Duration::from_secs(2)).await;
    drop(fixture.core);

    let store = Storage::open(&fixture.data, &workspace).unwrap();
    let after_runs = store.member_runs(session, member).unwrap();
    assert_eq!(after_runs.len(), 2);
    assert!(after_runs.contains(run));
    let retry = after_runs.iter().find(|entry| entry.attempt == 2).unwrap();
    assert_eq!(retry.task_id, Some(task_id));
    assert_eq!(retry.http_status, Some(401));
    assert_eq!(retry.status, "failed");
    assert!(!retry.tools);
    assert_eq!(retry_completion["run_id"], json!(retry.id));
    let retry_dispatch = dispatch_record(&fixture.data, retry.dispatch_id.unwrap());
    assert_eq!(retry_dispatch.0, retry.id.to_string());
    assert_eq!(retry_dispatch.1, "failed");
    assert_eq!(
        task_dispatches(&fixture.data, task_id),
        vec![(member.to_string(), 1), (member.to_string(), 2)]
    );
    assert_eq!(
        dispatch_record(&fixture.data, dispatch_id),
        original_dispatch
    );
    assert_eq!(notice_consumer(&store), Some(consumed_by));
    assert_eq!(
        (fixture.mock.count(), fixture.mock.rejected()),
        (counts.0 + 1, counts.1 + 1)
    );
}

#[tokio::test]
async fn m5a_auto_admits_unstarted_manual_task_on_matching_revision() {
    let fixture = fixture().await;
    fixture.core.disable_skill_user_dir_for_test();
    fixture.start_team().await;
    let session = fixture.session().await;
    let worker = fixture.member(session, "reviewer", None, "").await;
    let manual = fixture
        .call(
            "team.task.save",
            json!({"session_id":session,"subject":"queued review","description":"check the draft"}),
        )
        .await
        .unwrap();
    let task_id: Uuid = serde_json::from_value(manual["id"].clone()).unwrap();
    let revision = manual["revision"].as_u64().unwrap();
    assert_eq!(manual["assignment_mode"], "manual");
    assert_eq!(manual["status"], "pending");
    assert_eq!(manual["owner_member_id"], Value::Null);

    let make_auto = |expected_revision| {
        fixture.call(
            "team.task.save",
            json!({
                "session_id":session,"id":task_id,"subject":"queued review",
                "assignment_mode":"auto","expected_revision":expected_revision,
            }),
        )
    };
    let conflict = make_auto(revision + 1).await.unwrap_err();
    assert_eq!(conflict.code, wire::CONFLICT);
    assert_eq!(fixture.task(session, task_id).await, manual);
    assert!(task_dispatches(&fixture.data, task_id).is_empty());

    let converted = make_auto(revision).await.unwrap();
    assert_eq!(converted["id"], json!(task_id));
    assert_eq!(converted["revision"], revision + 1);
    assert_eq!(converted["assignment_mode"], "auto");
    assert_eq!(converted["status"], "pending");
    assert_eq!(converted["description"], manual["description"]);

    let settled = fixture
        .wait_task_status(session, task_id, "completed")
        .await;
    assert_eq!(settled["assignment_mode"], "auto");
    assert_eq!(settled["revision"], revision + 3);
    assert_eq!(settled["owner_member_id"], Value::Null);
    assert_eq!(
        task_dispatches(&fixture.data, task_id),
        vec![(worker.to_string(), 1)],
        "entering the auto queue starts one first attempt for the same task"
    );
    let completions = fixture.task_completions(session, task_id).await;
    assert_eq!(completions.len(), 1);
    assert_eq!(completions[0]["status"], "completed");
    assert_eq!(completions[0]["member_id"], json!(worker));
}

#[tokio::test]
async fn pr3_unconfirmed_auto_response_cannot_be_redispatched() {
    let fixture = fixture().await;
    fixture.core.disable_skill_user_dir_for_test();
    fixture.start_team().await;
    let session = fixture.session().await;
    let selection = ModelSelection {
        provider_id: "mock".into(),
        model_id: "mock".into(),
    };
    let member = fixture
        .member(session, "slow worker", Some(selection.clone()), "")
        .await;
    // The fixture records the POST before waiting on this gate. Let the client
    // time out while waiting for headers, without giving it a provider outcome.
    let _held_response = fixture.mock.gate_next();
    let subject = "response never confirmed";
    let initial = fixture
        .call(
            "team.task.save",
            json!({"session_id": session, "subject": subject, "assignment_mode": "auto"}),
        )
        .await
        .unwrap();
    let task_id: Uuid = serde_json::from_value(initial["id"].clone()).unwrap();
    let blocked = fixture.wait_task_status(session, task_id, "blocked").await;
    let revision = blocked["revision"].as_u64().unwrap();
    let completions = fixture.task_completions(session, task_id).await;
    let [completion] = completions.as_slice() else {
        panic!("expected exactly one first-attempt completion: {completions:?}");
    };
    assert_eq!(completion["status"], "failed");
    wait_idle_consumed_message(&fixture, session, &completion["notice_input_id"]).await;
    assert_eq!(fixture.mock.count(), 2, "first POST and leader notice only");
    let first_request = fixture.mock.request(0);
    let messages = first_request["messages"].as_array().unwrap();
    assert_eq!(messages.last().unwrap()["content"], subject);

    // With the runtime drained, even a regression that accepts this save cannot
    // send the second request. Exercise the same gate used by the RPC directly.
    fixture.core.drain_runtime(Duration::from_secs(2)).await;
    drop(fixture.core);
    let workspace = fixture._temp.path().join("workspace");
    let mut store = Storage::open(&fixture.data, &workspace).unwrap();
    let runs = store.member_runs(session, member).unwrap();
    let [run] = runs.as_slice() else {
        panic!("expected one original run: {runs:?}");
    };
    assert_eq!(run.status, "failed");
    assert_eq!(run.error_kind.as_deref(), Some("timeout"));
    assert_eq!(run.error_code.as_deref(), Some("response_headers_idle"));
    assert_eq!(run.http_status, None);
    assert_eq!(run.attempt, 1);
    assert_eq!(json!(run.id), completion["run_id"]);
    let dispatches = task_dispatches(&fixture.data, task_id);
    assert_eq!(dispatches, vec![(member.to_string(), 1)]);
    let task = |store: &Storage| {
        store
            .tasks(session)
            .unwrap()
            .into_iter()
            .find(|task| task.id == task_id)
            .unwrap()
    };
    let save = serde_json::from_value(json!({
        "id": task_id, "subject": subject, "status": "pending", "assignment_mode": "auto"
    }))
    .unwrap();
    let denied = store
        .save_task(session, &save, Some(revision))
        .expect_err("a headers timeout after a received POST is not a confirmed failure");
    assert_eq!(denied.code, wire::CONFLICT);
    let data = denied.data.unwrap();
    assert_eq!(data["code"], "team_task_redispatch_denied");
    assert_eq!(data["reasons"], json!(["unknown_or_incomplete"]));
    assert_eq!(json!(task(&store)), blocked);

    // Simulate a pending receipt already written by the old gate. Neither the
    // read-only candidate scan nor a stale dispatch decision may admit attempt 2.
    let database = rusqlite::Connection::open(fixture.data.join("storage.sqlite3")).unwrap();
    assert_eq!(
        database
            .execute(
                "UPDATE team_tasks SET status='pending',revision=revision+1 WHERE id=?1",
                [task_id.to_string()],
            )
            .unwrap(),
        1
    );
    assert!(
        store
            .auto_dispatch_candidate(session, Some(&selection))
            .unwrap()
            .is_none()
    );
    assert!(
        store
            .dispatch_auto_task(
                session,
                Uuid::new_v4(),
                Uuid::new_v4(),
                "timeout-fixture",
                task_id,
                member,
                revision + 1,
                &selection,
                &run.input,
            )
            .unwrap()
            .is_none()
    );
    assert_eq!(task(&store).revision, revision + 1);
    assert_eq!(task(&store).status, "pending");
    store.recover_team_dispatches("timeout-recovery").unwrap();
    let parked = task(&store);
    assert_eq!(parked.id, task_id);
    assert_eq!(parked.status, "blocked");
    assert_eq!(parked.revision, revision + 2);
    store
        .recover_team_dispatches("timeout-recovery-again")
        .unwrap();
    assert_eq!(json!(task(&store)), json!(parked));
    assert_eq!(store.member_runs(session, member).unwrap(), runs);
    assert_eq!(
        json!(store.completion_list(session, 10).unwrap()),
        json!(completions)
    );
    assert_eq!(task_dispatches(&fixture.data, task_id), dispatches);
    assert_eq!(fixture.mock.count(), 2, "no second member request");
}

#[tokio::test]
async fn pr3_claim_intake_rehearsal_keeps_original_claim_readable() {
    // Only the assertion changes; build the candidate without the claim route
    // and capability in an isolated source copy, not by disabling the fixture.
    let frozen = std::env::var_os("PA_TEST_CLAIM_NEXT_REMOVED").is_some_and(|value| value == "1");
    // Prepare a previously accepted claim through the old storage transaction
    // before Core takes ownership. Do not run recovery on this fixture: its
    // handling of existing claims is a distinct cutover decision.
    let mut previous = None;
    let fixture = seeded_fixture(false, |store| {
        let session = store
            .create_session(Uuid::new_v4(), "old claim")
            .unwrap()
            .id;
        let prior_owner = store
            .create_member(session, "prior owner", None, "")
            .unwrap()
            .id;
        let task = serde_json::from_value(json!({"subject":"previously claimed"})).unwrap();
        let saved = store.save_task(session, &task, None).unwrap();
        let old_claim = store
            .claim_next_task(session, prior_owner)
            .unwrap()
            .unwrap();
        assert_eq!(old_claim.id, saved.id);
        previous = Some((session, prior_owner, old_claim));
    })
    .await;
    let (session, prior_owner, old_claim) = previous.unwrap();
    let old_id = old_claim.id;
    let info = fixture.call("system.info", json!({})).await.unwrap();
    let capabilities = info["capabilities"].as_array().unwrap();
    for retained in ["team.task.save", "team.task.list", "team.task.redispatch"] {
        assert!(
            capabilities.contains(&json!(retained)),
            "missing {retained}"
        );
    }
    assert_eq!(info["team"]["auto_dispatch"], false);
    let idle = fixture.member(session, "next worker", None, "").await;
    let ready = fixture
        .call(
            "team.task.save",
            json!({"session_id":session,"subject":"eligible and unclaimed"}),
        )
        .await
        .unwrap();
    let ready_id: Uuid = serde_json::from_value(ready["id"].clone()).unwrap();
    assert_eq!(ready["status"], "pending");
    assert_eq!(ready["assignment_mode"], "manual");
    assert_eq!(ready["owner_member_id"], Value::Null);
    let other_session = fixture.session().await;
    let other = fixture
        .call(
            "team.task.save",
            json!({"session_id":other_session,"subject":"other team","priority":100}),
        )
        .await
        .unwrap();
    let other_id: Uuid = serde_json::from_value(other["id"].clone()).unwrap();
    let db = rusqlite::Connection::open_with_flags(
        fixture.data.join("storage.sqlite3"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    let marker = |task_id: Uuid| -> Option<(String, String, String)> {
        rusqlite::OptionalExtension::optional(db.query_row(
            "SELECT team_id,member_id,claimed_at FROM team_task_claims WHERE task_id=?1",
            [task_id.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        ))
        .unwrap()
    };
    let old_marker = marker(old_id).expect("durable old claim marker");
    assert_eq!(old_marker.1, prior_owner.to_string());
    assert!(marker(ready_id).is_none());
    let session_params = json!({"session_id":session});
    let before = fixture
        .call("team.task.list", session_params.clone())
        .await
        .unwrap();
    assert_eq!(before.as_array().unwrap().len(), 2);
    let params = json!({
        "client_ref":fixture.client,
        "request":[
            wire::request(71, "team.task.claim_next", json!({"session_id":session,"member_id":idle})),
            wire::request(72, "team.task.list", session_params),
        ]
    });
    let unauthenticated = fixture
        .core
        .handle(Uuid::new_v4(), "rpc.dispatch", params.clone())
        .await
        .unwrap_err();
    assert_eq!(unauthenticated.code, wire::CLIENT_CLOSED);
    let response = fixture
        .core
        .handle(fixture.owner, "rpc.dispatch", params)
        .await
        .unwrap();
    let [claim, readback] = response["response"].as_array().unwrap().as_slice() else {
        panic!("expected two authenticated replies: {response}");
    };
    assert_eq!(claim["jsonrpc"], "2.0");
    assert_eq!(claim["id"], 71);
    assert_eq!(readback["jsonrpc"], "2.0");
    assert_eq!(readback["id"], 72);
    assert!(readback.get("error").is_none());
    if frozen {
        assert_eq!(claim["error"]["code"], -32601);
        assert!(claim.get("result").is_none());
        assert_eq!(readback["result"], before);
        assert!(marker(ready_id).is_none());
    } else {
        assert!(claim.get("error").is_none());
        assert_eq!(claim["result"]["id"], ready["id"]);
        assert_eq!(claim["result"]["status"], "in_progress");
        assert_eq!(claim["result"]["owner_member_id"], json!(idle));
        assert_eq!(
            claim["result"]["revision"],
            ready["revision"].as_u64().unwrap() + 1
        );
        assert_eq!(readback["result"].as_array().unwrap().len(), 2);
        assert_eq!(marker(ready_id).unwrap().1, idle.to_string());
    }
    assert_eq!(
        capabilities.contains(&json!("team.task.claim_next")),
        !frozen
    );
    assert_eq!(fixture.task(session, old_id).await, json!(old_claim));
    assert_eq!(marker(old_id), Some(old_marker));
    assert_eq!(fixture.task(other_session, other_id).await, other);
    assert!(marker(other_id).is_none());
    for task_id in [old_id, ready_id, other_id] {
        assert!(task_dispatches(&fixture.data, task_id).is_empty());
    }
    for member in [prior_owner, idle] {
        assert_eq!(member_run_count(&fixture.data, member), 0);
    }
    let completions: i64 = db
        .query_row("SELECT count(*) FROM team_completions", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(completions, 0);
    assert_eq!(fixture.mock.count(), 0);
    assert_eq!(fixture.mock.rejected(), 0);

    let view = fixture
        .call("team.get", json!({"session_id":session}))
        .await
        .unwrap();
    assert_eq!(view["capabilities"]["auto_dispatch"], false);
    assert_eq!(
        (
            &info["team"]["queue_stealing"],
            &view["capabilities"]["queue_stealing"],
        ),
        (&json!(!frozen), &json!(!frozen)),
        "queue_stealing in system.info and team.get must reflect the intake route"
    );
}

#[tokio::test]
async fn pr3_current_claim_batch_can_commit_after_core_stops_intake() {
    let fixture = fixture().await;
    let session = fixture.session().await;
    let running_member = fixture.member(session, "invoked", None, "").await;
    let admitted_claimant = fixture.member(session, "admitted", None, "").await;
    let new_claimant = fixture.member(session, "new", None, "").await;
    let pending = fixture
        .call(
            "team.task.save",
            json!({"session_id":session,"subject":"unclaimed manual task"}),
        )
        .await
        .unwrap();
    let task_id: Uuid = serde_json::from_value(pending["id"].clone()).unwrap();
    assert_eq!(pending["status"], "pending");
    assert_eq!(pending["assignment_mode"], "manual");
    assert_eq!(pending["owner_member_id"], Value::Null);

    let _held_reply = fixture.mock.gate_next();
    let batch = fixture.core.handle(
        fixture.owner,
        "rpc.dispatch",
        json!({"client_ref":fixture.client,"request":[
            wire::request(81, "team.member.invoke", json!({
                "session_id":session,"member_id":running_member,"input":"hold admitted batch"
            })),
            wire::request(82, "team.task.claim_next", json!({
                "session_id":session,"member_id":admitted_claimant
            })),
            wire::request(83, "team.task.list", json!({"session_id":session})),
        ]}),
    );
    tokio::pin!(batch);
    tokio::select! {
        () = fixture.wait_count(1) => {}
        early = &mut batch => panic!("batch completed before the stop boundary: {early:?}"),
    }
    assert_eq!(
        fixture.mock.request(0)["messages"]
            .as_array()
            .unwrap()
            .last()
            .unwrap()["content"],
        "hold admitted batch"
    );
    assert_eq!(fixture.task(session, task_id).await, pending);

    // Do not poll the admitted batch again until Core has closed fresh intake.
    // Shutdown cancels the invocation without releasing the mock reply.
    fixture.core.begin_shutdown();
    let rejected = fixture
        .core
        .handle(
            fixture.owner,
            "rpc.dispatch",
            json!({"client_ref":fixture.client,"request":wire::request(
                84, "team.task.claim_next", json!({"session_id":session,"member_id":new_claimant})
            )}),
        )
        .await
        .unwrap_err();
    assert_eq!(rejected.code, wire::NOT_READY);

    let settled = tokio::time::timeout(Duration::from_secs(2), &mut batch)
        .await
        .expect("the admitted batch should settle without the mock reply")
        .unwrap();
    let [invocation, claim, readback] = settled["response"].as_array().unwrap().as_slice() else {
        panic!("expected three replies from the admitted batch: {settled}");
    };
    assert_eq!(invocation["id"], 81);
    assert_eq!(invocation["error"]["code"], wire::NOT_READY);
    assert!(invocation.get("result").is_none());
    assert_eq!(claim["id"], 82);
    assert_eq!(readback["id"], 83);
    let claimed = &claim["result"];
    assert_eq!(claimed["id"], json!(task_id));
    assert_eq!(claimed["team_id"], pending["team_id"]);
    assert_eq!(claimed["owner_member_id"], json!(admitted_claimant));
    assert_eq!(claimed["status"], "in_progress");
    assert_eq!(claimed["assignment_mode"], "manual");
    assert_eq!(
        claimed["revision"],
        pending["revision"].as_u64().unwrap() + 1
    );
    assert_eq!(readback["result"], json!([claimed]));

    let db = rusqlite::Connection::open_with_flags(
        fixture.data.join("storage.sqlite3"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    let marker: (String, String) = db
        .query_row(
            "SELECT team_id, member_id FROM team_task_claims WHERE task_id=?1",
            [task_id.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(marker.0, pending["team_id"].as_str().unwrap());
    assert_eq!(marker.1, admitted_claimant.to_string());
    let history: (i64, i64, i64) = db
        .query_row(
            "SELECT (SELECT count(*) FROM team_task_dispatches WHERE task_id=?1),
                    (SELECT count(*) FROM team_member_runs WHERE task_id=?1),
                    (SELECT count(*) FROM team_completions WHERE task_id=?1)",
            [task_id.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(history, (0, 0, 0));
    assert_eq!(fixture.mock.count(), 1);
    assert_eq!(fixture.mock.rejected(), 0);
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
