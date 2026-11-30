#![cfg(target_os = "linux")]
//! Real Core + Runtime + loopback mock provider vertical slice for the
//! workspace-only model knowledge-base tools.
//!
//! The test seeds one active workspace item through real Core RPC, then lets a
//! loopback OpenAI-compatible mock drive four model requests:
//!
//! 1. observe the expected tool registry and call `kb_search`;
//! 2. read the bounded search hits and call `kb_item_get` with the real id;
//! 3. read the real item revision/body and call `kb_proposal_create`;
//! 4. read the pending-review response and answer with final text.
//!
//! It asserts the proposal stays `pending_review`, the active item body and
//! revision do not change, `created_by` is the Core-derived
//! `model:session:<uuid>` subject, every call has durable intent/started/result
//! evidence, request snapshots map the three KB wire names, and exported/replayed
//! evidence proves the calls and results without claiming to rebuild KB state.
//!
//! No external network, real credential or user data is used: the provider is a
//! bounded loopback axum task with a per-test fabricated key file.

use axum::{
    Json, Router,
    extract::State,
    http::header,
    response::{IntoResponse, Response},
    routing::post,
};
use base64::Engine;
use progressive_agent::bundle::verify_bundle;
use progressive_agent::core::Core;
use progressive_agent::exports::ExportSettings;
use progressive_agent::journal::ModelSelection;
use progressive_agent::prompts::PromptSettings;
use progressive_agent::providers::catalog::{ModelDefinition, ProviderCatalog, ProviderDefinition};
use progressive_agent::providers::chat::Profile;
use progressive_agent::runtime::RuntimeSettings;
use progressive_agent::storage::Storage;
use progressive_agent::tools::{ToolHost, ToolSettings};
use progressive_agent::wire::{self, RpcError};
#[path = "support/live_tool.rs"]
mod live_tool;
use live_tool::tool_arguments;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use uuid::Uuid;
#[path = "support/kb_model_delete.rs"]
mod model_delete;
#[path = "support/kb_model_new.rs"]
mod model_new;

const KEY: &str = "fake-kb-tools-vertical-key";
const QUERY: &str = "needle";
const TITLE: &str = "Model KB tools vertical needle";
const BODY: &str =
    "The active body must remain unchanged while the model proposal is pending review.";
const CANDIDATE_TITLE: &str = "Model proposed KB update";
const PROPOSAL_REASON: &str = "The model found a bounded update for human review.";
const CANDIDATE_BODY: &str =
    "Proposed body from a loopback model request; it is not active knowledge.";

const BASE_WIRE_TOOLS: [&str; 25] = [
    "get_system_time",
    "context_search",
    "context_event_get",
    "file_read",
    "file_write",
    "file_list",
    "file_glob",
    "file_search",
    "file_edit",
    "command_execute",
    "task_plan_get",
    "task_plan_set",
    "job_start",
    "job_read",
    "document_capabilities",
    "document_inspect",
    "document_write",
    "user_question",
    "progress_get",
    "progress_update",
    "goal_get",
    "goal_create",
    "goal_update",
    "web_read",
    "help",
];
const KB_WIRE_TOOLS: [&str; 8] = [
    "kb_search",
    "kb_item_get",
    "kb_proposal_create",
    "kb_category_list",
    "kb_proposal_create_new",
    "kb_global_search",
    "kb_global_item_get",
    "kb_global_category_list",
];
const KB_CANONICAL_TOOLS: [&str; 8] = [
    "kb.search",
    "kb.item.get",
    "kb.proposal.create",
    "kb.category.list",
    "kb.proposal.create_new",
    "kb.global.search",
    "kb.global.item.get",
    "kb.global.category.list",
];

#[derive(Clone)]
struct Expected {
    id: Uuid,
    revision: u64,
    title: String,
    body: String,
}

#[derive(Clone)]
struct MockState {
    requests: Arc<Mutex<Vec<Value>>>,
    expected: Arc<Mutex<Option<Expected>>>,
    registry_only: bool,
    reuse: bool,
    new_items: bool,
    deletion: bool,
}

struct Mock {
    url: String,
    state: MockState,
    task: tokio::task::JoinHandle<()>,
}

impl Mock {
    async fn new() -> Self {
        Self::with_registry_only(false).await
    }

    async fn registry_only() -> Self {
        Self::with_registry_only(true).await
    }

    async fn reuse() -> Self {
        Self::with_mode(false, true).await
    }

    async fn with_registry_only(registry_only: bool) -> Self {
        Self::with_mode(registry_only, false).await
    }

    async fn with_mode(registry_only: bool, reuse: bool) -> Self {
        Self::with_modes(registry_only, reuse, false).await
    }

    async fn with_modes(registry_only: bool, reuse: bool, new_items: bool) -> Self {
        Self::with_all_modes(registry_only, reuse, new_items, false).await
    }

    async fn with_all_modes(
        registry_only: bool,
        reuse: bool,
        new_items: bool,
        deletion: bool,
    ) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let state = MockState {
            requests: Arc::new(Mutex::new(Vec::new())),
            expected: Arc::new(Mutex::new(None)),
            registry_only,
            reuse,
            new_items,
            deletion,
        };
        let router = Router::new()
            .route("/chat/completions", post(mock_chat))
            .with_state(state.clone());
        let task = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        Self { url, state, task }
    }

    fn count(&self) -> usize {
        self.state.requests.lock().unwrap().len()
    }

    fn requests(&self) -> Vec<Value> {
        self.state.requests.lock().unwrap().clone()
    }

    fn expect(&self, expected: Expected) {
        *self.state.expected.lock().unwrap() = Some(expected);
    }
}

impl Drop for Mock {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn mock_chat(State(state): State<MockState>, Json(body): Json<Value>) -> Response {
    let n = {
        let mut requests = state.requests.lock().unwrap();
        requests.push(body.clone());
        requests.len()
    };
    let expected = state.expected.lock().unwrap().clone();
    let mut message = if state.deletion {
        model_delete::script(n, &body, expected.expect("seeded deletion target"))
    } else if state.new_items {
        model_new::script(n, &body)
    } else if state.reuse {
        script_reuse(n, &body, expected)
    } else if state.registry_only {
        assert_eq!(n, 1, "registry-only mock accepts exactly one request");
        assert_main_registry(&body);
        text("KB tools are installed after runtime configuration.")
    } else {
        script(n, &body, expected)
    };
    let finish = if let Some(calls) = message.get_mut("tool_calls").and_then(Value::as_array_mut) {
        for (index, call) in calls.iter_mut().enumerate() {
            call["index"] = json!(index);
        }
        "tool_calls"
    } else {
        "stop"
    };
    let chunk = json!({
        "id": "kb-tools-mock",
        "object": "chat.completion.chunk",
        "model": "mock-wire",
        "choices": [{"index": 0, "delta": message, "finish_reason": null}]
    });
    let end = json!({
        "id": "kb-tools-mock",
        "object": "chat.completion.chunk",
        "model": "mock-wire",
        "choices": [{"index": 0, "delta": {}, "finish_reason": finish}],
        "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15}
    });
    (
        [(header::CONTENT_TYPE, "text/event-stream")],
        format!("data: {chunk}\n\ndata: {end}\n\ndata: [DONE]\n\n"),
    )
        .into_response()
}

fn script(n: usize, body: &Value, expected: Option<Expected>) -> Value {
    if n == 1 {
        assert_main_registry(body);
        return calls(vec![call(
            "kb-search-1",
            "kb_search",
            json!({"query": QUERY, "limit": 5}),
        )]);
    }
    let expected = expected.expect("the test seeds the expected item before submitting");
    match n {
        2 => {
            let result = tool_result(body, "kb-search-1");
            let hit = find_item(&result, expected.id)
                .unwrap_or_else(|| panic!("search result lacks the seeded item: {result}"));
            assert_eq!(hit["title"], expected.title);
            assert_eq!(hit["id"], json!(expected.id));
            calls(vec![call(
                "kb-get-1",
                "kb_item_get",
                json!({"id": expected.id}),
            )])
        }
        3 => {
            let result = tool_result(body, "kb-get-1");
            let item = find_object(&result, &|value| {
                is_id(value, expected.id) && value.get("revision").is_some()
            })
            .unwrap_or_else(|| panic!("item result lacks the seeded item: {result}"));
            assert_eq!(item["revision"], json!(expected.revision));
            assert_eq!(item["body"], expected.body);
            assert!(
                item.get("revisions").is_none(),
                "kb.item.get must not expose revisions"
            );
            calls(vec![call(
                "kb-proposal-1",
                "kb_proposal_create",
                json!({
                    "target_item_id": expected.id,
                    "base_revision": expected.revision,
                    "reason": PROPOSAL_REASON,
                    "candidate": {
                        "title": CANDIDATE_TITLE,
                        "body": CANDIDATE_BODY,
                        "process": "proposed process",
                        "structure": "proposed structure",
                        "relation_summary": "proposed relation summary",
                        "confidence": 0.75,
                    },
                }),
            )])
        }
        4 => {
            let result = tool_result(body, "kb-proposal-1");
            let proposal = find_object(&result, &|value| {
                value.get("status").and_then(Value::as_str) == Some("pending_review")
            })
            .unwrap_or_else(|| panic!("proposal result is not pending review: {result}"));
            assert_eq!(proposal["target"], json!(expected.id));
            assert_eq!(proposal["base"], json!(expected.revision));
            assert_eq!(proposal["applied"], false);
            assert_eq!(proposal["requires_review"], true);
            text("The knowledge base proposal is pending review; active knowledge is unchanged.")
        }
        _ => panic!("unexpected model request {n}"),
    }
}

const REUSE_QUERY: &str = "Deployment retry";
const RETRY_V1: &str = "Retry once without waiting.";
const RETRY_V2: &str = "Retry three times with exponential backoff for transient HTTP 503 only.";
const RETRY_V3: &str = "Retry twice with capped exponential backoff for transient HTTP 503 only.";

fn script_reuse(n: usize, body: &Value, expected: Option<Expected>) -> Value {
    if n == 1 {
        assert_main_registry(body);
        return calls(vec![call(
            "reuse-search-1",
            "kb_search",
            json!({"query":REUSE_QUERY,"limit":5}),
        )]);
    }
    let expected = expected.expect("reuse stage requires an expected item version");
    match n {
        2 => {
            let result = tool_result(body, "reuse-search-1");
            assert!(find_item(&result, expected.id).is_some());
            calls(vec![call(
                "reuse-get-1",
                "kb_item_get",
                json!({"id":expected.id}),
            )])
        }
        3 => {
            let result = tool_result(body, "reuse-get-1");
            let item = find_item(&result, expected.id).unwrap();
            assert_eq!(item["body"], RETRY_V1);
            calls(vec![call(
                "reuse-proposal-1",
                "kb_proposal_create",
                json!({
                    "target_item_id":expected.id,"base_revision":expected.revision,
                    "reason":"Verified by the isolated retry integration test; applies only to transient HTTP 503.",
                    "candidate":{"title":expected.title,"body":RETRY_V2,"confidence":0.95}
                }),
            )])
        }
        4 => {
            let result = tool_result(body, "reuse-proposal-1");
            let proposal = find_object(&result, &|value| {
                value.get("status").and_then(Value::as_str) == Some("pending_review")
            })
            .unwrap();
            assert_eq!(proposal["target"], json!(expected.id));
            assert_eq!(proposal["applied"], false);
            text("The retry update is pending human review; the active item is unchanged.")
        }
        5 => calls(vec![call(
            "reuse-search-2",
            "kb_search",
            json!({"query":REUSE_QUERY,"limit":5}),
        )]),
        6 => {
            let result = tool_result(body, "reuse-search-2");
            assert!(find_item(&result, expected.id).is_some());
            calls(vec![call(
                "reuse-get-2",
                "kb_item_get",
                json!({"id":expected.id}),
            )])
        }
        7 => {
            let result = tool_result(body, "reuse-get-2");
            let item = find_item(&result, expected.id).unwrap();
            assert_eq!(item["body"], RETRY_V2);
            text(&format!(
                "Reuse approved item {} at revision {}: {}",
                expected.id, expected.revision, RETRY_V2
            ))
        }
        8 => calls(vec![call(
            "reuse-search-3",
            "kb_search",
            json!({"query":REUSE_QUERY,"limit":5}),
        )]),
        9 => {
            let result = tool_result(body, "reuse-search-3");
            assert!(find_item(&result, expected.id).is_some());
            calls(vec![call(
                "reuse-get-3",
                "kb_item_get",
                json!({"id":expected.id}),
            )])
        }
        10 => {
            let result = tool_result(body, "reuse-get-3");
            let item = find_item(&result, expected.id).unwrap();
            assert_eq!(item["body"], RETRY_V3);
            text(&format!(
                "Use corrected item {} at revision {}: {}",
                expected.id, expected.revision, RETRY_V3
            ))
        }
        11 => calls(vec![call(
            "reuse-search-4",
            "kb_search",
            json!({"query":REUSE_QUERY,"limit":5}),
        )]),
        12 => {
            let result = tool_result(body, "reuse-search-4");
            assert!(
                find_item(&result, expected.id).is_none(),
                "disabled item must not be reused: {result}"
            );
            text("The former retry item is disabled, so do not cite its old contents.")
        }
        _ => panic!("unexpected reuse model request {n}"),
    }
}

fn calls(calls: Vec<Value>) -> Value {
    json!({"role": "assistant", "content": null, "tool_calls": calls})
}

fn call(id: &str, name: &str, arguments: Value) -> Value {
    json!({
        "id": id,
        "type": "function",
        "function": {"name": name, "arguments": tool_arguments(name, arguments)}
    })
}

fn text(content: &str) -> Value {
    json!({"role": "assistant", "content": content})
}

/// Main requests expose only the expected workspace KB tools and the shared
/// read tools. No approve, reject or arbitrary scope override is visible.
fn assert_main_registry(body: &Value) {
    let tools = body["tools"]
        .as_array()
        .expect("main request exposes tools");
    let names = tools
        .iter()
        .map(|tool| {
            tool["function"]["name"]
                .as_str()
                .expect("tool definition name")
        })
        .collect::<Vec<_>>();
    let observed = names.iter().copied().collect::<BTreeSet<_>>();
    let mut expected = BASE_WIRE_TOOLS.into_iter().collect::<BTreeSet<_>>();
    expected.extend(KB_WIRE_TOOLS);
    assert_eq!(observed, expected, "unexpected model-visible tool registry");
    assert_eq!(
        names.iter().filter(|name| name.starts_with("kb_")).count(),
        KB_WIRE_TOOLS.len()
    );
    for forbidden in [
        "kb_proposal_approve",
        "kb_proposal_reject",
        "kb_item_create",
        "kb_item_update",
        "kb_relation_create",
        "kb_evidence_add",
        "kb_scope",
    ] {
        assert!(
            !observed.contains(forbidden),
            "{forbidden} must not be visible"
        );
    }
    for tool in tools {
        let name = tool["function"]["name"].as_str().unwrap_or_default();
        let properties = &tool["function"]["parameters"]["properties"];
        if name.starts_with("kb_") {
            assert!(
                properties.get("scope").is_none(),
                "{name} must not accept a scope"
            );
        }
        if matches!(name, "kb_search" | "kb_global_search") {
            assert_eq!(properties["tag_ids"]["items"]["format"], "uuid");
            assert_eq!(properties["tag_ids"]["maxItems"], 32);
            assert!(properties.get("include_archived").is_none());
        }
    }
}

fn tool_envelope(body: &Value, provider_tool_id: &str) -> Value {
    let messages = body["messages"].as_array().expect("request messages");
    let matches = messages
        .iter()
        .filter(|message| message["role"] == "tool" && message["tool_call_id"] == provider_tool_id)
        .collect::<Vec<_>>();
    assert_eq!(
        matches.len(),
        1,
        "exactly one tool response for {provider_tool_id}"
    );
    serde_json::from_str(matches[0]["content"].as_str().expect("tool content"))
        .expect("tool result envelope JSON")
}

fn tool_result(body: &Value, provider_tool_id: &str) -> Value {
    let envelope = tool_envelope(body, provider_tool_id);
    assert_eq!(
        envelope["status"], "completed",
        "tool {provider_tool_id} did not complete: {envelope}"
    );
    envelope["result"].clone()
}

fn find_object<'a>(value: &'a Value, predicate: &dyn Fn(&Value) -> bool) -> Option<&'a Value> {
    if predicate(value) {
        return Some(value);
    }
    match value {
        Value::Object(object) => object
            .values()
            .find_map(|child| find_object(child, predicate)),
        Value::Array(rows) => rows.iter().find_map(|child| find_object(child, predicate)),
        _ => None,
    }
}

fn is_id(value: &Value, id: Uuid) -> bool {
    value
        .get("id")
        .and_then(Value::as_str)
        .and_then(|text| Uuid::parse_str(text).ok())
        == Some(id)
}

fn find_item(value: &Value, id: Uuid) -> Option<&Value> {
    find_object(value, &|candidate| is_id(candidate, id))
}

fn assistant_call(body: &Value, wire_name: &str) -> Value {
    body["messages"]
        .as_array()
        .expect("request messages")
        .iter()
        .filter_map(|message| message["tool_calls"].as_array())
        .flat_map(|calls| calls.iter())
        .find(|call| call["function"]["name"] == wire_name)
        .unwrap_or_else(|| panic!("no assistant tool call {wire_name}"))
        .clone()
}

fn call_arguments(call: &Value) -> Value {
    serde_json::from_str(
        call["function"]["arguments"]
            .as_str()
            .expect("tool call arguments"),
    )
    .expect("tool call arguments JSON")
}

fn wire_to_canonical(wire_name: &str) -> &'static str {
    match wire_name {
        "kb_search" => "kb.search",
        "kb_item_get" => "kb.item.get",
        "kb_proposal_create" => "kb.proposal.create",
        "kb_category_list" => "kb.category.list",
        "kb_proposal_create_new" => "kb.proposal.create_new",
        "kb_global_search" => "kb.global.search",
        "kb_global_item_get" => "kb.global.item.get",
        "kb_global_category_list" => "kb.global.category.list",
        other => panic!("unexpected KB wire tool {other}"),
    }
}

struct Fixture {
    core: Arc<Core>,
    owner: Uuid,
    client: Uuid,
    // Declared last so the temporary data/workspace tree outlives Core.
    _temp: tempfile::TempDir,
}

async fn fixture(mock: &Mock) -> Fixture {
    fixture_with_order(mock, true).await
}

async fn fixture_with_order(mock: &Mock, kb_first: bool) -> Fixture {
    let temp = tempfile::tempdir().unwrap();
    let data = temp.path().join("data");
    let workspace = temp.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    let key_path = temp.path().join("provider.key");
    std::fs::write(&key_path, KEY).unwrap();
    std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o600)).unwrap();

    let mut provider = ProviderDefinition {
        name: "mock".into(),
        profile: Profile::OpenAi,
        base_url: mock.url.clone(),
        api_key_env: String::new(),
        api_key_file: key_path.to_string_lossy().into_owned(),
        idle_timeout_ms: 2_000,
        total_timeout_ms: 5_000,
        ..ProviderDefinition::default()
    };
    let mut model = ModelDefinition::default();
    model.wire_model = "mock-wire".into();
    model.max_output_tokens = 256;
    model.context_window = 131072;
    model.tools = true;
    provider.models.insert("mock".into(), model);
    let catalog = ProviderCatalog {
        default: Some(ModelSelection {
            provider_id: "mock".into(),
            model_id: "mock".into(),
        }),
        providers: BTreeMap::from([("mock".into(), provider)]),
    };

    let storage = Storage::open(&data, &workspace).unwrap();
    let tools = Arc::new(ToolHost::new(&workspace, ToolSettings::default()).unwrap());
    let core = Core::new(storage, 4);
    // Exercise both production startup orders. Core must converge on the same
    // installed KB service whether KB or Runtime is configured first.
    if kb_first {
        core.configure_kb(
            workspace.clone(),
            progressive_agent::kb::KbLimits::default(),
            vec![data.clone()],
        )
        .unwrap();
    }
    let runtime = RuntimeSettings {
        context_budget_tokens: Some(131072),
        ..RuntimeSettings::default()
    };
    core.configure_catalog_runtime(tools, catalog, PromptSettings::default(), runtime)
        .await
        .unwrap();
    core.disable_skill_user_dir_for_test();
    if !kb_first {
        core.configure_kb(
            workspace,
            progressive_agent::kb::KbLimits::default(),
            vec![data.clone()],
        )
        .unwrap();
    }
    core.configure_exports(data, ExportSettings::default())
        .await
        .unwrap();
    core.initialized();
    let owner = Uuid::new_v4();
    let client = core
        .handle(owner, "client.open", json!({"key": "kb-tools-vertical"}))
        .await
        .unwrap()["client_ref"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    Fixture {
        core,
        owner,
        client,
        _temp: temp,
    }
}

async fn dispatch(
    core: &Core,
    instance: Uuid,
    client_ref: Uuid,
    method: &str,
    params: Value,
) -> Result<Value, RpcError> {
    let forwarded = core
        .handle(
            instance,
            "rpc.dispatch",
            json!({
                "client_ref": client_ref,
                "request": wire::request("kb-tools-vertical", method, params),
            }),
        )
        .await?;
    let response = forwarded["response"].clone();
    if let Some(error) = response.get("error") {
        return Err(serde_json::from_value(error.clone()).unwrap());
    }
    Ok(response.get("result").cloned().unwrap_or(Value::Null))
}

async fn all_events(core: &Core, owner: Uuid, client: Uuid, session: Uuid) -> Vec<Value> {
    let mut events = Vec::new();
    let mut after = "0".to_owned();
    loop {
        let page = dispatch(
            core,
            owner,
            client,
            "session.events",
            json!({"session_id": session, "after_seq": after, "limit": 128}),
        )
        .await
        .unwrap();
        let batch = page["events"].as_array().unwrap();
        events.extend(batch.iter().cloned());
        let next = page["next_seq"].as_str().unwrap().to_owned();
        if batch.is_empty() || next == after {
            break;
        }
        after = next;
    }
    events
}

/// Polls the real runtime state; no fixed sleep is assumed as a completion proof.
async fn wait_terminal(core: &Core, owner: Uuid, client: Uuid, session: Uuid) -> Value {
    loop {
        let state = dispatch(
            core,
            owner,
            client,
            "session.state",
            json!({"session_id": session}),
        )
        .await
        .unwrap();
        let terminal_run = state["runs"].as_array().is_some_and(|runs| {
            runs.iter().any(|run| {
                matches!(
                    run["status"].as_str(),
                    Some("completed" | "failed" | "stopped" | "interrupted" | "needs_review")
                )
            })
        });
        if state["active_run_id"].is_null() && terminal_run {
            return state;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn model_kb_tools_vertical_slice() {
    tokio::time::timeout(Duration::from_secs(45), async {
        let mock = Mock::new().await;
        let fixture = fixture(&mock).await;
        let core = &fixture.core;
        let owner = fixture.owner;
        let client = fixture.client;

        // Seed one real active item through the same Core RPC surface a user or
        // UI would use. The id and revision are never hardcoded.
        let category = dispatch(
            core,
            owner,
            client,
            "kb.category.create",
            json!({"scope": "workspace", "name": "Model KB tools vertical"}),
        )
        .await
        .unwrap()["category"]["id"]
            .as_str()
            .unwrap()
            .parse::<Uuid>()
            .unwrap();
        let created = dispatch(
            core,
            owner,
            client,
            "kb.item.create",
            json!({
                "scope": "workspace",
                "category_id": category,
                "title": TITLE,
                "body": BODY,
                "process": "seed process",
                "structure": "seed structure",
                "relation_summary": "seed relation summary",
                "status": "active",
            }),
        )
        .await
        .unwrap();
        let item_id = created["item"]["id"]
            .as_str()
            .unwrap()
            .parse::<Uuid>()
            .unwrap();
        let revision = created["item"]["revision"].as_u64().unwrap();
        assert_eq!(created["item"]["body"], BODY);
        mock.expect(Expected {
            id: item_id,
            revision,
            title: TITLE.into(),
            body: BODY.into(),
        });

        let session = dispatch(
            core,
            owner,
            client,
            "session.create",
            json!({"operation_id": Uuid::new_v4(), "title": "kb tools vertical"}),
        )
        .await
        .unwrap()["id"]
            .as_str()
            .unwrap()
            .parse::<Uuid>()
            .unwrap();
        dispatch(
            core,
            owner,
            client,
            "session.submit",
            json!({
                "session_id": session,
                "operation_id": Uuid::new_v4(),
                "text": "Search the workspace knowledge base, read the matching item, then propose a bounded update for review.",
            }),
        )
        .await
        .unwrap();

        let state = tokio::time::timeout(
            Duration::from_secs(25),
            wait_terminal(core, owner, client, session),
        )
        .await
        .expect("the model turn did not reach a terminal state");
        let runs = state["runs"].as_array().unwrap();
        assert_eq!(runs.len(), 1, "one submitted turn must mean one run");
        if runs[0]["status"] != "completed" {
            let events = all_events(core, owner, client, session).await;
            panic!(
                "turn failed: run={}\nevents={}",
                runs[0],
                serde_json::to_string_pretty(&events).unwrap()
            );
        }
        assert_eq!(mock.count(), 4, "the chain must be exactly four model requests");

        // Every main request, including the tool-result follow-ups, sees the
        // same expected registry and only the three KB tools.
        let requests = mock.requests();
        assert_eq!(requests.len(), 4);
        for request in &requests {
            assert_main_registry(request);
        }
        // A request body only contains the history before its own response, so
        // the previous assistant call appears in the following request.
        let search_args = call_arguments(&assistant_call(&requests[1], "kb_search"));
        assert_eq!(search_args["query"], QUERY);
        let get_args = call_arguments(&assistant_call(&requests[2], "kb_item_get"));
        assert_eq!(get_args["id"], json!(item_id));
        let proposal_args = call_arguments(&assistant_call(&requests[3], "kb_proposal_create"));
        assert_eq!(proposal_args["target_item_id"], json!(item_id));
        assert_eq!(proposal_args["base_revision"], json!(revision));
        assert_eq!(proposal_args["reason"], PROPOSAL_REASON);
        let candidate = proposal_args["candidate"].as_object().unwrap();
        assert_eq!(
            candidate.keys().map(String::as_str).collect::<BTreeSet<_>>(),
            BTreeSet::from([
                "title",
                "body",
                "process",
                "structure",
                "relation_summary",
                "confidence",
            ]),
            "the model candidate is limited to the documented scalar fields"
        );

        // Durable evidence: four snapshots, three intent/started/result chains.
        let events = all_events(core, owner, client, session).await;
        let snapshots = events
            .iter()
            .filter(|event| event["type"] == "request.snapshot")
            .collect::<Vec<_>>();
        assert_eq!(snapshots.len(), 4);
        for snapshot in &snapshots {
            assert_eq!(snapshot["payload"]["purpose"], "main");
            let mapping = &snapshot["payload"]["tool_name_mapping"];
            for (wire_name, canonical) in [
                ("kb_search", "kb.search"),
                ("kb_item_get", "kb.item.get"),
                ("kb_proposal_create", "kb.proposal.create"),
            ] {
                assert_eq!(
                    mapping.get(wire_name).and_then(Value::as_str),
                    Some(canonical),
                    "snapshot mapping must expose {wire_name}"
                );
            }
            assert!(
                mapping
                    .as_object()
                    .unwrap()
                    .keys()
                    .all(|key| !key.contains("approve") && !key.contains("reject")),
                "no approval tool may appear in the mapping"
            );
        }

        let responses = events
            .iter()
            .filter(|event| event["type"] == "model.response")
            .collect::<Vec<_>>();
        assert_eq!(responses.len(), 4);
        for (index, canonical) in ["kb.search", "kb.item.get", "kb.proposal.create"]
            .into_iter()
            .enumerate()
        {
            let slots = responses[index]["payload"]["call_slots"].as_array().unwrap();
            assert_eq!(slots.len(), 1, "request {} makes one call", index + 1);
            assert_eq!(slots[0]["name"], canonical);
        }
        assert!(
            responses[3]["payload"]["call_slots"]
                .as_array()
                .unwrap()
                .is_empty(),
            "request 4 only returns final text"
        );
        assert!(
            responses[3]["payload"]["message"]["content"]
                .as_str()
                .is_some_and(|text| !text.trim().is_empty()),
            "request 4 must have a final assistant text"
        );
        let mut calls = BTreeMap::new();
        for response in &responses {
            for slot in response["payload"]["call_slots"].as_array().unwrap() {
                let wire_name = slot["provider_tool_name"].as_str().unwrap();
                if wire_name.starts_with("kb_") {
                    let canonical = slot["name"].as_str().unwrap();
                    assert_eq!(wire_to_canonical(wire_name), canonical);
                    calls.insert(
                        slot["call_id"].as_str().unwrap().to_owned(),
                        canonical.to_owned(),
                    );
                }
            }
        }
        assert_eq!(calls.len(), 3);
        assert_eq!(
            calls.values().map(String::as_str).collect::<BTreeSet<_>>(),
            ["kb.search", "kb.item.get", "kb.proposal.create"].into_iter().collect::<BTreeSet<_>>()
        );

        let intents = events
            .iter()
            .filter(|event| event["type"] == "tool.intent")
            .collect::<Vec<_>>();
        let started = events
            .iter()
            .filter(|event| event["type"] == "tool.started")
            .collect::<Vec<_>>();
        let results = events
            .iter()
            .filter(|event| event["type"] == "tool.result")
            .collect::<Vec<_>>();
        assert_eq!(intents.len(), 3);
        assert_eq!(started.len(), 3);
        assert_eq!(results.len(), 3);
        let call_ids = calls.keys().cloned().collect::<BTreeSet<_>>();
        for (label, facts) in [("intent", &intents), ("started", &started), ("result", &results)] {
            let observed = facts
                .iter()
                .map(|event| event["payload"]["call_id"].as_str().unwrap().to_owned())
                .collect::<BTreeSet<_>>();
            assert_eq!(observed, call_ids, "{label} evidence is incomplete");
        }
        for intent in &intents {
            assert_eq!(intent["payload"]["plan"]["risk"], "allow");
            assert!(
                KB_CANONICAL_TOOLS
                    .contains(&intent["payload"]["plan"]["name"].as_str().unwrap())
            );
        }
        for result in &results {
            assert_eq!(result["payload"]["status"], "completed");
            let envelope: Value = serde_json::from_str(
                result["payload"]["message"]["content"]
                    .as_str()
                    .expect("tool result message content"),
            )
            .unwrap();
            assert_eq!(envelope["status"], "completed");
        }
        let call_id_for = |canonical: &str| {
            calls
                .iter()
                .find(|(_, name)| name.as_str() == canonical)
                .map(|(id, _)| id.clone())
                .unwrap_or_else(|| panic!("missing call id for {canonical}"))
        };
        let result_for = |call_id: &str| {
            results
                .iter()
                .find(|event| event["payload"]["call_id"] == call_id)
                .copied()
                .unwrap_or_else(|| panic!("missing result for {call_id}"))
        };
        let envelope_for = |call_id: &str| -> Value {
            serde_json::from_str(
                result_for(call_id)["payload"]["message"]["content"]
                    .as_str()
                    .unwrap(),
            )
            .unwrap()
        };

        let search_envelope = envelope_for(&call_id_for("kb.search"));
        assert!(
            find_item(&search_envelope["result"], item_id).is_some(),
            "search evidence must name the seeded item"
        );
        let hits = search_envelope["result"]["hits"].as_array().unwrap();
        assert_eq!(hits.len(), 1);
        assert!(hits.len() <= 5, "kb_search honors the requested limit");
        assert!(
            serde_json::to_vec(&search_envelope["result"]).unwrap().len() <= 32 * 1024,
            "the search result is bounded"
        );
        let get_envelope = envelope_for(&call_id_for("kb.item.get"));
        let got_item = find_object(
            &get_envelope["result"],
            &|value| is_id(value, item_id) && value.get("revision").is_some(),
        )
        .expect("item evidence must contain the seeded item");
        assert_eq!(got_item["revision"], json!(revision));
        assert_eq!(got_item["body"], BODY);
        assert!(got_item.get("revisions").is_none());
        assert!(
            serde_json::to_vec(&get_envelope["result"]).unwrap().len() <= 32 * 1024,
            "kb.item.get result must stay within 32 KiB"
        );
        let proposal_envelope = envelope_for(&call_id_for("kb.proposal.create"));
        assert_eq!(proposal_envelope["result"]["status"], "pending_review");
        assert_eq!(proposal_envelope["result"]["target"], json!(item_id));
        assert_eq!(proposal_envelope["result"]["base"], json!(revision));
        assert_eq!(proposal_envelope["result"]["applied"], false);
        assert_eq!(proposal_envelope["effect"], "confirmed");
        let proposal_id = proposal_envelope["result"]["proposal_id"]
            .as_str()
            .unwrap()
            .to_owned();

        // Real RPC reads prove the review state and the untouched active item.
        let proposal = dispatch(
            core,
            owner,
            client,
            "kb.proposal.get",
            json!({"scope": "workspace", "proposal_id": proposal_id}),
        )
        .await
        .unwrap()["proposal"]
            .clone();
        assert_eq!(proposal["status"], "pending_review");
        assert_eq!(
            proposal["created_by"],
            json!(format!("model:session:{session}"))
        );
        assert_eq!(proposal["target_item_id"], json!(item_id));
        assert_eq!(proposal["base_revision"], json!(revision));
        assert_eq!(proposal["reason"], PROPOSAL_REASON);
        assert_eq!(
            proposal["operation_id"],
            json!(call_id_for("kb.proposal.create")),
            "the runtime call id is the proposal operation id"
        );
        let stored_candidate = proposal["candidate"].as_object().unwrap();
        let allowed = BTreeSet::from([
            "title",
            "body",
            "process",
            "structure",
            "relation_summary",
            "confidence",
        ]);
        assert!(
            stored_candidate
                .keys()
                .all(|key| allowed.contains(key.as_str()))
        );
        assert!(stored_candidate.get("evidence").is_none());
        assert!(stored_candidate.get("relations").is_none());
        let active = dispatch(
            core,
            owner,
            client,
            "kb.item.get",
            json!({"scope": "workspace", "id": item_id}),
        )
        .await
        .unwrap()["item"]
            .clone();
        assert_eq!(active["revision"], json!(revision));
        assert_eq!(active["body"], BODY);
        assert_eq!(active["title"], TITLE);

        let pending = dispatch(
            core,
            owner,
            client,
            "kb.proposal.list",
            json!({"scope": "workspace", "status": "pending_review"}),
        )
        .await
        .unwrap();
        assert_eq!(pending["total"], 1);
        let approvals = dispatch(
            core,
            owner,
            client,
            "approval.list",
            json!({"session_id": session}),
        )
        .await
        .unwrap();
        assert!(
            approvals["approvals"].as_array().unwrap().is_empty(),
            "KB tools never request approval"
        );

        // Export: content-integrity evidence for calls and results only. It is
        // deliberately not a KB backup and must not be presented as one.
        let export = dispatch(
            core,
            owner,
            client,
            "session.export",
            json!({
                "session_id": session,
                "operation_id": Uuid::new_v4(),
                "redaction": "full",
            }),
        )
        .await
        .unwrap();
        assert_eq!(export["temporary"], true);
        assert_eq!(export["not_full_backup"], true);
        assert_eq!(export["scope"], "session");
        assert_eq!(export["redacted"], false);
        let archive = export["archive"].clone();
        let mut bytes = Vec::new();
        let mut offset = 0u64;
        loop {
            let page = dispatch(
                core,
                owner,
                client,
                "session.asset",
                json!({
                    "session_id": session,
                    "export_id": export["export_id"],
                    "reference": archive,
                    "offset": offset,
                    "limit": 49_152,
                }),
            )
            .await
            .unwrap();
            bytes.extend(
                base64::engine::general_purpose::STANDARD
                    .decode(page["data_base64"].as_str().unwrap())
                    .unwrap(),
            );
            offset = page["next_offset"].as_u64().unwrap();
            if page["eof"] == true {
                break;
            }
        }
        assert_eq!(bytes.len() as u64, archive["bytes"].as_u64().unwrap());
        let report = verify_bundle(&bytes).unwrap();
        assert_eq!(report["verified"], true);
        assert_eq!(report["execution_authority"], false);
        assert_eq!(report["redacted"], false);
        assert_eq!(report["not_full_backup"], true);
        assert_eq!(report["content_integrity_only"], true);
        assert_eq!(report["replay"]["replayable"], true);
        assert_eq!(report["replay"]["network_called"], false);
        assert_eq!(report["replay"]["tools_called"], false);
        assert_eq!(
            report["replay"]["requests"].as_array().unwrap().len(),
            4,
            "all four frozen main requests must replay"
        );
        assert!(
            report["replay"]["requests"]
                .as_array()
                .unwrap()
                .iter()
                .all(|request| request["matches"] == true)
        );

        let exported = zip_entries(&bytes);
        assert!(
            !exported["state.json"].contains("kb_items"),
            "the bundle state is runtime state, not a KB database"
        );
        assert!(
            !exported["state.json"].contains("kb_change_proposals"),
            "the bundle state must not claim to reconstruct proposals"
        );
        let exported_events = exported["events.jsonl"]
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(
            export["event_count"].as_u64().unwrap() as usize,
            exported_events.len(),
            "the exported journal is the complete frozen history"
        );
        assert_eq!(
            exported_events
                .iter()
                .filter(|event| event["type"] == "tool.intent")
                .count(),
            3
        );
        assert_eq!(
            exported_events
                .iter()
                .filter(|event| event["type"] == "tool.started")
                .count(),
            3
        );
        let exported_results = exported_events
            .iter()
            .filter(|event| event["type"] == "tool.result")
            .collect::<Vec<_>>();
        assert_eq!(exported_results.len(), 3);
        let exported_tool_text = serde_json::to_string(&exported_results).unwrap();
        assert!(exported_tool_text.contains(&item_id.to_string()));
        assert!(exported_tool_text.contains(&proposal_id));
        assert!(exported_tool_text.contains("pending_review"));
        for snapshot in exported_events
            .iter()
            .filter(|event| event["type"] == "request.snapshot")
        {
            for (wire_name, canonical) in [
                ("kb_search", "kb.search"),
                ("kb_item_get", "kb.item.get"),
                ("kb_proposal_create", "kb.proposal.create"),
            ] {
                assert_eq!(
                    snapshot["payload"]["tool_name_mapping"]
                        .get(wire_name)
                        .and_then(Value::as_str),
                    Some(canonical)
                );
            }
        }

        // Live replay also proves the frozen requests without tools/network and
        // without mutating KB state.
        let replay = dispatch(
            core,
            owner,
            client,
            "session.replay",
            json!({"session_id": session}),
        )
        .await
        .unwrap();
        assert_eq!(replay["network_called"], false);
        assert_eq!(replay["tools_called"], false);
        assert_eq!(replay["replayable"], true);
        assert_eq!(replay["requests"].as_array().unwrap().len(), 4);
        assert!(
            replay["requests"]
                .as_array()
                .unwrap()
                .iter()
                .all(|request| request["matches"] == true)
        );
        assert_eq!(mock.count(), 4, "export and replay never contact the provider");

        let after_export = dispatch(
            core,
            owner,
            client,
            "kb.item.get",
            json!({"scope": "workspace", "id": item_id}),
        )
        .await
        .unwrap()["item"]
            .clone();
        assert_eq!(after_export["revision"], json!(revision));
        assert_eq!(after_export["body"], BODY);
        let after_proposal = dispatch(
            core,
            owner,
            client,
            "kb.proposal.get",
            json!({"scope": "workspace", "proposal_id": proposal_id}),
        )
        .await
        .unwrap()["proposal"]
            .clone();
        assert_eq!(after_proposal["status"], "pending_review");
        let after_pending = dispatch(
            core,
            owner,
            client,
            "kb.proposal.list",
            json!({"scope": "workspace", "status": "pending_review"}),
        )
        .await
        .unwrap();
        assert_eq!(after_pending["total"], 1);

        core.shutdown();
        core.drain_runtime(Duration::from_secs(2)).await;
    })
    .await
    .expect("kb tools vertical slice deadline");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn kb_installed_after_runtime_is_visible_to_the_next_model_request() {
    tokio::time::timeout(Duration::from_secs(20), async {
        let mock = Mock::registry_only().await;
        let fixture = fixture_with_order(&mock, false).await;
        let core = &fixture.core;
        let owner = fixture.owner;
        let client = fixture.client;
        let session = dispatch(
            core,
            owner,
            client,
            "session.create",
            json!({"operation_id": Uuid::new_v4(), "title": "runtime before kb"}),
        )
        .await
        .unwrap()["id"]
            .as_str()
            .unwrap()
            .parse::<Uuid>()
            .unwrap();
        dispatch(
            core,
            owner,
            client,
            "session.submit",
            json!({
                "session_id": session,
                "operation_id": Uuid::new_v4(),
                "text": "Confirm the currently visible tool registry.",
            }),
        )
        .await
        .unwrap();
        let state = wait_terminal(core, owner, client, session).await;
        assert_eq!(state["runs"][0]["status"], "completed");
        assert_eq!(mock.count(), 1);
        assert_main_registry(&mock.requests()[0]);
        let snapshots = all_events(core, owner, client, session)
            .await
            .into_iter()
            .filter(|event| event["type"] == "request.snapshot")
            .collect::<Vec<_>>();
        assert_eq!(snapshots.len(), 1);
        for (wire_name, canonical) in KB_WIRE_TOOLS.into_iter().zip(KB_CANONICAL_TOOLS) {
            assert_eq!(
                snapshots[0]["payload"]["tool_name_mapping"][wire_name],
                canonical
            );
        }
        core.shutdown();
        core.drain_runtime(Duration::from_secs(2)).await;
    })
    .await
    .expect("runtime-before-KB installation deadline");
}

/// Reads the two bundle entries this test verifies. Export evidence is only the
/// session journal and runtime state; there is no KB database or proposal table
/// in a session bundle.
fn zip_entries(bytes: &[u8]) -> BTreeMap<String, String> {
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(bytes)).unwrap();
    let mut entries = BTreeMap::new();
    for name in ["state.json", "events.jsonl"] {
        let mut file = archive.by_name(name).unwrap();
        let mut text = String::new();
        file.read_to_string(&mut text).unwrap();
        entries.insert(name.to_owned(), text);
    }
    entries
}

async fn submit_reuse_session(
    core: &Core,
    owner: Uuid,
    client: Uuid,
    title: &str,
    prompt: &str,
) -> Uuid {
    let session = dispatch(
        core,
        owner,
        client,
        "session.create",
        json!({"operation_id":Uuid::new_v4(),"title":title}),
    )
    .await
    .unwrap()["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    dispatch(
        core,
        owner,
        client,
        "session.submit",
        json!({"session_id":session,"operation_id":Uuid::new_v4(),"text":prompt}),
    )
    .await
    .unwrap();
    session
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn kb_two_level_reuse_and_offline_backup_restore() {
    tokio::time::timeout(Duration::from_secs(60), async {
        let mock = Mock::reuse().await;
        let fixture = fixture(&mock).await;
        let core = &fixture.core;
        let owner = fixture.owner;
        let client = fixture.client;
        let category = dispatch(core, owner, client, "kb.category.create", json!({"scope":"workspace","name":"Verified operations"})).await.unwrap()["category"]["id"].as_str().unwrap().parse::<Uuid>().unwrap();
        let created = dispatch(core, owner, client, "kb.item.create", json!({
            "scope":"workspace","category_id":category,"title":"Deployment retry",
            "body":RETRY_V1,"process":"initial unverified retry","structure":"single attempt",
            "relation_summary":"initial retry needs verification","status":"active"
        })).await.unwrap();
        let item_id = created["item"]["id"].as_str().unwrap().parse::<Uuid>().unwrap();
        let initial_revision = created["item"]["revision"].as_u64().unwrap();
        let title = "Deployment retry".to_owned();
        mock.expect(Expected { id:item_id, revision:initial_revision, title:title.clone(), body:RETRY_V1.into() });

        let first = submit_reuse_session(core, owner, client, "form a reviewed retry fact", "Review the current retry item and propose the verified procedure").await;
        let state = wait_terminal(core, owner, client, first).await;
        assert_eq!(state["runs"][0]["status"], "completed");
        assert_eq!(mock.count(), 4);
        let proposals = dispatch(core, owner, client, "kb.proposal.list", json!({"scope":"workspace","status":"pending_review"})).await.unwrap();
        assert_eq!(proposals["total"], 1);
        let proposal_id = proposals["proposals"][0]["id"].as_str().unwrap().parse::<Uuid>().unwrap();
        let proposal_revision = proposals["proposals"][0]["revision"].as_u64().unwrap();
        assert!(proposals["proposals"][0].to_string().contains(&first.to_string()));
        let before_review = dispatch(core, owner, client, "kb.item.get", json!({"scope":"workspace","id":item_id})).await.unwrap();
        assert_eq!(before_review["item"]["body"], RETRY_V1);
        let approved = dispatch(core, owner, client, "kb.proposal.approve", json!({"scope":"workspace","proposal_id":proposal_id,"expected_revision":proposal_revision})).await.unwrap();
        assert_eq!(approved["item"]["body"], RETRY_V2);
        let approved_revision = approved["item"]["revision"].as_u64().unwrap();
        let repeated = dispatch(core, owner, client, "kb.proposal.approve", json!({"scope":"workspace","proposal_id":proposal_id,"expected_revision":proposal_revision})).await.unwrap();
        assert_eq!(repeated["item"]["revision"], approved_revision);

        mock.expect(Expected { id:item_id, revision:approved_revision, title:title.clone(), body:RETRY_V2.into() });
        let second = submit_reuse_session(core, owner, client, "reuse the approved retry fact", "Find the approved retry procedure and cite its current item id and revision").await;
        assert_eq!(wait_terminal(core, owner, client, second).await["runs"][0]["status"], "completed");
        assert_eq!(mock.count(), 7);

        let rejected_created = dispatch(core, owner, client, "kb.proposal.create", json!({
            "scope":"workspace","target_item_id":item_id,"base_revision":approved_revision,
            "candidate":{"title":title,"body":"Retry one hundred times without a cap."},"reason":"Intentionally rejected unsafe operation"
        })).await.unwrap();
        let rejected_id = rejected_created["proposal"]["id"].as_str().unwrap().parse::<Uuid>().unwrap();
        let rejected_revision = rejected_created["proposal"]["revision"].as_u64().unwrap();
        dispatch(core, owner, client, "kb.proposal.reject", json!({"scope":"workspace","proposal_id":rejected_id,"expected_revision":rejected_revision,"reason":"unsafe retry storm"})).await.unwrap();
        let after_reject = dispatch(core, owner, client, "kb.item.get", json!({"scope":"workspace","id":item_id})).await.unwrap();
        assert_eq!(after_reject["item"]["body"], RETRY_V2);

        let corrected_created = dispatch(core, owner, client, "kb.proposal.create", json!({
            "scope":"workspace","target_item_id":item_id,"base_revision":approved_revision,
            "candidate":{"title":title,"body":RETRY_V3},"reason":"A later verified production constraint reduced the retry count"
        })).await.unwrap();
        let corrected_id = corrected_created["proposal"]["id"].as_str().unwrap().parse::<Uuid>().unwrap();
        let corrected_revision = corrected_created["proposal"]["revision"].as_u64().unwrap();
        let corrected = dispatch(core, owner, client, "kb.proposal.approve", json!({"scope":"workspace","proposal_id":corrected_id,"expected_revision":corrected_revision})).await.unwrap();
        assert_eq!(corrected["item"]["body"], RETRY_V3);
        let corrected_item_revision = corrected["item"]["revision"].as_u64().unwrap();
        mock.expect(Expected { id:item_id, revision:corrected_item_revision, title:title.clone(), body:RETRY_V3.into() });
        let third = submit_reuse_session(core, owner, client, "use the corrected retry fact", "Use the current corrected retry item, not its older revision").await;
        assert_eq!(wait_terminal(core, owner, client, third).await["runs"][0]["status"], "completed");
        assert_eq!(mock.count(), 10);

        let disabled = dispatch(core, owner, client, "kb.item.update", json!({
            "scope":"workspace","id":item_id,"expected_revision":corrected_item_revision,"status":"draft"
        })).await.unwrap();
        assert_eq!(disabled["item"]["status"], "draft");
        mock.expect(Expected { id:item_id, revision:disabled["item"]["revision"].as_u64().unwrap(), title:title.clone(), body:RETRY_V3.into() });
        let fourth = submit_reuse_session(core, owner, client, "do not reuse a disabled retry fact", "Check whether the former retry procedure remains active").await;
        assert_eq!(wait_terminal(core, owner, client, fourth).await["runs"][0]["status"], "completed");
        assert_eq!(mock.count(), 12);
        let all_proposals = dispatch(core, owner, client, "kb.proposal.list", json!({"scope":"workspace","limit":50})).await.unwrap();
        assert_eq!(all_proposals["total"], 3, "model and review operations must not create duplicates");

        let write = dispatch(core, owner, client, "grant.grant", json!({"scopes":["write"]})).await.unwrap();
        let write_id = write["grants"][0]["grant_id"].as_str().unwrap().parse::<Uuid>().unwrap();
        let global_category = dispatch(core, owner, client, "kb.category.create", json!({"scope":"global","name":"Shared verified operations"})).await.unwrap()["category"]["id"].as_str().unwrap().parse::<Uuid>().unwrap();
        let global_created = dispatch(core, owner, client, "kb.proposal.create", json!({
            "scope":"global","candidate":{"title":"Shared retry","body":"Use the shared reviewed retry procedure.","process":"Review then apply","structure":"Scoped operation","relation_summary":"Shared retry evidence","category_id":global_category},"reason":"global reviewed fact"
        })).await.unwrap();
        let global_id = global_created["proposal"]["id"].as_str().unwrap().parse::<Uuid>().unwrap();
        let global_revision = global_created["proposal"]["revision"].as_u64().unwrap();
        let global_item = dispatch(core, owner, client, "kb.proposal.approve", json!({"scope":"global","proposal_id":global_id,"expected_revision":global_revision})).await.unwrap();
        let global_item_id = global_item["item"]["id"].as_str().unwrap().parse::<Uuid>().unwrap();
        dispatch(core, owner, client, "grant.revoke", json!({"grant_id":write_id})).await.unwrap();
        let write_denied = dispatch(core, owner, client, "kb.category.create", json!({"scope":"global","name":"Write must stay revoked"})).await.unwrap_err();
        assert_eq!(write_denied.data.as_ref().unwrap()["code"], "kb_grant_denied");
        let global_denied = dispatch(core, owner, client, "kb.search", json!({"scope":"global","query":"shared reviewed retry","limit":5})).await.unwrap_err();
        assert_eq!(global_denied.data.as_ref().unwrap()["code"], "kb_grant_denied");
        let read = dispatch(core, owner, client, "grant.grant", json!({"scopes":["read"]})).await.unwrap();
        let read_id = read["grants"][0]["grant_id"].as_str().unwrap().parse::<Uuid>().unwrap();
        let global_hits = dispatch(core, owner, client, "kb.search", json!({"scope":"global","query":"shared reviewed retry","limit":5})).await.unwrap();
        assert!(find_item(&global_hits, global_item_id).is_some());
        let global_get = dispatch(core, owner, client, "kb.item.get", json!({"scope":"global","id":global_item_id})).await.unwrap();
        assert_eq!(global_get["item"]["body"], "Use the shared reviewed retry procedure.");
        dispatch(core, owner, client, "grant.revoke", json!({"grant_id":read_id})).await.unwrap();
        for (method, params) in [
            ("kb.search", json!({"scope":"global","query":"shared reviewed retry","limit":5})),
            ("kb.item.get", json!({"scope":"global","id":global_item_id})),
        ] {
            let denied = dispatch(core, owner, client, method, params).await.unwrap_err();
            assert_eq!(denied.data.as_ref().unwrap()["code"], "kb_grant_denied");
        }

        for request in mock.requests() {
            if let Some(calls) = request["tool_calls"].as_array() {
                for call in calls {
                    assert!(call["function"]["name"].as_str().unwrap_or_default().starts_with("kb_"));
                }
            }
        }
        core.shutdown();
        core.drain_runtime(Duration::from_secs(2)).await;

        let Fixture { core: original_core, _temp: temp, .. } = fixture;
        drop(original_core);
        let data = temp.path().join("data");
        let backup = temp.path().join("backup");
        let restored = temp.path().join("restored");
        for arguments in [
            vec!["backup", "--data-dir", data.to_str().unwrap(), "--output", backup.to_str().unwrap()],
            vec!["restore", "--backup", backup.to_str().unwrap(), "--output", restored.to_str().unwrap()],
        ] {
            let output = std::process::Command::new("python3")
                .arg("-B")
                .arg("scripts/offline_backup.py")
                .args(arguments)
                .current_dir(env!("CARGO_MANIFEST_DIR"))
                .output()
                .unwrap();
            assert!(output.status.success(), "offline backup command failed: {output:?}");
        }
        let recovered = progressive_agent::core::Core::new(
            progressive_agent::storage::Storage::open(&restored, &temp.path().join("workspace")).unwrap(),
            4,
        );
        recovered.configure_kb(
            temp.path().join("workspace"),
            progressive_agent::kb::KbLimits::default(),
            vec![restored.clone()],
        ).unwrap();
        recovered.initialized();
        let recovered_instance = Uuid::new_v4();
        let recovered_client = recovered.handle(recovered_instance, "client.open", json!({"key":"recovered-kb"})).await.unwrap()["client_ref"].as_str().unwrap().parse::<Uuid>().unwrap();
        let recovered_item = dispatch(&recovered, recovered_instance, recovered_client, "kb.item.get", json!({"scope":"workspace","id":item_id})).await.unwrap();
        assert_eq!(recovered_item["item"]["status"], "draft");
        assert_eq!(recovered_item["item"]["body"], RETRY_V3);
        let recovered_hits = dispatch(&recovered, recovered_instance, recovered_client, "kb.search", json!({"scope":"workspace","query":REUSE_QUERY,"limit":5})).await.unwrap();
        assert!(find_item(&recovered_hits, item_id).is_none());
        let recovered_proposals = dispatch(&recovered, recovered_instance, recovered_client, "kb.proposal.list", json!({"scope":"workspace","limit":50})).await.unwrap();
        assert_eq!(recovered_proposals["total"], 3);
        let recovered_global = dispatch(&recovered, recovered_instance, recovered_client, "kb.item.get", json!({"scope":"global","id":global_item_id})).await.unwrap_err();
        assert_eq!(recovered_global.data.as_ref().unwrap()["code"], "kb_grant_denied");
        let recovered_write = dispatch(&recovered, recovered_instance, recovered_client, "kb.category.create", json!({"scope":"global","name":"Recovered write must stay denied"})).await.unwrap_err();
        assert_eq!(recovered_write.data.as_ref().unwrap()["code"], "kb_grant_denied");
        recovered.shutdown();
        recovered.drain_runtime(Duration::from_secs(2)).await;
    }).await.expect("two-level KB reuse deadline");
}
