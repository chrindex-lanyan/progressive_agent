use super::*;
#[cfg(all(target_os = "linux", not(target_env = "uclibc")))]
#[path = "../tools/bash_sandbox_core.rs"]
mod bash_sandbox_core_tests;
#[path = "job_notifications.rs"]
mod job_notification_tests;

use crate::providers::chat::Profile;
use crate::tools::ToolSettings;
use axum::{Json, Router, extract::State, response::IntoResponse, routing::post};
use std::collections::VecDeque;

async fn record_artifact_call(f: &Fixture, run: Uuid, step: &Step, slot: &CallSlot) -> Uuid {
    let snapshot = f
        .runtime
        .snapshot(f.session, run, step, "main", Vec::new(), None)
        .await
        .unwrap();
    record_call_for_snapshot(f, run, step, snapshot.0, slot).await;
    snapshot.0
}

async fn record_call_for_snapshot(
    f: &Fixture,
    run: Uuid,
    step: &Step,
    snapshot: Uuid,
    slot: &CallSlot,
) {
    record_batch_for_snapshot(f, run, step, snapshot, std::slice::from_ref(slot)).await;
}

async fn record_batch_for_snapshot(
    f: &Fixture,
    run: Uuid,
    step: &Step,
    snapshot: Uuid,
    slots: &[CallSlot],
) {
    let calls: Vec<_> = slots
        .iter()
        .map(|slot| {
            json!({
                "id":slot.provider_tool_id,"type":"function",
                "function":{"name":slot.provider_tool_name,"arguments":slot.raw_arguments},
            })
        })
        .collect();
    f.runtime
        .append(
            f.session,
            "model.response",
            json!({"run_id":run,"step_id":step.id,"purpose":"main",
        "snapshot_event_id":snapshot,"call_slots":slots,
        "message":{"role":"assistant","content":null,"tool_calls":calls}}),
        )
        .await
        .unwrap();
}

fn result(events: &[JournalEvent], call: Uuid) -> Value {
    let event = events
        .iter()
        .find(|e| e.kind == "tool.result" && e.payload["call_id"] == json!(call))
        .unwrap();
    serde_json::from_str(event.payload["message"]["content"].as_str().unwrap()).unwrap()
}

mod blackboard;
#[path = "budget.rs"]
mod budget_tests;
#[path = "context_policy.rs"]
mod context_policy_tests;
mod context_scenario_review;
mod deepseek_compat;
#[path = "images.rs"]
pub(super) mod image_tests;
mod l2_fallback;
#[path = "m3_combination.rs"]
mod m3_combination_tests;
mod manual_checkpoint;
mod manual_compaction;
mod manual_l1;
mod manual_segments;
#[path = "questions.rs"]
mod question_tests;
#[path = "recall.rs"]
mod recall_tests;
mod session_scenarios;
#[path = "state_window.rs"]
mod state_window_tests;
mod subscription_v2;
mod team_wake;
#[path = "title_tools.rs"]
mod title_tool_tests;
mod tool_delivery;
mod tool_feedback;
pub(super) mod tool_labels;
mod tool_recovery;
mod wire_help;

// The estimator charges script-weighted tokens for request JSON bytes. This test-only
// allowance covers the two H-06 schemas and their composed guidance without
// changing the large-history boundary or any negative-budget fixture.
const H06_TOOL_SCHEMA_BUDGET_DELTA: usize = 4096;
// H-05 adds command-compatible job start/read schemas (including concise one-shot
// escalation params on Linux). Keep tight headroom without hiding accidental growth.
const H05_TOOL_SCHEMA_BUDGET_DELTA: usize = 6656;
// H-10 adds one structured-question schema to the main registry and generic help.
const H10_TOOL_SCHEMA_BUDGET_DELTA: usize = 2304;
const R01_TOOL_SCHEMA_BUDGET_DELTA: usize = 4096;
// Goal schemas and visible examples, including the full definitions returned by generic help.
#[allow(dead_code)]
const GOAL_TOOL_SCHEMA_BUDGET_DELTA: usize = 6144;
// Extra main request headroom for the per-tool user-facing description field.
pub(super) const DESCRIPTION_TOOL_SCHEMA_BUDGET_DELTA: usize = 4096;
// Keep the help round-trip fixture's cap separate from schema byte budgets.
const HELP_LOOP_BUDGET_TOKENS: usize = 65536;
// Compaction thresholds cover the main request only, not a repeated help result.
pub(super) const R01_MAIN_SCHEMA_BUDGET_DELTA: usize = 1884;
pub(super) const R02_MAIN_SCHEMA_BUDGET_DELTA: usize = 3064;

// Preserve the original raw-vs-L2 boundary when JOB adds read-only diagnostics
// and completion guidance. Charge the measured main-request byte delta only;
// production admission and summary limits are not relaxed.
fn job_notice_main_schema_budget_delta() -> usize {
    let temp = tempfile::tempdir().unwrap();
    let host = crate::tools::ToolHost::new(temp.path(), ToolSettings::default()).unwrap();
    let current = wire_definitions(host.definitions());
    let mut previous = host.definitions();
    for definition in &mut previous {
        match definition["function"]["name"].as_str() {
            Some("job.start") => {
                definition["function"]["description"] = json!(
                    "Start a background job using command.execute policy and execution timeout. Returns a job ID for job.read; acceptance is not command completion. Track that ID instead of starting the same work again. No PTY or stdin."
                );
            }
            Some("job.read") => {
                definition["function"]["description"] = json!(
                    "Read this session job state and incremental logs. Wait or cancel affects only this read."
                );
                definition["function"]["parameters"]["properties"]
                    .as_object_mut()
                    .unwrap()
                    .remove("inspect_process");
            }
            _ => {}
        }
    }
    let previous = wire_definitions(previous);
    let environment = host.context_info();
    let current_prompt =
        prompts::compose_system(prompts::DEFAULT_SYSTEM_PROMPT, &environment, &current);
    let previous_prompt =
        prompts::compose_system(prompts::DEFAULT_SYSTEM_PROMPT, &environment, &previous);
    let delta = serde_json::to_vec(&current).unwrap().len()
        - serde_json::to_vec(&previous).unwrap().len()
        + serde_json::to_vec(&current_prompt).unwrap().len()
        - serde_json::to_vec(&previous_prompt).unwrap().len();
    assert!(
        (1..=1024).contains(&delta),
        "unexpected JOB main request growth: {delta}"
    );
    delta
}

#[test]
fn h06_schema_budget_allowance_covers_serialized_tools_and_prompt() {
    let temp = tempfile::tempdir().unwrap();
    let host = crate::tools::ToolHost::new(temp.path(), ToolSettings::default()).unwrap();
    let current = wire_definitions(host.definitions());
    let previous = wire_definitions(
        host.definitions()
            .into_iter()
            .filter(|definition| {
                !matches!(
                    definition["function"]["name"].as_str(),
                    Some("file.glob" | "file.search")
                )
            })
            .collect(),
    );
    let environment = host.context_info();
    let current_prompt =
        prompts::compose_system(prompts::DEFAULT_SYSTEM_PROMPT, &environment, &current);
    let previous_prompt =
        prompts::compose_system(prompts::DEFAULT_SYSTEM_PROMPT, &environment, &previous);
    let tools_delta =
        serde_json::to_vec(&current).unwrap().len() - serde_json::to_vec(&previous).unwrap().len();
    let prompt_delta = serde_json::to_vec(&current_prompt).unwrap().len()
        - serde_json::to_vec(&previous_prompt).unwrap().len();
    let actual_delta = tools_delta + prompt_delta + 2;
    assert!(actual_delta > 0);
    assert!(
        actual_delta <= H06_TOOL_SCHEMA_BUDGET_DELTA,
        "H-06 request delta {actual_delta} exceeds test allowance {H06_TOOL_SCHEMA_BUDGET_DELTA}"
    );
}

#[test]
fn h05_schema_budget_allowance_covers_serialized_tools_prompt_and_help() {
    use tool_description::Version;

    // PATH discovery would make the executor enum and its escaped copy
    // depend on the test machine. Use a fixed Linux registry for both sides.
    let mut settings = ToolSettings::default();
    for name in ["bash", "sh", "python3", "zsh", "pwsh"] {
        settings.executors.insert(
            name.into(),
            crate::tools::ExecutorSpec {
                program: format!("/usr/bin/{name}").into(),
                env_allowlist: Vec::new(),
            },
        );
    }
    let registry = crate::tools::definitions_for(&settings);
    let mut without_jobs = Vec::new();
    let mut names = Vec::new();
    for tool in &registry {
        let name = tool["function"]["name"].as_str().unwrap();
        if !matches!(name, "job.start" | "job.read") {
            without_jobs.push(tool.clone());
            names.push(name);
        }
    }
    restrict_help_names(&mut without_jobs, &names);

    for version in [Version::RequiredV1, Version::OptionalV2] {
        let layout = turn::PrefixLayout::for_version(version);
        let measure = |base: &[Value], named: Value| {
            let tools = layout.wire_tools(base.to_vec());
            let system = layout.compose(prompts::DEFAULT_SYSTEM_PROMPT, &json!({}), &tools);
            let mapping = RuntimeService::tool_name_mapping(&tools);
            let help_bytes = |args: Value| {
                let help =
                    plan_tools::select_frozen_help(tools.clone(), &mapping, &args, base).unwrap();
                // The tool result is JSON encoded inside the message content string.
                serde_json::to_vec(&help.outcome.result.to_string())
                    .unwrap()
                    .len()
            };
            let main = serde_json::to_vec(
                &json!({"tools":tools,"messages":[{"role":"system","content":system}]}),
            )
            .unwrap()
            .len();
            (main, help_bytes(json!({})), help_bytes(named))
        };
        let (base, index_base, named_base) =
            measure(&without_jobs, json!({"names":["command_execute"]}));
        let (main, index, named) = measure(
            &registry,
            json!({"names":["command_execute","job_start","job_read"]}),
        );
        let main_delta = main - base;
        for (path, extra) in [
            ("main", 0),
            ("index", index - index_base),
            ("named", named - named_base),
        ] {
            let delta = main_delta + extra;
            assert!(
                (1..=H05_TOOL_SCHEMA_BUDGET_DELTA).contains(&delta),
                "H-05 {version:?} {path}: {main_delta} main + {extra} help = {delta} bytes, budget {H05_TOOL_SCHEMA_BUDGET_DELTA}"
            );
        }
    }
}

#[test]
fn schema_aligned_examples_use_required_wire_arguments() {
    let temp = tempfile::tempdir().unwrap();
    let host = crate::tools::ToolHost::new(temp.path(), ToolSettings::default()).unwrap();
    let registry = host.definitions();
    let tools = wire_definitions(registry.clone());
    let system = prompts::compose_system("Example test", &json!({}), &tools);
    let mut tool = None;
    let mut checked = Vec::new();
    for line in system.lines() {
        if let Some(name) = line.strip_prefix("- ") {
            tool = tools.iter().find(|tool| tool["function"]["name"] == name);
            continue;
        }
        let Some(tool) = tool else { continue };
        let name = tool["function"]["name"].as_str().unwrap();
        let parameters = &tool["function"]["parameters"];
        let mut remaining = line;
        while let Some(start) = remaining.find('{') {
            let mut decoder =
                serde_json::Deserializer::from_str(&remaining[start..]).into_iter::<Value>();
            let args = decoder.next().unwrap().unwrap();
            let raw = &remaining[start..start + decoder.byte_offset()];
            assert!(tool_description::split(raw).1.is_some(), "{name}: {raw}");
            for key in parameters["required"].as_array().unwrap() {
                assert!(args.get(key.as_str().unwrap()).is_some(), "{name}: {raw}");
            }
            for key in args.as_object().unwrap().keys() {
                assert!(parameters["properties"].get(key).is_some(), "{name}: {raw}");
            }
            checked.push(name);
            remaining = &remaining[start + decoder.byte_offset()..];
        }
    }
    assert_eq!(checked.iter().filter(|name| **name == "help").count(), 2);
    for name in ["file_read", "file_write", "file_list"] {
        assert!(checked.contains(&name), "missing example for {name}");
    }

    let legacy_tools = legacy_wire_definitions(registry);
    let legacy_schema_system = prompts::compose_system("Example test", &json!({}), &legacy_tools);
    assert!(legacy_schema_system.contains("Help usage: help with {} lists current definitions"));
    assert!(legacy_schema_system.contains(r#"file_read with {"path":"README.md""#));
}

type HeldMockReply = Arc<Mutex<Option<(usize, Arc<ModelAdmissionGate>)>>>;

#[derive(Clone)]
struct Mock {
    hold_reply: HeldMockReply,
    replies: Arc<Mutex<VecDeque<(u16, Value)>>>,
    requests: Arc<Mutex<Vec<Value>>>,
    delay: Arc<Mutex<Option<Duration>>>,
}
async fn mock_chat(State(mock): State<Mock>, Json(body): Json<Value>) -> axum::response::Response {
    let count = {
        let mut requests = mock.requests.lock().unwrap();
        requests.push(body.clone());
        requests.len()
    };
    let gate = mock.hold_reply.lock().unwrap().clone();
    if let Some((index, gate)) = gate
        && index == count
    {
        gate.entered.notify_one();
        gate.release.notified().await;
    }
    let delay = *mock.delay.lock().unwrap();
    if let Some(delay) = delay {
        tokio::time::sleep(delay).await;
    }
    let (status, message) = mock
        .replies
        .lock()
        .unwrap()
        .pop_front()
        .unwrap_or((200, json!({"role":"assistant","content":"done"})));
    if status != 200 {
        let status = axum::http::StatusCode::from_u16(status).unwrap();
        return if message.is_null() {
            (status, "mock error").into_response()
        } else {
            (status, Json(message)).into_response()
        };
    }
    if message.get("error").is_some() || message["type"] == "error" {
        let name = if message["type"] == "error" {
            "event: error\n"
        } else {
            ""
        };
        return (
            [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
            format!("{name}data: {message}\n\n"),
        )
            .into_response();
    }
    let mut delta = message;
    let custom_usage = delta
        .as_object_mut()
        .and_then(|object| object.remove("__mock_usage"));
    if delta["content"] == "__recall_test_dynamic_get__" {
        delta = recall_tests::dynamic_get(&body);
    }
    let finish = if let Some(calls) = delta.get_mut("tool_calls").and_then(Value::as_array_mut) {
        for (index, call) in calls.iter_mut().enumerate() {
            call["index"] = json!(index);
            let name = call["function"]["name"].as_str().unwrap_or_default();
            if call["id"] != "missing-description"
                && body["tools"].as_array().is_some_and(|tools| {
                    tools
                        .iter()
                        .any(|tool| tool_description::required_for(tool, core_tool_name(name)))
                })
                && let Some(raw) = call["function"]["arguments"].as_str()
                && let Ok(Value::Object(mut object)) = serde_json::from_str(raw)
                && !object.contains_key("description")
            {
                object.insert("description".into(), json!("Synthetic test tool purpose"));
                call["function"]["arguments"] = json!(Value::Object(object).to_string());
            }
        }
        "tool_calls"
    } else {
        "stop"
    };
    let usage = custom_usage
        .unwrap_or_else(|| json!({"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}));
    let event = json!({"id":"mock","model":"runtime-test","choices":[{"index":0,"delta":delta,"finish_reason":finish}],
        "usage":usage});
    (
        [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
        format!("data: {event}\n\ndata: [DONE]\n\n"),
    )
        .into_response()
}
struct Fixture {
    _temp: tempfile::TempDir,
    workspace: std::path::PathBuf,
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
async fn fixture(replies: Vec<(u16, Value)>, settings: RuntimeSettings) -> Fixture {
    fixture_profile(replies, settings, Profile::OpenAi).await
}
async fn fixture_profile(
    replies: Vec<(u16, Value)>,
    settings: RuntimeSettings,
    profile: Profile,
) -> Fixture {
    fixture_profile_seeded(replies, settings, profile, |_| ())
        .await
        .0
}
async fn fixture_profile_seeded<T: Send + 'static>(
    replies: Vec<(u16, Value)>,
    settings: RuntimeSettings,
    profile: Profile,
    seed: impl FnOnce(&std::path::Path) -> T + Send + 'static,
) -> (Fixture, T) {
    fixture_profile_seeded_with_output(replies, settings, profile, 128, None, seed).await
}

async fn fixture_profile_seeded_with_output<T: Send + 'static>(
    replies: Vec<(u16, Value)>,
    settings: RuntimeSettings,
    profile: Profile,
    output_tokens: u32,
    thinking: Option<bool>,
    seed: impl FnOnce(&std::path::Path) -> T + Send + 'static,
) -> (Fixture, T) {
    let mock = Mock {
        hold_reply: Arc::default(),
        replies: Arc::new(Mutex::new(replies.into())),
        requests: Arc::new(Mutex::new(Vec::new())),
        delay: Arc::new(Mutex::new(None)),
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let app = Router::new()
        .route("/chat/completions", post(mock_chat))
        .layer(axum::extract::DefaultBodyLimit::max(
            crate::compaction::MAX_MAIN_REQUEST_WIRE_BYTES as usize,
        ))
        .with_state(mock.clone());
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let (temp, workspace, store, tools, session, seeded) = tokio::task::spawn_blocking(move || {
        let temp = tempfile::tempdir().unwrap();
        let seeded = seed(temp.path());
        let workspace = temp.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let mut store = Storage::open(&temp.path().join("data"), &workspace).unwrap();
        let session = store
            .create_session(Uuid::new_v4(), "runtime test")
            .unwrap()
            .id;
        let tools = ToolHost::new(&workspace, ToolSettings::default()).unwrap();
        (
            temp,
            workspace,
            Arc::new(Mutex::new(store)),
            Arc::new(tools),
            session,
            seeded,
        )
    })
    .await
    .unwrap();
    let config = ProviderConfig {
        profile,
        base_url: format!("http://{address}"),
        model: "runtime-test".into(),
        max_output_tokens: output_tokens,
        max_output_tokens_declared: true,
        thinking,
        reasoning_effort: thinking.map(|_| "max".to_owned()),
        total_timeout_ms: 3000,
        idle_timeout_ms: 2000,
        ..ProviderConfig::default()
    };
    let client = Arc::new(ChatClient::new(config.clone(), "loopback-test-only".into()).unwrap());
    let (events, _) = broadcast::channel(256);
    let runtime = RuntimeService::new(store, tools, Some(client), Some(config), settings, events);
    runtime.recover().await.unwrap();
    (
        Fixture {
            _temp: temp,
            workspace,
            runtime,
            session,
            mock,
            server,
        },
        seeded,
    )
}
fn text(content: &str) -> (u16, Value) {
    (200, json!({"role":"assistant","content":content}))
}
fn calls(specs: &[(&str, &str, Value)]) -> (u16, Value) {
    (
        200,
        json!({"role":"assistant","content":null,"tool_calls":specs.iter().map(|(id,name,args)|
        json!({"id":id,"type":"function","function":{"name":wire_tool_name(name),"arguments":args.to_string()}})).collect::<Vec<_>>()}),
    )
}
#[tokio::test]
async fn model_tool_descriptions_are_required_persisted_and_presented_without_entering_the_plan() {
    let title = "查看测试工作区";
    let mut response = calls(&[
        (
            "good-description",
            "file.list",
            json!({"description":title,"limit":1}),
        ),
        ("missing-description", "file.list", json!({})),
        ("wrong-type", "file.list", json!({"description":2})),
        (
            "empty-description",
            "file.list",
            json!({"description":"  "}),
        ),
        (
            "long-description",
            "file.list",
            json!({"description":"界".repeat(81)}),
        ),
        ("numeric-overflow", "file.list", json!({})),
    ]);
    // JSON permits this number, but serde_json::Value cannot represent it.
    response.1["tool_calls"][5]["function"]["arguments"] = json!(r#"{"description":1e999}"#);
    let mut f = fixture(vec![response, text("done")], RuntimeSettings::default()).await;
    f.session = tool_labels::unmarked_session(&f.runtime, f.session).await;
    submit(&f).await;
    done(&f).await;
    let requests = f.mock.requests.lock().unwrap().clone();
    let tools = requests[0]["tools"].as_array().unwrap();
    assert!(!tools.is_empty());
    let clock = tools
        .iter()
        .find(|tool| tool["function"]["name"] == "get_system_time")
        .unwrap();
    assert!(!tool_description::has_current_schema(clock));
    assert!(
        tools
            .iter()
            .filter(|tool| tool["function"]["name"] != "get_system_time")
            .all(tool_description::has_current_schema)
    );
    let history = events(&f).await;
    let response = history
        .iter()
        .find(|event| event.kind == "model.response")
        .unwrap();
    let raw = &response.payload["call_slots"][0]["raw_arguments"];
    assert_eq!(
        raw,
        &json!(json!({"description":title,"limit":1}).to_string())
    );
    assert_eq!(
        response.payload["message"]["tool_calls"][0]["function"]["arguments"],
        *raw
    );
    let intents: Vec<_> = history
        .iter()
        .filter(|event| event.kind == "tool.intent")
        .collect();
    assert_eq!(intents.len(), 1);
    assert_eq!(intents[0].payload["plan"]["arguments"], json!({"limit":1}));
    let results: Vec<_> = history
        .iter()
        .filter(|event| event.kind == "tool.result")
        .collect();
    assert_eq!(results.len(), 6);
    assert_eq!(results[0].payload["status"], "completed");
    for rejected in &results[1..] {
        assert_eq!(rejected.payload["effect"], "none");
        assert_eq!(rejected.payload["format_error"], true);
        assert!(
            rejected
                .payload
                .to_string()
                .contains("invalid_tool_description")
        );
    }
    let transcript = f.runtime.transcript(f.session, 0, 128).await.unwrap();
    let record = transcript["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["type"] == "model.response")
        .unwrap();
    let displayed = &record["message"]["tool_calls"][0];
    assert_eq!(displayed["display_description"], title);
    assert_eq!(displayed["function"]["arguments"], "{\"limit\":1}");
    assert!(
        record["message"]["tool_calls"][1]
            .get("display_description")
            .is_none()
    );
}

#[tokio::test]
async fn successive_tool_labels_preserve_the_model_request_prefix() {
    let labels = ["检查工作区入口", "重新核对工作区入口"];
    let f = fixture(
        vec![
            calls(&[(
                "first",
                "file.list",
                json!({"description":labels[0], "limit":1}),
            )]),
            calls(&[(
                "second",
                "file.list",
                json!({"description":labels[1], "limit":1}),
            )]),
            text("done"),
        ],
        RuntimeSettings::default(),
    )
    .await;
    submit(&f).await;
    done(&f).await;

    let requests = f.mock.requests.lock().unwrap();
    assert_eq!(requests.len(), 3);
    for (i, pair) in requests.windows(2).enumerate() {
        assert_eq!(pair[0]["tools"], pair[1]["tools"]);
        let previous = pair[0]["messages"].as_array().unwrap();
        let next = pair[1]["messages"].as_array().unwrap();
        assert_eq!(&next[..previous.len()], previous);
        assert_eq!(next.len(), previous.len() + 2);
        let appended = &next[previous.len()..];
        assert_eq!(appended[0]["role"], "assistant");
        let historical_arguments: Value = serde_json::from_str(
            appended[0]["tool_calls"][0]["function"]["arguments"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(historical_arguments["description"], labels[i]);
        assert_eq!(appended[1]["role"], "tool");
    }
}

// Seed a real durable run and live owner without starting the background runner.
async fn admission_run(f: &Fixture) -> Uuid {
    let runtime = &f.runtime;
    let session = f.session;
    runtime.hydrate(session).await.unwrap();
    runtime.bind_session_model(session).await.unwrap();
    let run = Uuid::new_v4();
    runtime
        .db(move |store| store.create_run(session, run))
        .await
        .unwrap();
    runtime.ready.store(true, Ordering::SeqCst);
    runtime.lock().sessions.get_mut(&session).unwrap().owner = Some(Owner {
        _workspace: runtime.workspace_gate.execute().unwrap(),
        run,
        generation: runtime.generation,
        step: None,
        frozen_model: None,
        cancel: CancellationToken::new(),
        steps: 0,
        requests: 0,
        tools: 0,
        paused: false,
        permits: HashMap::new(),
        waiting: None,
        question_waiting: None,
        attempted_inputs: HashSet::new(),
        team_dispatches: Default::default(),
        successful_work_tools: 0,
        auto_continue_started_in_run: false,
        auto_continue_candidate: false,
    });
    run
}

async fn admission_owner(f: &Fixture) -> (Uuid, Step) {
    let run = admission_run(f).await;
    let step = f.runtime.begin_step(f.session, run).await.unwrap();
    (run, step)
}

#[tokio::test]
async fn offline_ssh_member_reports_a_workspace_failure_before_sending() {
    let mut f = fixture(vec![], RuntimeSettings::default()).await;
    let (backend, opening) = crate::workspace_backend::tests::pending_ssh_fixture(&f._temp);
    backend.apply_ssh_open_outcome(None);
    drop(opening);
    Arc::get_mut(&mut f.runtime).unwrap().backend = backend;
    let (_, step) = admission_owner(&f).await;
    let session = f.session;
    let member = f
        .runtime
        .db(move |store| store.create_member(session, "tester", None, ""))
        .await
        .unwrap();
    let failure = f
        .runtime
        .member_tool_loop_with_cancel(
            ActiveRunRegistry::new(),
            f.session,
            Uuid::new_v4(),
            &member,
            step.model,
            step.settings,
            vec![],
            step.instructions,
            CancellationToken::new(),
            None,
        )
        .await
        .err()
        .unwrap();
    assert_eq!(
        failure.error.data,
        Some(json!({"kind":"tool","code":"remote_disconnected"}))
    );
    assert!(f.mock.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn below_pressure_main_request_keeps_measured_history_for_snapshot() {
    let f = fixture(vec![], RuntimeSettings::default()).await;
    let (run, step) = admission_owner(&f).await;
    let mut measured = None;
    let mut manual = false;
    let plan = f
        .runtime
        .prepare_main_request(f.session, run, &step, &[], &mut manual, &mut measured)
        .await
        .unwrap();
    assert!(plan.is_none());
    let (body, encoded, _, _) = measured.unwrap().projected.unwrap();
    assert_eq!(encoded, serde_json::to_vec(&body).unwrap());
}

#[tokio::test]
async fn switching_to_a_protected_route_keeps_history_and_original_snapshot_ids() {
    let f = fixture(
        vec![text("first"), text("second")],
        RuntimeSettings::default(),
    )
    .await;
    for _ in 0..2 {
        submit(&f).await;
        done(&f).await;
    }
    let original = events(&f).await;
    let first = original
        .iter()
        .find(|e| e.kind == "request.snapshot")
        .unwrap();
    assert!(
        !first.payload["context_event_ids"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    let (run, mut step) = admission_owner(&f).await;
    let view = f
        .runtime
        .main_view(f.session, Some((run, &step)))
        .await
        .unwrap();
    step.model.config.profile = Profile::OpenAiResponses;
    step.model.config.reasoning_effort = Some("high".into());
    let protected = f
        .runtime
        .main_view(f.session, Some((run, &step)))
        .await
        .unwrap();
    assert_eq!(protected.messages, view.messages);
    // The legacy continuation lookup hands the verified history to the
    // storage worker. Planning still needs the exact same events afterwards.
    step.model.config.provider_v2 = None;
    let mut after = events(&f).await;
    let before_prefix = serde_json::to_vec(&after).unwrap();
    f.runtime
        .prepare_main_prefix(f.session, run, &step, &mut after)
        .await
        .unwrap();
    assert_eq!(serde_json::to_vec(&after).unwrap(), before_prefix);
    assert_eq!(
        after
            .iter()
            .find(|e| e.event_id == first.event_id)
            .unwrap()
            .payload,
        first.payload
    );
}

#[tokio::test]
async fn main_prefix_keeps_ssh_environment_and_tools_consistent_across_disconnect() {
    let mut f = fixture(vec![], RuntimeSettings::default()).await;
    let (backend, opening) = crate::workspace_backend::tests::pending_ssh_fixture(&f._temp);
    backend.apply_ssh_open_outcome(Some(vec!["fs".into()]));
    drop(opening);
    Arc::get_mut(&mut f.runtime).unwrap().backend = backend.clone();
    let (run, step) = admission_owner(&f).await;
    let mut history = events(&f).await;
    let prefix = f
        .runtime
        .prepare_main_prefix(f.session, run, &step, &mut history);
    tokio::pin!(prefix);
    {
        let _store = f.runtime.store.lock().unwrap();
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(std::future::Future::poll(prefix.as_mut(), &mut cx).is_pending());
        backend.apply_ssh_open_outcome(None);
    }
    let prefix = prefix.await.unwrap();
    assert_eq!(
        prefix.system.contains("\"supported\":true"),
        prefix
            .tools
            .iter()
            .any(|t| t["function"]["name"] == "file_read")
    );
}

#[tokio::test]
async fn initial_ssh_instruction_load_waits_for_open_and_can_be_cancelled() {
    let mut f = fixture(vec![], RuntimeSettings::default()).await;
    let (backend, opening) = crate::workspace_backend::tests::pending_ssh_fixture(&f._temp);
    Arc::get_mut(&mut f.runtime).unwrap().backend = backend;
    let run = admission_run(&f).await;
    let step = f.runtime.begin_step(f.session, run);
    tokio::pin!(step);
    assert!(
        tokio::time::timeout(Duration::from_millis(100), &mut step)
            .await
            .is_err()
    );
    f.runtime.token(f.session, run).unwrap().cancel();
    assert!(
        tokio::time::timeout(Duration::from_secs(1), step)
            .await
            .unwrap()
            .is_err()
    );
    assert!(f.mock.requests.lock().unwrap().is_empty());
    drop(opening);
}

#[tokio::test]
async fn main_prefix_waits_for_ssh_capabilities_and_can_be_cancelled() {
    for stop in [false, true] {
        let mut f = fixture(vec![], RuntimeSettings::default()).await;
        let (backend, opening) = crate::workspace_backend::tests::pending_ssh_fixture(&f._temp);
        // Model a reconnect starting *after* the step's instruction snapshot.
        backend.set_connection_state(crate::workspace_backend::RemoteConnectionState::Disconnected);
        Arc::get_mut(&mut f.runtime).unwrap().backend = backend.clone();
        let (run, step) = admission_owner(&f).await;
        backend.set_connection_state(crate::workspace_backend::RemoteConnectionState::Connecting);
        let mut history = events(&f).await;
        let prefix = f
            .runtime
            .prepare_main_prefix(f.session, run, &step, &mut history);
        tokio::pin!(prefix);
        assert!(futures_util::poll!(&mut prefix).is_pending());
        if stop {
            f.runtime.token(f.session, run).unwrap().cancel();
            assert!(
                tokio::time::timeout(Duration::from_secs(1), prefix)
                    .await
                    .unwrap()
                    .is_err()
            );
            assert!(f.mock.requests.lock().unwrap().is_empty());
        } else {
            backend.apply_ssh_open_outcome(Some(vec!["fs".into()]));
            drop(opening);
            let prefix = prefix.await.unwrap();
            assert!(
                prefix
                    .tools
                    .iter()
                    .any(|tool| tool["function"]["name"] == "file_read")
            );
            assert!(
                !prefix
                    .tools
                    .iter()
                    .any(|tool| tool["function"]["name"] == "command_execute")
            );
            assert!(prefix.system.contains("\"supported\":true"));
        }
    }
}

#[tokio::test]
async fn external_store_poison_revokes_existing_permit_at_real_tool_boundary() {
    for fail in [false, true] {
        for (name, args) in [
            ("file.read", json!({"path":"source.txt"})),
            (
                "file.write",
                json!({"path":"written.txt","content":"healthy","create_new":true}),
            ),
            (
                "command.execute",
                json!({"scripts":[{"executor":"sh","args":["-c","printf healthy > spawned.txt"]}]}),
            ),
        ] {
            let mut f = fixture(Vec::new(), RuntimeSettings::default()).await;
            let mut settings = crate::tools::ToolSettings::default();
            settings.executors.insert(
                "sh".into(),
                crate::tools::ExecutorSpec {
                    program: "/bin/sh".into(),
                    env_allowlist: Vec::new(),
                },
            );
            let tools = Arc::new(ToolHost::new(&f.workspace, settings).unwrap());
            let runtime = RuntimeService::new(
                f.runtime.store.clone(),
                tools,
                f.runtime.provider.clone(),
                f.runtime.provider_config.clone(),
                RuntimeSettings::default(),
                f.runtime.events.clone(),
            );
            runtime.recover().await.unwrap();
            f.runtime = runtime;
            let (run, step) = admission_owner(&f).await;
            let path = f.workspace.join("source.txt");
            let tools = f.runtime.tools.clone();
            let call_id = Uuid::new_v4();
            let prepared = tokio::task::spawn_blocking(move || {
                // A refused read must not reach even UTF-8 decoding.
                std::fs::write(
                    path,
                    if fail {
                        vec![255, 254]
                    } else {
                        b"healthy".to_vec()
                    },
                )
                .unwrap();
                tools.prepare(call_id, name, args).unwrap()
            })
            .await
            .unwrap();
            let hash = prepared.digest.clone();
            for kind in ["tool.intent", "tool.started"] {
                f.runtime
                    .append(
                        f.session,
                        kind,
                        json!({
                            "run_id":run,"step_id":step.id,"call_id":call_id,
                            "generation":f.runtime.generation,"plan_hash":hash
                        }),
                    )
                    .await
                    .unwrap();
            }
            f.runtime
                .lock()
                .sessions
                .get_mut(&f.session)
                .unwrap()
                .owner
                .as_mut()
                .unwrap()
                .permits
                .insert(call_id, hash.clone());
            let start = f
                .runtime
                .tool_start(f.session, run, step.id, call_id, hash, false);
            let outside_store = f.runtime.store.clone();
            let observed = Arc::new(AtomicBool::new(false));
            let observed_start = observed.clone();
            // Direct fault injection at the actual ToolHost StartFn boundary, not
            // an HTTP response or Runtime.db error. Holding Store also proves the
            // callback does not acquire its mutex under Root's file lock.
            let start = Box::new(move || {
                let store = outside_store.lock().unwrap();
                if fail {
                    store.poison_flag().store(true, Ordering::Release);
                }
                observed_start.store(true, Ordering::Release);
                let result = start();
                drop(store);
                result
            });
            let token = f.runtime.token(f.session, run).unwrap();
            let outcome = f
                .runtime
                .tools
                .execute(prepared, token.clone(), start)
                .await;
            assert!(observed.load(Ordering::Acquire));
            // No Runtime error handling/cancellation was needed to revoke admission.
            assert!(!f.runtime.poisoned.load(Ordering::Acquire));
            assert!(!token.is_cancelled());
            assert_eq!(f.runtime.store.lock().unwrap().is_poisoned(), fail);
            assert_eq!(f.runtime.available(), !fail);
            if fail {
                assert_eq!(outcome.result["code"], "runtime_unavailable");
                assert_eq!(outcome.effect, "none");
                assert!(outcome.artifacts.is_empty());
                assert!(!exists(f.workspace.join("written.txt")).await);
                assert!(!exists(f.workspace.join("spawned.txt")).await);
                assert!(f.runtime.current(f.session, run, step.id).is_err());
            } else {
                assert_eq!(outcome.status, "completed");
                assert!(f.runtime.current(f.session, run, step.id).is_ok());
                assert!(
                    !f.runtime.lock().sessions[&f.session]
                        .owner
                        .as_ref()
                        .unwrap()
                        .permits
                        .contains_key(&call_id)
                );
                if name == "file.write" {
                    assert!(exists(f.workspace.join("written.txt")).await);
                } else if name == "command.execute" {
                    assert!(exists(f.workspace.join("spawned.txt")).await);
                }
            }
            assert!(f.mock.requests.lock().unwrap().is_empty());
        }
    }
}

#[tokio::test]
async fn external_store_poison_after_durable_model_admission_sends_nothing() {
    for fail in [false, true] {
        let f = fixture(vec![text("healthy")], RuntimeSettings::default()).await;
        let gate = Arc::new(ModelAdmissionGate {
            entered: Notify::new(),
            release: Notify::new(),
        });
        *f.runtime.model_admission_gate.lock().unwrap() = Some(gate.clone());
        submit(&f).await;
        tokio::time::timeout(Duration::from_secs(5), gate.entered.notified())
            .await
            .unwrap();
        {
            let store = f.runtime.store.lock().unwrap();
            assert!(
                all_events(&store, f.session)
                    .unwrap()
                    .iter()
                    .any(|event| event.kind == "model.request.started")
            );
            assert!(Arc::ptr_eq(
                &store.poison_flag(),
                &f.runtime.storage_poisoned
            ));
            if fail {
                store.poison_flag().store(true, Ordering::Release);
            }
        }
        assert!(!f.runtime.poisoned.load(Ordering::Acquire));
        assert_eq!(f.runtime.available(), !fail);
        assert!(f.mock.requests.lock().unwrap().is_empty());
        gate.release.notify_one();
        f.runtime.drain(Duration::from_secs(5)).await;
        assert!(f.runtime.lock().sessions[&f.session].owner.is_none());
        assert_eq!(
            f.mock.requests.lock().unwrap().len(),
            if fail { 0 } else { 1 }
        );
        assert_eq!(f.runtime.configuration_status()["storage_poisoned"], fail);
    }
}

#[tokio::test]
async fn storage_failure_callback_cancels_owner_and_fences_all_store_consumers() {
    let f = fixture(Vec::new(), RuntimeSettings::default()).await;
    let (run, step) = admission_owner(&f).await;
    let token = f.runtime.token(f.session, run).unwrap();
    let guard = {
        let store = f.runtime.store.lock().unwrap();
        store.poison_flag()
    }; // Core/Export must release this guard before invoking the callback.
    assert!(Arc::ptr_eq(&guard, &f.runtime.storage_poisoned));
    assert!(f.runtime.current(f.session, run, step.id).is_ok());
    f.runtime.storage_failed();
    f.runtime.storage_failed(); // Repeated notifications remain fail-closed.
    assert!(token.is_cancelled());
    assert!(guard.load(Ordering::Acquire));
    assert!(f.runtime.poisoned.load(Ordering::Acquire));
    assert!(f.runtime.current(f.session, run, step.id).is_err());
    let mut store = f.runtime.store.lock().unwrap();
    assert_eq!(
        store
            .create_session(Uuid::new_v4(), "refused")
            .unwrap_err()
            .code,
        STORAGE_ERROR
    );
}

#[tokio::test]
async fn verification_completion_never_clears_external_storage_poison() {
    let f = fixture(Vec::new(), RuntimeSettings::default()).await;
    let (run, _) = admission_owner(&f).await;
    {
        let mut coord = f.runtime.lock();
        let state = coord.sessions.get_mut(&f.session).unwrap();
        assert_eq!(state.owner.as_ref().unwrap().run, run);
        state.owner = None;
        state.controls.needs_review = true;
        state.controls.user_stopped = true;
    }
    let guard = f.runtime.store.lock().unwrap().poison_flag();
    guard.store(true, Ordering::Release);
    assert!(
        f.runtime
            .finish_recorded_verifications(f.session)
            .await
            .is_err()
    );
    assert!(guard.load(Ordering::Acquire));
    assert!(f.runtime.lock().sessions[&f.session].controls.needs_review);
    assert!(!f.runtime.available());
}

async fn submit(f: &Fixture) {
    f.runtime.activate();
    f.runtime
        .submit(
            f.session,
            Uuid::new_v4(),
            "Please perform this bounded test".into(),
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
        !f.runtime.poisoned.load(Ordering::SeqCst),
        "runtime unexpectedly poisoned"
    );
}
async fn maybe_waiting(f: &Fixture, previous: Option<Uuid>, wait: Duration) -> Option<Uuid> {
    let mut events = f.runtime.events.subscribe();
    tokio::time::timeout(wait, async {
        loop {
            let id = {
                let c = f.runtime.lock();
                c.sessions
                    .get(&f.session)
                    .and_then(|s| s.pending_approval_id())
                    .filter(|id| Some(*id) != previous)
            };
            if let Some(id) = id {
                return Some(id);
            }
            let _ = events.recv().await;
        }
    })
    .await
    .ok()
    .flatten()
}
async fn waiting(f: &Fixture, previous: Option<Uuid>) -> Uuid {
    maybe_waiting(f, previous, Duration::from_secs(5))
        .await
        .expect("no manual approval arrived")
}
async fn events(f: &Fixture) -> Vec<JournalEvent> {
    f.runtime.history(f.session).await.unwrap()
}
async fn controls(f: &Fixture) -> SessionControls {
    let id = f.session;
    f.runtime.db(move |s| s.controls(id)).await.unwrap()
}
async fn exists(path: std::path::PathBuf) -> bool {
    tokio::task::spawn_blocking(move || path.exists())
        .await
        .unwrap()
}

// Drop the real Storage and its instance lock, reopen it, then recover a
// fresh generation. Scratch only fills the fixture's non-optional store slot.
async fn reopen_fixture(f: &mut Fixture) {
    f.runtime.shutdown();
    done(f).await;
    reopen_drained_fixture(f).await;
}

async fn reopen_drained_fixture(f: &mut Fixture) {
    reopen_with_storage_settings(f, Default::default()).await;
}

async fn reopen_with_storage_settings(f: &mut Fixture, settings: crate::storage::StorageSettings) {
    assert_eq!(f.runtime.leaders.load(Ordering::SeqCst), 0);
    let generation = f.runtime.generation;
    let store = f.runtime.store.clone();
    let data = f._temp.path().join("data");
    let scratch = f
        ._temp
        .path()
        .join(format!("reopen-scratch-{}", Uuid::new_v4()));
    let workspace = f.workspace.clone();
    tokio::task::spawn_blocking(move || {
        let replacement = Storage::open(&scratch, &workspace).unwrap();
        let mut guard = store.lock().unwrap();
        drop(std::mem::replace(&mut *guard, replacement));
        *guard = Storage::open_with_settings(&data, &workspace, settings).unwrap();
    })
    .await
    .unwrap();
    let (events, _) = broadcast::channel(256);
    let runtime = RuntimeService::new(
        f.runtime.store.clone(),
        f.runtime.tools.clone(),
        f.runtime.provider.clone(),
        f.runtime.provider_config.clone(),
        f.runtime.live_settings(),
        events,
    );
    assert_ne!(runtime.generation, generation);
    runtime.recover().await.unwrap();
    f.runtime = runtime;
}

async fn pause_resume_before_sql(
    f: &Fixture,
    reset_budget: bool,
) -> (
    Arc<ControlCommitGate>,
    tokio::task::JoinHandle<Result<Value, RpcError>>,
) {
    let gate = Arc::new(ControlCommitGate {
        session: f.session,
        revision: f.runtime.lock().sessions[&f.session].revision + 1,
        entered: Notify::new(),
        release: Notify::new(),
    });
    *f.runtime.control_commit_gate.lock().unwrap() = Some(gate.clone());
    let runtime = f.runtime.clone();
    let session = f.session;
    let task = tokio::spawn(async move { runtime.resume(session, reset_budget).await });
    tokio::time::timeout(Duration::from_secs(5), gate.entered.notified())
        .await
        .expect("resume did not reach production persistence seam");
    assert_eq!(f.runtime.lock().sessions[&session].revision, gate.revision);
    assert!(f.runtime.lock().sessions[&session].control_pending);
    (gate, task)
}

async fn release_resume(
    gate: Arc<ControlCommitGate>,
    task: tokio::task::JoinHandle<Result<Value, RpcError>>,
) {
    gate.release.notify_one();
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("resume did not finish")
        .unwrap()
        .unwrap();
}

async fn assert_no_dispatch(f: &Fixture) {
    done(f).await;
    assert!(f.mock.requests.lock().unwrap().is_empty());
    let history = events(f).await;
    assert!(!history.iter().any(|e| matches!(
        e.kind.as_str(),
        "run.started" | "request.snapshot" | "model.request.started" | "tool.started"
    )));
    let id = f.session;
    assert_eq!(
        f.runtime
            .db(move |s| s.pending_inputs(id))
            .await
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn stale_resume_sql_cannot_overwrite_confirmed_stop_or_wake_after_reopen() {
    let mut f = fixture(vec![], RuntimeSettings::default()).await;
    f.runtime.stop(f.session, StopMode::Boundary).await.unwrap();
    f.runtime
        .submit(f.session, Uuid::new_v4(), "pending during stop".into())
        .await
        .unwrap();
    f.runtime.activate();
    let (gate, task) = pause_resume_before_sql(&f, false).await;
    // R is frozen before SQL; R+1 is fully acknowledged before releasing R.
    f.runtime
        .stop(f.session, StopMode::Immediate)
        .await
        .unwrap();
    let id = f.session;
    let committed = f
        .runtime
        .db(move |s| s.controls_versioned(id))
        .await
        .unwrap();
    assert_eq!(committed.revision, gate.revision + 1);
    assert!(committed.controls.user_stopped);
    release_resume(gate, task).await;
    let state = f.runtime.state(f.session).await.unwrap();
    assert_eq!(state["controls"]["user_stopped"], true);
    assert_eq!(state["effective_controls"]["user_stopped"], true);
    assert_eq!(state["control_persistence_pending"], false);
    assert_no_dispatch(&f).await;
    reopen_fixture(&mut f).await;
    assert_eq!(
        f.runtime.lock().sessions[&f.session].revision,
        committed.revision
    );
    assert!(f.runtime.lock().sessions[&f.session].controls.user_stopped);
    assert!(f.runtime.lock().sessions[&f.session].stop_after.is_none());
    f.runtime.activate();
    assert_no_dispatch(&f).await;
    // SQL, not out-of-order journal append position, supplied the next version.
    f.runtime
        .stop(f.session, StopMode::Immediate)
        .await
        .unwrap();
    let loaded = f
        .runtime
        .db(move |s| s.controls_versioned(id))
        .await
        .unwrap();
    assert_eq!(loaded.revision, committed.revision + 1);
}

#[tokio::test]
async fn stale_resume_snapshot_cannot_clear_new_budget_or_review_flags() {
    let mut f = fixture(vec![], RuntimeSettings::default()).await;
    f.runtime.stop(f.session, StopMode::Boundary).await.unwrap();
    f.runtime
        .flag(f.session, ControlFlag::BudgetExhausted)
        .await
        .unwrap();
    f.runtime
        .submit(f.session, Uuid::new_v4(), "blocked by newer flags".into())
        .await
        .unwrap();
    f.runtime.activate();
    let (gate, task) = pause_resume_before_sql(&f, true).await;
    // The old snapshot clears budget. Both subsequent flags must survive it.
    f.runtime
        .flag(f.session, ControlFlag::BudgetExhausted)
        .await
        .unwrap();
    f.runtime
        .flag(f.session, ControlFlag::NeedsReview)
        .await
        .unwrap();
    let revision = gate.revision + 2;
    let id = f.session;
    let loaded = f
        .runtime
        .db(move |s| s.controls_versioned(id))
        .await
        .unwrap();
    assert_eq!(loaded.revision, revision);
    assert!(loaded.controls.budget_exhausted && loaded.controls.needs_review);
    release_resume(gate, task).await;
    let loaded = controls(&f).await;
    assert!(loaded.budget_exhausted && loaded.needs_review);
    {
        let c = f.runtime.lock();
        let s = &c.sessions[&id];
        assert!(s.controls.budget_exhausted && s.controls.needs_review);
        assert_eq!(s.revision, revision);
        assert!(!s.control_pending);
    }
    assert_no_dispatch(&f).await;
    reopen_fixture(&mut f).await;
    f.runtime.activate();
    assert_no_dispatch(&f).await;
    let loaded = controls(&f).await;
    assert!(loaded.budget_exhausted && loaded.needs_review);
    assert!(f.runtime.resume(f.session, true).await.is_err());
}

#[tokio::test]
async fn rejected_control_append_restores_the_reservation_and_clears_pending() {
    let f = fixture(vec![], RuntimeSettings::default()).await;
    let id = f.session;
    let before = f
        .runtime
        .db(move |s| s.controls_versioned(id))
        .await
        .unwrap();
    *f.runtime.append_rejection_gate.lock().unwrap() = Some(Arc::new(AppendRejectionGate {
        session: f.session,
        kind: "control.stop",
    }));
    let error = f
        .runtime
        .stop(f.session, StopMode::Immediate)
        .await
        .unwrap_err();
    assert_eq!(error.code, CONFLICT);
    assert!(error.message.contains("injected append rejection"));
    assert!(!f.runtime.is_poisoned());
    // The reservation is rolled back exactly: revision, controls, stop and the
    // admission fence all return to the pre-call values.
    {
        let c = f.runtime.lock();
        let s = &c.sessions[&f.session];
        assert_eq!(s.revision, before.revision);
        assert!(!s.control_pending);
        assert!(!s.controls.user_stopped);
        assert!(s.stop.is_none());
        assert!(s.stop_after.is_none());
    }
    // Nothing durable moved either, so memory and SQL agree and the journal has
    // no control evidence for the rejected write.
    let after = f
        .runtime
        .db(move |s| s.controls_versioned(id))
        .await
        .unwrap();
    assert_eq!(after.revision, before.revision);
    assert!(!after.controls.user_stopped);
    assert!(
        !events(&f)
            .await
            .iter()
            .any(|event| event.kind == "control.stop")
    );
    let state = f.runtime.state(f.session).await.unwrap();
    assert_eq!(state["control_persistence_pending"], false);
    // The one-shot fault is consumed: management is not permanently BUSY and a
    // retried stop commits exactly the next durable revision.
    drop(
        f.runtime
            .begin_management(f.session, Uuid::new_v4())
            .await
            .unwrap(),
    );
    f.runtime
        .stop(f.session, StopMode::Immediate)
        .await
        .unwrap();
    let committed = f
        .runtime
        .db(move |s| s.controls_versioned(id))
        .await
        .unwrap();
    assert_eq!(committed.revision, before.revision + 1);
    assert!(committed.controls.user_stopped);
    // Resume takes the same reservation path: a rejected append restores the
    // stopped state instead of silently publishing a half-cleared control.
    *f.runtime.append_rejection_gate.lock().unwrap() = Some(Arc::new(AppendRejectionGate {
        session: f.session,
        kind: "control.resume",
    }));
    let error = f.runtime.resume(f.session, false).await.unwrap_err();
    assert_eq!(error.code, CONFLICT);
    assert!(!f.runtime.is_poisoned());
    {
        let c = f.runtime.lock();
        let s = &c.sessions[&f.session];
        assert_eq!(s.revision, committed.revision);
        assert!(!s.control_pending);
        assert!(s.controls.user_stopped);
        assert_eq!(s.stop, Some(StopMode::Immediate));
    }
    let after = f
        .runtime
        .db(move |s| s.controls_versioned(id))
        .await
        .unwrap();
    assert_eq!(after.revision, committed.revision);
    assert!(after.controls.user_stopped);
    assert!(
        !events(&f)
            .await
            .iter()
            .any(|event| event.kind == "control.resume")
    );
    f.runtime.resume(f.session, false).await.unwrap();
    let resumed = f
        .runtime
        .db(move |s| s.controls_versioned(id))
        .await
        .unwrap();
    assert_eq!(resumed.revision, committed.revision + 1);
    assert!(!resumed.controls.user_stopped);
}

#[tokio::test]
async fn hydrate_uses_sql_control_revision_without_journal_control_events() {
    let mut f = fixture(vec![], RuntimeSettings::default()).await;
    let id = f.session;
    f.runtime
        .db(move |s| {
            s.commit_controls_if_newer(
                id,
                VersionedControls {
                    revision: 41,
                    controls: SessionControls {
                        user_stopped: true,
                        budget_exhausted: true,
                        needs_review: false,
                    },
                },
            )
        })
        .await
        .unwrap();
    reopen_fixture(&mut f).await;
    assert_eq!(f.runtime.lock().sessions[&id].revision, 41);
    // Exercise lazy hydration as well as recover, with no active owner.
    f.runtime.lock().sessions.remove(&id);
    f.runtime.stop(id, StopMode::Boundary).await.unwrap();
    let loaded = f
        .runtime
        .db(move |s| s.controls_versioned(id))
        .await
        .unwrap();
    assert_eq!(loaded.revision, 42);
    assert!(loaded.controls.user_stopped && loaded.controls.budget_exhausted);
}

#[test]
fn settings_are_defaulted_and_strict() {
    let settings: RuntimeSettings = serde_json::from_value(json!({})).unwrap();
    assert_eq!(
        (
            settings.max_steps,
            settings.max_tool_calls,
            settings.max_requests,
            settings.max_turn_seconds,
        ),
        (0, 0, 0, 0)
    );
    assert_eq!(settings.context_budget_tokens, None);
    assert_eq!(settings.effective_input_budget(128_000), 128_000);
    assert!(settings.validate().is_ok());
    // Retired count/time fields still deserialize from old configuration but are
    // ignored by the runtime and no longer serialized back.
    let legacy: RuntimeSettings = serde_json::from_value(json!({
        "max_steps": 10001,
        "max_tool_calls": 100001,
        "max_requests": 100001,
        "max_turn_seconds": 1,
    }))
    .unwrap();
    assert!(legacy.validate().is_ok());
    let encoded = serde_json::to_value(&legacy).unwrap();
    for field in [
        "max_steps",
        "max_tool_calls",
        "max_requests",
        "max_turn_seconds",
    ] {
        assert_eq!(encoded.get(field), None, "{field} must not serialize");
    }
    for context_budget_tokens in [None, Some(1), Some(16_777_216)] {
        let candidate = RuntimeSettings {
            context_budget_tokens,
            ..RuntimeSettings::default()
        };
        assert!(candidate.validate().is_ok());
    }
    assert!(serde_json::from_value::<RuntimeSettings>(json!({"unknown":true})).is_err());
    for value in [
        json!({"context_budget_tokens":0}),
        json!({"context_budget_tokens":16777217}),
        json!({"empty_reply_limit":0}),
        json!({"approval_timeout_seconds":0}),
        json!({"model_retry_limit":11}),
    ] {
        assert!(
            serde_json::from_value::<RuntimeSettings>(value)
                .unwrap()
                .validate()
                .is_err()
        );
    }
    assert!(
        serde_json::from_value::<RuntimeSettings>(json!({"model_retry_limit":0}))
            .unwrap()
            .validate()
            .is_ok()
    );
    assert_eq!(
        serde_json::to_value(StopMode::Boundary).unwrap(),
        "boundary"
    );
}
#[tokio::test]
async fn transcript_original_display_and_origin_are_bounded_immutable_observations() {
    let f = fixture(vec![], RuntimeSettings::default()).await;
    let created = "2026-11-01T01:00:00+00:00";
    let injected = "2026-11-01T01:00:01+00:00";
    let cases = [
        (
            crate::journal::InputOrigin::User,
            "  source=operator_verification\n  原文  ".to_owned(),
            false,
        ),
        (
            crate::journal::InputOrigin::OperatorVerification,
            "核验原文仍保留  ".to_owned(),
            false,
        ),
        (
            crate::journal::InputOrigin::OperatorVerification,
            "长原文🙂\n".repeat(8000),
            true,
        ),
    ];
    let mut expected = Vec::new();
    for (origin, original, asset) in cases {
        let rendered =
            crate::context::render_injected(origin, created, injected, &original).unwrap();
        let frozen = rendered.message.clone();
        let mut payload = json!({"input_id":Uuid::new_v4(),"operation_id":Uuid::new_v4(),"step_id":Uuid::new_v4(),"origin":origin,"created_at":created,"injected_at":rendered.injected_at,"timezone":"UTC","rendering_version":1});
        if asset {
            payload["original_content_asset"] =
                json!(f.runtime.asset(original.as_bytes().to_vec()).await.unwrap());
        } else {
            payload["original_content"] = json!(original);
        }
        f.runtime
            .attach_message(&mut payload, frozen.clone())
            .await
            .unwrap();
        f.runtime
            .append(f.session, "user.message", payload)
            .await
            .unwrap();
        expected.push((origin, original, asset, frozen));
    }
    let legacy =
        json!({"role":"user","content":"source=operator_verification is ordinary legacy text"});
    f.runtime
        .append(f.session, "user.message", json!({"message":legacy}))
        .await
        .unwrap();
    let before = encode(&f.runtime.history(f.session).await.unwrap()).unwrap();
    let result = f.runtime.transcript(f.session, 0, 128).await.unwrap();
    let items = result["messages"].as_array().unwrap();
    assert_eq!(items.len(), 4);
    assert!(encode(&result).unwrap().len() <= 524288);
    for (item, (origin, original, long, frozen)) in items.iter().zip(expected) {
        assert_eq!(item["injection"]["origin"], json!(origin));
        assert_eq!(item["injection"]["created_at"], created);
        assert_eq!(item["injection"]["injected_at"], injected);
        assert_eq!(item["injection"]["timezone"], "UTC");
        let (display, clipped) =
            presentation_message(&json!({"role":"user","content":original}), false);
        assert_eq!(item["display_content"], display["content"]);
        assert_eq!(item["display_truncated"], clipped);
        assert_eq!(clipped, long);
        assert_eq!(item["message"], presentation_message(&frozen, false).0);
    }
    assert!(items[3].get("injection").is_none());
    assert!(items[3].get("display_content").is_none());
    assert_eq!(items[3]["message"], legacy);
    // Direct user messages receive a global ordinal; operator injections do not.
    assert_eq!(items[0]["turn_index"], 1);
    assert!(items[1].get("turn_index").is_none());
    assert!(items[2].get("turn_index").is_none());
    assert_eq!(items[3]["turn_index"], 2);
    let tail = f
        .runtime
        .transcript_older(f.session, None, 2, false)
        .await
        .unwrap();
    assert_eq!(tail["messages"], json!(items[2..]));
    assert_eq!(tail["next_seq"], items[3]["seq"]);
    assert_eq!(tail["prev_seq"], items[2]["seq"]);
    assert_eq!(tail["has_older"], true);
    let older = f
        .runtime
        .transcript_older(
            f.session,
            tail["prev_seq"].as_str().unwrap().parse().ok(),
            128,
            false,
        )
        .await
        .unwrap();
    assert_eq!(older["messages"], json!(items[..2]));
    assert_eq!(older["has_older"], false);
    assert_eq!(
        before,
        encode(&f.runtime.history(f.session).await.unwrap()).unwrap()
    );
    assert!(f.mock.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn transcript_after_emits_previously_scanned_clock_only_on_binding_page() {
    let f = fixture(vec![], RuntimeSettings::default()).await;
    let (run, step) = (Uuid::new_v4(), Uuid::new_v4());
    let time = "2030-01-01T00:10:00Z";
    let message = crate::context::clock_notice_message(time).unwrap();
    let notice = f.runtime.append(f.session, crate::context::CLOCK_NOTICE_EVENT,
        json!({"requires_binding":true,"run_id":run,"step_id":step,"injected_at":time,"message":message}),
    ).await.unwrap();
    let tail = f
        .runtime
        .transcript_older(f.session, None, 1, false)
        .await
        .unwrap();
    assert_eq!(tail["messages"], json!([]));
    assert_eq!(tail["next_seq"], notice.seq);
    let after = notice.seq.parse::<u64>().unwrap();
    let snapshot = f
        .runtime
        .append(
            f.session,
            "request.snapshot",
            json!({
                "purpose":"main","run_id":run,"step_id":step,"step_clock":{"utc":time},
                "context_event_ids":[notice.event_id],
            }),
        )
        .await
        .unwrap();
    let response = json!({"purpose":"main","run_id":run,"step_id":step,
        "snapshot_event_id":snapshot.event_id,"message":{"role":"assistant","content":"bound"}});
    let response_event = f
        .runtime
        .append(f.session, "model.response", response.clone())
        .await
        .unwrap();

    let snapshot_page = f.runtime.transcript(f.session, after, 1).await.unwrap();
    assert_eq!(snapshot_page["next_seq"], snapshot.seq);
    assert_eq!(snapshot_page["has_more"], true);
    assert_eq!(snapshot_page["late_messages"], json!([]));
    let response_page = f
        .runtime
        .transcript(f.session, snapshot.seq.parse().unwrap(), 1)
        .await
        .unwrap();
    assert_eq!(response_page["next_seq"], response_event.seq);
    assert_eq!(response_page["has_more"], false);
    assert!(
        response_page["messages"]
            .as_array()
            .unwrap()
            .iter()
            .all(|item| item["seq"] == response_event.seq)
    );
    assert_eq!(response_page["late_messages"].as_array().unwrap().len(), 1);
    assert_eq!(
        response_page["late_messages"][0]["event_id"],
        json!(notice.event_id)
    );
    assert_eq!(response_page["late_messages"][0]["seq"], notice.seq);
    assert_eq!(response_page["late_messages"][0]["message"], message);
    assert_eq!(response_page["late_messages_truncated"], false);

    f.runtime
        .append(f.session, "model.response", response)
        .await
        .unwrap();
    let already_bound = f
        .runtime
        .transcript(f.session, response_event.seq.parse().unwrap(), 1)
        .await
        .unwrap();
    assert_eq!(already_bound["late_messages"], json!([]));
}

async fn set_fixture_read_only(f: &Fixture) {
    let config = f.runtime.session_configuration(f.session).await.unwrap();
    f.runtime
        .set_permission_mode(
            f.session,
            Uuid::new_v4(),
            config["revision"].as_u64().unwrap(),
            crate::permission::PermissionMode::ReadOnly,
            false,
        )
        .await
        .unwrap();
}

async fn fixture_with_printf(replies: Vec<(u16, Value)>, settings: RuntimeSettings) -> Fixture {
    let mut f = fixture(replies, settings).await;
    let mut tools = ToolSettings::default();
    tools.executors.insert(
        "printf".into(),
        crate::tools::ExecutorSpec {
            program: "/usr/bin/printf".into(),
            env_allowlist: Vec::new(),
        },
    );
    tools.executors.insert(
        "sleep".into(),
        crate::tools::ExecutorSpec {
            program: "/bin/sleep".into(),
            env_allowlist: Vec::new(),
        },
    );
    f.runtime = RuntimeService::new(
        f.runtime.store.clone(),
        Arc::new(ToolHost::new(&f.workspace, tools).unwrap()),
        f.runtime.provider.clone(),
        f.runtime.provider_config.clone(),
        f.runtime.live_settings(),
        f.runtime.events.clone(),
    );
    f.runtime.recover().await.unwrap();
    f
}

fn printf_call(id: &str) -> (&str, &'static str, Value) {
    (
        id,
        "command.execute",
        json!({"description":"Print a test value","scripts":[{"executor":"printf","args":["approved"]}]}),
    )
}
#[tokio::test]
async fn queue_idempotence_and_activation_barrier() {
    let f = fixture(vec![text("done")], RuntimeSettings::default()).await;
    let operation = Uuid::new_v4();
    let a = f
        .runtime
        .submit(f.session, operation, "original whitespace  ".into())
        .await
        .unwrap();
    let b = f
        .runtime
        .submit(f.session, operation, "original whitespace  ".into())
        .await
        .unwrap();
    assert_eq!(a["input"]["id"], b["input"]["id"]);
    assert!(
        f.runtime
            .submit(f.session, operation, "different".into())
            .await
            .is_err()
    );
    assert!(f.mock.requests.lock().unwrap().is_empty());
    assert!(events(&f).await.iter().all(|e| e.kind != "user.message"));
    f.runtime.activate();
    done(&f).await;
    assert_eq!(f.mock.requests.lock().unwrap().len(), 1);
    let history = events(&f).await;
    assert_eq!(
        history.iter().filter(|e| e.kind == "user.message").count(),
        1
    );
    let injected = history
        .iter()
        .find(|event| event.kind == "user.message")
        .unwrap();
    assert_eq!(
        injected.payload["original_content"],
        "original whitespace  "
    );
    assert_eq!(injected.payload["created_at"], a["input"]["created_at"]);
    assert_eq!(injected.payload["timezone"], "UTC");
    let content = injected.payload["message"]["content"].as_str().unwrap();
    assert!(content.ends_with("original whitespace  "));
    assert!(content.contains(injected.payload["injected_at"].as_str().unwrap()));
    assert!(content.contains("source=user"));
    let requests = f.mock.requests.lock().unwrap();
    let actual = requests[0]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|message| message["role"] == "user")
        .unwrap();
    assert_eq!(actual, &injected.payload["message"]);
}
#[tokio::test]
async fn missing_provider_refuses_without_network() {
    let f = fixture(vec![], RuntimeSettings::default()).await;
    let (events, _) = broadcast::channel(8);
    let runtime = RuntimeService::new(
        f.runtime.store.clone(),
        f.runtime.tools.clone(),
        None,
        None,
        RuntimeSettings::default(),
        events,
    );
    assert_eq!(
        runtime
            .submit(f.session, Uuid::new_v4(), "hello".into())
            .await
            .unwrap_err()
            .code,
        NOT_READY
    );
    assert!(f.mock.requests.lock().unwrap().is_empty());
}
#[tokio::test]
async fn pre_stop_has_zero_model_and_tool_calls() {
    let f = fixture(vec![], RuntimeSettings::default()).await;
    f.runtime.stop(f.session, StopMode::Boundary).await.unwrap();
    submit(&f).await;
    done(&f).await;
    assert!(f.mock.requests.lock().unwrap().is_empty());
    assert!(controls(&f).await.user_stopped);
    assert!(
        events(&f)
            .await
            .iter()
            .all(|e| e.kind != "tool.started" && e.kind != "model.request.started")
    );
}
#[tokio::test]
async fn complete_tool_loop_and_pure_replay() {
    let f = fixture(
        vec![calls(&[("a", "help", json!({}))]), text("finished")],
        RuntimeSettings {
            context_budget_tokens: Some(HELP_LOOP_BUDGET_TOKENS),
            ..RuntimeSettings::default()
        },
    )
    .await;
    submit(&f).await;
    done(&f).await;
    let history = events(&f).await;
    assert_eq!(
        history.iter().filter(|e| e.kind == "tool.result").count(),
        1
    );
    assert_eq!(
        history
            .iter()
            .filter(|e| e.kind == "model.response")
            .count(),
        2
    );
    let before = f.mock.requests.lock().unwrap().len();
    let replay = f.runtime.replay(f.session).await.unwrap();
    assert_eq!(replay["requests"].as_array().unwrap().len(), 2);
    assert!(
        replay["requests"]
            .as_array()
            .unwrap()
            .iter()
            .all(|v| v["matches"] == true)
    );
    assert_eq!(f.mock.requests.lock().unwrap().len(), before);
    let requests = f.mock.requests.lock().unwrap();
    assert!(
        requests[1]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["role"] == "tool" && m["tool_call_id"] == "a")
    );
}
#[tokio::test]
async fn boundary_completes_both_calls_without_next_step() {
    let settings = RuntimeSettings {
        ..RuntimeSettings::default()
    };
    let f = fixture(
        vec![calls(&[
            (
                "a",
                "file.write",
                json!({"path":"a.txt","content":"a","create_new":true}),
            ),
            (
                "b",
                "file.write",
                json!({"path":"b.txt","content":"b","create_new":true}),
            ),
        ])],
        settings,
    )
    .await;
    set_fixture_read_only(&f).await;
    submit(&f).await;
    let a = waiting(&f, None).await;
    f.runtime.stop(f.session, StopMode::Boundary).await.unwrap();
    f.runtime
        .approve(f.session, a, true, "test A".into())
        .await
        .unwrap();
    let b = waiting(&f, Some(a)).await;
    f.runtime
        .approve(f.session, b, true, "test B".into())
        .await
        .unwrap();
    done(&f).await;
    assert!(exists(f.workspace.join("a.txt")).await);
    assert!(exists(f.workspace.join("b.txt")).await);
    assert_eq!(f.mock.requests.lock().unwrap().len(), 1);
    let history = events(&f).await;
    assert_eq!(
        history
            .iter()
            .filter(|e| e.kind == "tool.result" && e.payload["status"] == "completed")
            .count(),
        2
    );
    assert_eq!(
        history.iter().filter(|e| e.kind == "tool.started").count(),
        2
    );
}
#[tokio::test]
async fn immediate_does_not_dispatch_b_and_late_approval_cannot_revive() {
    let settings = RuntimeSettings {
        ..RuntimeSettings::default()
    };
    let f = fixture(
        vec![calls(&[
            (
                "a",
                "file.write",
                json!({"path":"a.txt","content":"a","create_new":true}),
            ),
            (
                "b",
                "file.write",
                json!({"path":"b.txt","content":"b","create_new":true}),
            ),
        ])],
        settings,
    )
    .await;
    set_fixture_read_only(&f).await;
    submit(&f).await;
    let a = waiting(&f, None).await;
    f.runtime
        .stop(f.session, StopMode::Immediate)
        .await
        .unwrap();
    f.runtime.stop(f.session, StopMode::Boundary).await.unwrap();
    assert!(
        f.runtime
            .approve(f.session, a, true, "too late".into())
            .await
            .is_err()
    );
    done(&f).await;
    assert!(!exists(f.workspace.join("a.txt")).await);
    assert!(!exists(f.workspace.join("b.txt")).await);
    let history = events(&f).await;
    assert_eq!(
        history.iter().filter(|e| e.kind == "tool.result").count(),
        2
    );
    assert_eq!(
        history.iter().filter(|e| e.kind == "tool.started").count(),
        0
    );
    assert_eq!(
        f.runtime.lock().sessions[&f.session].stop,
        Some(StopMode::Immediate)
    );
}
#[tokio::test]
async fn prototype_auto_approval_response_is_audit_only_during_recovery() {
    let mut f = fixture(vec![], RuntimeSettings::default()).await;
    let rogue = calls(&[(
        "old-audit-call",
        "file.write",
        json!({"path":"legacy-forbidden.txt","content":"never","create_new":true}),
    )])
    .1;
    f.runtime
        .append(
            f.session,
            "model.response",
            json!({
                "purpose":"auto_approval","message":rogue,"call_slots":[],
            }),
        )
        .await
        .unwrap();
    reopen_fixture(&mut f).await;
    f.runtime.activate();
    done(&f).await;
    let history = events(&f).await;
    assert_eq!(
        history
            .iter()
            .filter(|e| e.kind == "model.response")
            .count(),
        1
    );
    assert!(
        !history
            .iter()
            .any(|e| matches!(e.kind.as_str(), "tool.started" | "tool.result"))
    );
    assert!(!exists(f.workspace.join("legacy-forbidden.txt")).await);
    assert!(f.mock.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn main_response_without_manifest_still_blocks_recovery() {
    let f = fixture(vec![], RuntimeSettings::default()).await;
    let message = calls(&[("missing-slot", "help", json!({}))]).1;
    f.runtime
        .append(
            f.session,
            "model.response",
            json!({
                "purpose":"main","message":message,
            }),
        )
        .await
        .unwrap();
    assert!(f.runtime.recover().await.is_err());
    assert!(!f.runtime.recovered.load(Ordering::SeqCst));
    f.runtime.activate();
    assert!(!f.runtime.ready.load(Ordering::SeqCst));
    assert!(f.mock.requests.lock().unwrap().is_empty());
    assert!(!events(&f).await.iter().any(|e| e.kind == "tool.started"));
}

#[tokio::test]
async fn empty_reply_limit_stops_repeated_empty_completions() {
    let settings = RuntimeSettings {
        empty_reply_limit: 2,
        ..RuntimeSettings::default()
    };
    let f = fixture(vec![text(""), text(""), text("must not run")], settings).await;
    submit(&f).await;
    done(&f).await;
    assert_eq!(f.mock.requests.lock().unwrap().len(), 2);
    assert!(controls(&f).await.budget_exhausted);
}
#[tokio::test]
async fn retry_reuses_body_clock_and_counts_new_attempt() {
    let f = fixture(
        vec![(503, Value::Null), text("done")],
        RuntimeSettings::default(),
    )
    .await;
    submit(&f).await;
    done(&f).await;
    let history = events(&f).await;
    assert_eq!(
        history
            .iter()
            .filter(|e| e.kind == "request.snapshot")
            .count(),
        1
    );
    assert_eq!(
        history
            .iter()
            .filter(|e| e.kind == "model.request.started")
            .count(),
        2
    );
    let state = f.runtime.state_window(f.session).await.unwrap();
    assert_eq!(state["usage"]["cumulative"]["recorded_retry_requests"], 1);
    assert_eq!(state["usage"]["cumulative"]["requests"], 2);
    let requests = f.mock.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0], requests[1]);
}
fn malformed_tool_call_reply() -> (u16, Value) {
    (
        200,
        json!({
            "role": "assistant",
            "content": "",
            "tool_calls": [{
                "id": "call_bad",
                "type": "function",
                "function": {"name": "exec\u{FFFD}\u{FFFD}", "arguments": "{}"}
            }]
        }),
    )
}

#[tokio::test]
async fn malformed_tool_call_retries_once_with_frozen_request() {
    let f = fixture(
        vec![malformed_tool_call_reply(), text("recovered")],
        RuntimeSettings {
            model_retry_limit: 1,
            ..Default::default()
        },
    )
    .await;
    submit(&f).await;
    done(&f).await;
    let history = events(&f).await;
    assert_eq!(
        history
            .iter()
            .filter(|event| event.kind == "request.snapshot")
            .count(),
        1
    );
    assert_eq!(
        history
            .iter()
            .filter(|event| event.kind == "model.request.started")
            .count(),
        2
    );
    let requests = f.mock.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0], requests[1]);
    let failure = history
        .iter()
        .find(|event| event.kind == "model.failed")
        .unwrap();
    assert_eq!(failure.payload["kind"], "protocol");
    assert_eq!(failure.payload["code"], "invalid_function_name");
    assert_eq!(failure.payload["retryable"], true);
    assert_eq!(failure.payload["attempt"], 0);
    assert_eq!(failure.payload["max_attempts"], 2);
    assert!(
        !history
            .iter()
            .any(|event| event.kind == "tool.intent" || event.kind == "tool.started")
    );
    assert!(
        history
            .iter()
            .any(|event| event.kind == "run.finished" && event.payload["status"] == "completed")
    );
}

#[tokio::test]
async fn malformed_tool_call_recovery_is_consumed_once() {
    let f = fixture(
        vec![
            malformed_tool_call_reply(),
            malformed_tool_call_reply(),
            text("must not run"),
        ],
        RuntimeSettings {
            model_retry_limit: 2,
            ..Default::default()
        },
    )
    .await;
    submit(&f).await;
    done(&f).await;
    let requests = f.mock.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 2, "only one protocol recovery is allowed");
    let history = events(&f).await;
    let failures = history
        .iter()
        .filter(|event| event.kind == "model.failed")
        .collect::<Vec<_>>();
    assert_eq!(failures.len(), 2);
    assert_eq!(failures[0].payload["retryable"], true);
    assert_eq!(failures[1].payload["retryable"], false);
    assert_eq!(failures[1].payload["attempt"], 1);
    assert_eq!(failures[1].payload["max_attempts"], 3);
    assert!(
        !history
            .iter()
            .any(|event| event.kind == "tool.intent" || event.kind == "tool.started")
    );
    assert!(
        history
            .iter()
            .any(|event| event.kind == "run.finished" && event.payload["status"] == "failed")
    );
}

#[tokio::test]
async fn malformed_tool_call_recovery_respects_zero_retry_limit() {
    let f = fixture(
        vec![malformed_tool_call_reply(), text("must not run")],
        RuntimeSettings {
            model_retry_limit: 0,
            ..Default::default()
        },
    )
    .await;
    submit(&f).await;
    done(&f).await;
    assert_eq!(f.mock.requests.lock().unwrap().len(), 1);
    let history = events(&f).await;
    let failure = history
        .iter()
        .find(|event| event.kind == "model.failed")
        .unwrap();
    assert_eq!(failure.payload["retryable"], false);
    assert!(
        history
            .iter()
            .any(|event| event.kind == "run.finished" && event.payload["status"] == "failed")
    );
}

#[tokio::test]
async fn terminal_transient_failure_reports_no_retry_remaining() {
    let f = fixture(
        vec![(503, Value::Null), (503, Value::Null)],
        RuntimeSettings {
            model_retry_limit: 1,
            ..Default::default()
        },
    )
    .await;
    submit(&f).await;
    done(&f).await;
    assert_eq!(f.mock.requests.lock().unwrap().len(), 2);
    let history = events(&f).await;
    let failures = history
        .iter()
        .filter(|event| event.kind == "model.failed")
        .collect::<Vec<_>>();
    assert_eq!(failures.len(), 2);
    assert_eq!(failures[0].payload["retryable"], true);
    assert_eq!(failures[1].payload["retryable"], false);
    assert!(
        history
            .iter()
            .any(|event| event.kind == "run.finished" && event.payload["status"] == "failed")
    );
}

#[tokio::test]
async fn chat_stream_structured_errors_control_retries_without_exposing_details() {
    const PRIVATE: &str = "private fixture provider detail mentioning insufficient_quota";
    for (profile, named) in [(Profile::OpenAi, false), (Profile::DeepSeek, true)] {
        for (upstream, kind, code, retryable) in [
            (
                "rate_limit_exceeded",
                "rate_limit",
                "provider_rate_limit",
                true,
            ),
            ("overloaded_error", "server", "provider_server_error", true),
            (
                "insufficient_quota",
                "rate_limit",
                "provider_rate_limit",
                false,
            ),
            (
                "unknown_fixture_code",
                "protocol",
                "provider_error_event",
                false,
            ),
        ] {
            let error = if named {
                json!({"type":"error", "code":upstream, "message":PRIVATE})
            } else {
                json!({"error":{"type":upstream, "message":PRIVATE}})
            };
            let f = fixture_profile(
                vec![(200, error), text("recovered")],
                RuntimeSettings {
                    model_retry_limit: 1,
                    ..Default::default()
                },
                profile,
            )
            .await;
            submit(&f).await;
            done(&f).await;
            {
                let requests = f.mock.requests.lock().unwrap();
                assert_eq!(
                    requests.len(),
                    1 + usize::from(retryable),
                    "{profile:?}: {upstream}"
                );
                if retryable {
                    assert_eq!(requests[0], requests[1], "retry uses the frozen request");
                }
            }
            let history = events(&f).await;
            assert_eq!(
                history
                    .iter()
                    .filter(|e| e.kind == "request.snapshot")
                    .count(),
                1
            );
            let failure = history.iter().find(|e| e.kind == "model.failed").unwrap();
            assert_eq!(failure.payload["kind"], kind, "{profile:?}: {upstream}");
            assert_eq!(failure.payload["code"], code);
            assert_eq!(failure.payload["http_status"], Value::Null);
            assert_eq!(failure.payload["retryable"], retryable);
            let reference: AssetRef =
                parse(failure.payload["partial_audit_asset"].clone()).unwrap();
            let audit = f
                .runtime
                .db(move |store| store.read_asset(&reference))
                .await
                .unwrap();
            assert!(!String::from_utf8(audit).unwrap().contains(PRIVATE));
            assert!(!serde_json::to_string(&history).unwrap().contains(PRIVATE));
            assert!(history.iter().any(|e| e.kind == "run.finished"
                && e.payload["status"] == if retryable { "completed" } else { "failed" }));
        }
    }
}

#[tokio::test]
async fn http_429_quota_stops_retry_but_transient_429_reuses_snapshot() {
    const PRIVATE: &str = "private fixture detail mentioning insufficient_quota";
    for (code, retryable) in [("insufficient_quota", false), ("rate_limit_exceeded", true)] {
        let f = fixture(
            vec![
                (429, json!({"error":{"code":code,"message":PRIVATE}})),
                text("recovered"),
            ],
            RuntimeSettings {
                model_retry_limit: 1,
                ..Default::default()
            },
        )
        .await;
        submit(&f).await;
        done(&f).await;
        let history = events(&f).await;
        let requests = f.mock.requests.lock().unwrap();
        assert_eq!(requests.len(), 1 + usize::from(retryable), "{code}");
        if retryable {
            assert_eq!(requests[0], requests[1]);
        }
        assert_eq!(
            history
                .iter()
                .filter(|e| e.kind == "request.snapshot")
                .count(),
            1
        );
        let failure = history.iter().find(|e| e.kind == "model.failed").unwrap();
        assert_eq!(failure.payload["kind"], "http");
        assert_eq!(failure.payload["code"], "http_status");
        assert_eq!(failure.payload["http_status"], 429);
        assert_eq!(failure.payload["retryable"], retryable);
        assert!(failure.payload["partial_audit_asset"].is_null());
        assert!(!serde_json::to_string(&history).unwrap().contains(PRIVATE));
        assert!(history.iter().any(|e| e.kind == "run.finished"
            && e.payload["status"] == if retryable { "completed" } else { "failed" }));
    }
}

#[tokio::test]
async fn authentication_failure_never_retries() {
    let f = fixture(
        vec![(401, Value::Null), text("must not run")],
        RuntimeSettings::default(),
    )
    .await;
    submit(&f).await;
    done(&f).await;
    assert_eq!(f.mock.requests.lock().unwrap().len(), 1);
}
#[tokio::test]
async fn command_receipt_survives_large_escaped_output_and_late_evidence() {
    let f = fixture(vec![], RuntimeSettings::default()).await;
    let message = calls(&[printf_call("large")]).1;
    let slots = call_slots(&message).unwrap();
    f.runtime
        .append(
            f.session,
            "model.response",
            json!({"purpose":"main","message":message,"call_slots":slots}),
        )
        .await
        .unwrap();
    // The primary fits on disk but would exceed the request wire limit.
    // The late receipt must fit a single journal event.
    for bytes in [2 * 1024 * 1024, 256 * 1024] {
        let outcome = ToolOutcome {
            status: "completed".into(),
            effect: "confirmed".into(),
            result: json!({"business_success":false,"output_complete":true,"scripts":[{
                "reaped":true,"exit_code":7,"stdout":{"preview":format!("head{}tail", "\0".repeat(bytes)), "complete":true},
                "stderr":{"preview":"failure"}
            }]}),
            artifacts: vec![],
        };
        f.runtime
            .settle(f.session, &slots[0], outcome, false, false)
            .await
            .unwrap();
    }
    let history = events(&f).await;
    let primary = history.iter().find(|e| e.kind == "tool.result").unwrap();
    let late = history
        .iter()
        .find(|e| e.kind == "tool.late_evidence")
        .unwrap();
    let receipt: Value =
        serde_json::from_str(primary.payload["message"]["content"].as_str().unwrap()).unwrap();
    for value in [&receipt, &late.payload["evidence"]] {
        assert_eq!(value["effect"], "confirmed");
        let result = &value["result"];
        let row = &result["scripts"][0];
        assert_eq!(row["exit_code"], 7);
        assert_eq!(row["stdout_truncated"], true);
        assert_eq!(row["stderr"]["preview"], "failure");
        assert_eq!(result["output_complete"], false);
        assert!(result["hint"].as_str().unwrap().contains("truncated"));
        assert!(row["stdout"]["preview"].as_str().unwrap().ends_with("tail"));
    }
    assert!(!controls(&f).await.needs_review);
}

#[tokio::test]
async fn command_recovery_returns_uncertainty_once_without_clearing_legacy_review() {
    let f = fixture(vec![], RuntimeSettings::default()).await;
    let message = calls(&[printf_call("started"), printf_call("never")]).1;
    let slots = call_slots(&message).unwrap();
    let session = f.session;
    f.runtime
        .append(
            session,
            "model.response",
            json!({"purpose":"main","message":message,"call_slots":slots}),
        )
        .await
        .unwrap();
    f.runtime
        .append(
            session,
            "tool.started",
            json!({"call_id":slots[0].call_id,"generation":Uuid::new_v4()}),
        )
        .await
        .unwrap();
    f.runtime.recover().await.unwrap();
    f.runtime
        .settle(
            session,
            &slots[0],
            synthetic("remote_effect_unknown", "unknown"),
            false,
            false,
        )
        .await
        .unwrap();
    f.runtime.recover().await.unwrap();
    let history = events(&f).await;
    let results = history
        .iter()
        .filter(|e| e.kind == "tool.result")
        .collect::<Vec<_>>();
    assert_eq!(results.len(), 2);
    assert_eq!(results[0].event_id, slots[0].primary_result_event_id);
    assert_eq!(results[0].payload["effect"], "unknown");
    assert_eq!(results[0].payload["requires_review"], false);
    assert_eq!(results[1].payload["effect"], "none");
    assert!(
        results[1].payload["message"]["content"]
            .as_str()
            .unwrap()
            .contains("not_executed")
    );
    assert_eq!(
        history
            .iter()
            .filter(|e| e.kind == "tool.late_evidence")
            .count(),
        1
    );
    assert!(!controls(&f).await.needs_review);
    assert_eq!(
        f.runtime.verification_state(session).await.unwrap()["unresolved_total"],
        0
    );
    assert!(f.mock.requests.lock().unwrap().is_empty());

    // Unknown command receipts predating the new decision still require the operator.
    let message = calls(&[printf_call("old")]).1;
    let slots = call_slots(&message).unwrap();
    f.runtime
        .append(
            session,
            "model.response",
            json!({"purpose":"main","message":message,"call_slots":slots}),
        )
        .await
        .unwrap();
    let old = &slots[0];
    f.runtime.append_id(session, old.primary_result_event_id, "tool.result", json!({
        "call_id":old.call_id, "provider_tool_id":"old", "effect":"unknown", "status":"unknown",
        "message":{"role":"tool","tool_call_id":"old","content":"unknown"}
    })).await.unwrap();
    f.runtime.recover().await.unwrap();
    assert!(controls(&f).await.needs_review);
    let state = f.runtime.verification_state(session).await.unwrap();
    assert_eq!(state["unresolved_total"], 1);
    assert_eq!(state["unresolved"][0]["call_id"], old.call_id.to_string());
    assert!(f.runtime.resume(session, true).await.is_err());
}

#[tokio::test]
async fn read_batch_recovery_keeps_completed_results_and_interrupts_only_missing_reads() {
    let f = fixture(vec![], RuntimeSettings::default()).await;
    let message = calls(&[
        ("a", "file.read", json!({"path":"first"})),
        ("b", "file.list", json!({"path":"."})),
        ("c", "file.glob", json!({"pattern":"*"})),
        ("d", "git_diff", json!({"base":"HEAD~1"})),
    ])
    .1;
    let slots = call_slots(&message).unwrap();
    f.runtime
        .append(
            f.session,
            "model.response",
            json!({"purpose":"main","message":message,"call_slots":slots}),
        )
        .await
        .unwrap();
    for slot in &slots {
        f.runtime
            .append(
                f.session,
                "tool.started",
                json!({"call_id":slot.call_id,"generation":Uuid::new_v4()}),
            )
            .await
            .unwrap();
    }
    f.runtime
        .settle(
            f.session,
            &slots[0],
            ToolOutcome {
                status: "completed".into(),
                effect: "read".into(),
                result: json!({"code":"seen"}),
                artifacts: Vec::new(),
            },
            false,
            false,
        )
        .await
        .unwrap();
    f.runtime.recover().await.unwrap();
    f.runtime.reconcile_calls(f.session).await.unwrap();
    let history = events(&f).await;
    let results: Vec<_> = history.iter().filter(|e| e.kind == "tool.result").collect();
    assert_eq!(results.len(), slots.len());
    for (i, result) in results.iter().enumerate() {
        assert_eq!(result.event_id, slots[i].primary_result_event_id);
        assert_eq!(result.payload["effect"], "read");
        assert_eq!(
            result.payload["status"],
            if i == 0 { "completed" } else { "interrupted" }
        );
        let content: Value =
            serde_json::from_str(result.payload["message"]["content"].as_str().unwrap()).unwrap();
        assert_eq!(
            content["result"]["code"],
            if i == 0 { "seen" } else { "interrupted" }
        );
    }
    assert!(!controls(&f).await.needs_review);
    assert!(!history.iter().any(|e| e.kind == "tool.late_evidence"));
    assert!(f.mock.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn recovery_settles_all_slots_without_reexecution_and_preserves_unknown() {
    let f = fixture(vec![], RuntimeSettings::default()).await;
    let message = calls(&[
        (
            "a",
            "team.spawn",
            json!({"name":"scout","task":"Do not replay this fixture"}),
        ),
        ("b", "help", json!({})),
    ])
    .1;
    let slots = call_slots(&message).unwrap();
    assert_eq!(slots[0].name, "team.spawn");
    f.runtime
        .append(
            f.session,
            "model.response",
            json!({"purpose":"main","message":message,"call_slots":slots}),
        )
        .await
        .unwrap();
    f.runtime
        .append(
            f.session,
            "tool.started",
            json!({"call_id":slots[0].call_id,"generation":Uuid::new_v4()}),
        )
        .await
        .unwrap();
    let session = f.session;
    let run = Uuid::new_v4();
    f.runtime
        .db(move |s| s.create_run(session, run))
        .await
        .unwrap();
    f.runtime.recover().await.unwrap();
    f.runtime.recover().await.unwrap();
    let history = events(&f).await;
    let results: Vec<_> = history.iter().filter(|e| e.kind == "tool.result").collect();
    assert_eq!(results.len(), 2);
    assert_eq!(
        results
            .iter()
            .find(|e| e.event_id == slots[0].primary_result_event_id)
            .unwrap()
            .payload["effect"],
        "unknown"
    );
    assert_eq!(
        results
            .iter()
            .find(|e| e.event_id == slots[1].primary_result_event_id)
            .unwrap()
            .payload["effect"],
        "none"
    );
    assert!(controls(&f).await.needs_review);
    assert!(f.runtime.resume(f.session, true).await.is_err());
    f.runtime.activate();
    done(&f).await;
    assert!(f.mock.requests.lock().unwrap().is_empty());
    let primary = results[0].event_id;
    // A missing derived index entry must not hide the durable primary.
    rusqlite::Connection::open(f._temp.path().join("data/storage.sqlite3"))
        .unwrap()
        .execute(
            "DELETE FROM event_index WHERE event_id=?1",
            [primary.to_string()],
        )
        .unwrap();
    f.runtime
        .settle(
            f.session,
            &slots[0],
            synthetic("late_confirmation", "none"),
            false,
            false,
        )
        .await
        .unwrap();
    assert_eq!(
        events(&f)
            .await
            .iter()
            .filter(|e| e.kind == "tool.result")
            .count(),
        2
    );
    assert!(
        events(&f)
            .await
            .iter()
            .any(|e| e.kind == "tool.late_evidence")
    );
    assert!(events(&f).await.iter().any(|e| e.event_id == primary));
    assert!(controls(&f).await.needs_review);
}
#[tokio::test]
async fn format_failures_force_manual_and_help_does_not_clear_it() {
    let settings = RuntimeSettings {
        context_budget_tokens: Some(1_048_576),
        ..RuntimeSettings::default()
    };
    let f = fixture(
        vec![
            calls(&[
                ("bad1", "missing", json!({})),
                ("bad2", "missing", json!({})),
                ("bad3", "missing", json!({})),
                ("bad4", "missing", json!({})),
                ("bad5", "missing", json!({})),
                ("h", "help", json!({})),
            ]),
            calls(&[(
                "w",
                "file.write",
                json!({"path":"valid.txt","content":"ok","create_new":true}),
            )]),
            text("done"),
        ],
        settings,
    )
    .await;
    submit(&f).await;
    let help = waiting(&f, None).await;
    assert!(f.runtime.lock().sessions[&f.session].force_manual);
    f.runtime
        .approve(f.session, help, true, "help only".into())
        .await
        .unwrap();
    let write = waiting(&f, Some(help)).await;
    assert!(f.runtime.lock().sessions[&f.session].force_manual);
    assert!(
        !f.mock.requests.lock().unwrap()[1]["messages"][0]["content"]
            .as_str()
            .unwrap()
            .contains("Consecutive tool-layer failures:")
    );
    f.runtime
        .approve(f.session, write, true, "confirm valid frozen plan".into())
        .await
        .unwrap();
    done(&f).await;
    assert!(!f.runtime.lock().sessions[&f.session].force_manual);
    assert!(exists(f.workspace.join("valid.txt")).await);
    assert_eq!(
        events(&f)
            .await
            .iter()
            .filter(|e| e.kind == "tool.result" && e.payload["format_error"] == true)
            .count(),
        5
    );
    assert_eq!(
        events(&f)
            .await
            .iter()
            .filter(|e| e.kind == "tool.intent")
            .count(),
        2
    );
}
#[tokio::test]
async fn four_format_errors_do_not_escalate_and_valid_call_resets_streak() {
    let settings = RuntimeSettings {
        context_budget_tokens: Some(1_048_576),
        ..RuntimeSettings::default()
    };
    let f = fixture(
        vec![
            calls(&[
                ("bad1", "missing", json!({})),
                ("bad2", "missing", json!({})),
                ("bad3", "missing", json!({})),
                ("bad4", "missing", json!({})),
                ("read", "file.list", json!({"path":".","limit":1})),
                ("bad5", "missing", json!({})),
                ("bad6", "missing", json!({})),
                ("bad7", "missing", json!({})),
                ("bad8", "missing", json!({})),
            ]),
            calls(&[(
                "w",
                "file.write",
                json!({"path":"after-reset.txt","content":"ok","create_new":true}),
            )]),
            text("done"),
        ],
        settings,
    )
    .await;
    submit(&f).await;
    done(&f).await;
    assert!(exists(f.workspace.join("after-reset.txt")).await);
    let history = events(&f).await;
    assert!(!history.iter().any(|e| e.kind == "approval.requested"));
    assert!(!f.runtime.lock().sessions[&f.session].force_manual);
    assert_eq!(f.runtime.lock().sessions[&f.session].format_failures, 0);
    let state = f.runtime.state(f.session).await.unwrap();
    assert_eq!(state["approval_state"]["format_failures"], 0);
    assert_eq!(state["approval_state"]["force_manual"], false);
    assert_eq!(
        history
            .iter()
            .filter(|e| e.kind == "tool.result" && e.payload["format_error"] == true)
            .count(),
        8
    );
    assert_eq!(
        history
            .iter()
            .filter(|e| e.kind == "tool.result" && e.payload["format_streak_reset"] == true)
            .count(),
        2
    );
}

#[tokio::test]
async fn restart_does_not_restore_boundary_step_eligibility() {
    let f = fixture(vec![], RuntimeSettings::default()).await;
    f.runtime.stop(f.session, StopMode::Boundary).await.unwrap();
    f.runtime
        .submit(f.session, Uuid::new_v4(), "queued while stopped".into())
        .await
        .unwrap();
    let (events, _) = broadcast::channel(16);
    let second = RuntimeService::new(
        f.runtime.store.clone(),
        f.runtime.tools.clone(),
        f.runtime.provider.clone(),
        f.runtime.provider_config.clone(),
        RuntimeSettings::default(),
        events,
    );
    assert_ne!(second.generation, f.runtime.generation);
    second.recover().await.unwrap();
    second.activate();
    second.drain(Duration::from_secs(2)).await;
    assert!(second.lock().sessions[&f.session].owner.is_none());
    assert!(second.lock().sessions[&f.session].stop_after.is_none());
    assert!(f.mock.requests.lock().unwrap().is_empty());
    second.shutdown();
}
#[tokio::test]
async fn approval_deadline_denies_without_reviving_later() {
    let settings = RuntimeSettings {
        approval_timeout_seconds: 1,
        ..RuntimeSettings::default()
    };
    let f = fixture(
        vec![
            calls(&[(
                "w",
                "file.write",
                json!({"path":"expired.txt","content":"no","create_new":true}),
            )]),
            text("denied"),
        ],
        settings,
    )
    .await;
    set_fixture_read_only(&f).await;
    submit(&f).await;
    let id = waiting(&f, None).await;
    done(&f).await;
    assert!(
        f.runtime
            .approve(f.session, id, true, "late".into())
            .await
            .is_err()
    );
    assert!(!exists(f.workspace.join("expired.txt")).await);
}
#[test]
fn fixed_wire_aliases_are_injective_and_do_not_repair_bad_help_names() {
    for core in [
        "file.read",
        "file.write",
        "file.list",
        "file.glob",
        "file.search",
        "file.edit",
        "git_diff",
        "command.execute",
        "task.plan.get",
        "task.plan.set",
        "help",
    ] {
        assert_eq!(core_tool_name(wire_tool_name(core)), core);
        assert!(!wire_tool_name(core).contains('.'));
    }
    assert_eq!(
        decode_wire_arguments("help", json!({"names":["file_read"]})).unwrap(),
        json!({"names":["file.read"]})
    );
    assert_eq!(
        decode_wire_arguments("help", json!({"names":["task_plan_get"]})).unwrap(),
        json!({"names":["task.plan.get"]})
    );
    assert_eq!(
        decode_wire_arguments(
            "help",
            json!({"names":["file_glob","file_search","git_diff"]})
        )
        .unwrap(),
        json!({"names":["file.glob","file.search","git_diff"]})
    );
    assert!(decode_wire_arguments("help", json!({"names":["file.read"]})).is_err());
    assert!(decode_wire_arguments("help", json!({"names":["task.plan.get"]})).is_err());
    assert!(decode_wire_arguments("help", json!({"names":["missing"]})).is_err());
}
#[tokio::test]
async fn request_context_budget_reserves_declared_output_allowance() {
    assert_eq!(RuntimeSettings::default().context_budget_tokens, None);
    // Under Scheme A, an explicitly declared 128 KiB output reserve cannot fit
    // inside a 64 KiB total context budget.
    let too_small = RuntimeSettings {
        context_budget_tokens: Some(64 * 1024),
        ..RuntimeSettings::default()
    };
    let (blocked, ()) = fixture_profile_seeded_with_output(
        vec![text("unused")],
        too_small,
        Profile::OpenAi,
        128 * 1024,
        None,
        |_| (),
    )
    .await;
    submit(&blocked).await;
    done(&blocked).await;
    assert!(controls(&blocked).await.budget_exhausted);
    assert!(blocked.mock.requests.lock().unwrap().is_empty());

    // Providing 64 KiB input room plus the 128 KiB output reserve admits the request.
    let fitting = RuntimeSettings {
        context_budget_tokens: Some(192 * 1024),
        ..RuntimeSettings::default()
    };
    let (f, ()) = fixture_profile_seeded_with_output(
        vec![text("input accepted")],
        fitting,
        Profile::OpenAi,
        128 * 1024,
        None,
        |_| (),
    )
    .await;
    submit(&f).await;
    done(&f).await;
    assert!(!controls(&f).await.budget_exhausted);
    let requests = f.mock.requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0]["max_completion_tokens"], 128 * 1024);
}

#[tokio::test]
async fn none_budget_uses_one_million_model_window_for_large_input() {
    let f = fixture(
        vec![text("large input accepted")],
        RuntimeSettings::default(),
    )
    .await;
    f.runtime.activate();
    f.runtime
        .submit(f.session, Uuid::new_v4(), "x".repeat(40_000))
        .await
        .unwrap();
    done(&f).await;
    assert!(!controls(&f).await.budget_exhausted);
    assert_eq!(f.mock.requests.lock().unwrap().len(), 1);
    let state = f.runtime.state(f.session).await.unwrap();
    assert_eq!(state["usage"]["budget"]["context_window"], 1_000_000);
    assert_eq!(state["usage"]["budget"]["context_budget_tokens"], 1_000_000);
    assert!(state["usage"]["budget"]["configured_context_budget_tokens"].is_null());
    assert_eq!(
        state["usage"]["budget"]["context_budget_source"],
        "model_window"
    );
    assert_eq!(
        state["usage"]["budget"]["context_window_source"],
        "default_fallback"
    );
    assert_eq!(state["usage"]["budget"]["source"], "default_fallback");
    assert_eq!(state["usage"]["budget"]["max_output_tokens"], 128);
    assert_eq!(state["usage"]["budget"]["max_output_source"], "declared");
}

#[tokio::test]
async fn operator_cap_above_model_window_cannot_expand_the_window() {
    let settings = RuntimeSettings {
        context_budget_tokens: Some(2_000_000),
        ..RuntimeSettings::default()
    };
    let mut f = fixture(vec![text("must not run")], settings).await;
    let mut catalog = f.runtime.registry().catalog().clone();
    let model = catalog
        .providers
        .get_mut("legacy")
        .unwrap()
        .models
        .get_mut("default")
        .unwrap();
    model.legacy_context = false;
    model.context_window_source = crate::providers::catalog::ContextWindowSource::Declared;
    model.context_window = 128_000;
    let registry = Arc::new(
        ProviderRegistry::with_test_lookup(
            catalog,
            Arc::new(|_| Some("loopback-test-only".into())),
        )
        .unwrap(),
    );
    f.runtime = RuntimeService::new_configured(
        f.runtime.store.clone(),
        f.runtime.tools.clone(),
        registry,
        PromptSettings::default(),
        f.runtime.live_settings(),
        f.runtime.events.clone(),
    );
    f.runtime.recover().await.unwrap();
    f.runtime.hydrate(f.session).await.unwrap();
    f.runtime.bind_session_model(f.session).await.unwrap();
    f.runtime
        .append(
            f.session,
            "user.message",
            old_user_payload("中".repeat(277_500)),
        )
        .await
        .unwrap();
    f.runtime.activate();
    f.runtime
        .submit(f.session, Uuid::new_v4(), "over 128k window".into())
        .await
        .unwrap();
    done(&f).await;
    assert!(controls(&f).await.budget_exhausted);
    assert!(f.mock.requests.lock().unwrap().is_empty());
    assert!(events(&f).await.iter().any(|event| {
        event.kind == "run.finished" && event.payload["reason"] == "context_window_exceeded"
    }));
    let state = f.runtime.state(f.session).await.unwrap();
    assert_eq!(state["usage"]["budget"]["context_budget_tokens"], 128_000);
    assert_eq!(
        state["usage"]["budget"]["configured_context_budget_tokens"],
        2_000_000
    );
    assert_eq!(
        state["usage"]["budget"]["context_budget_source"],
        "model_window"
    );
}

#[tokio::test]
async fn interactive_tool_count_beyond_legacy_default_does_not_stop_the_run() {
    let f = fixture(Vec::new(), RuntimeSettings::default()).await;
    std::fs::write(f.workspace.join("report.txt"), "read without a count cap").unwrap();
    let (run, step) = admission_owner(&f).await;
    f.runtime
        .lock()
        .sessions
        .get_mut(&f.session)
        .unwrap()
        .owner
        .as_mut()
        .unwrap()
        .tools = 512;
    let slot = super::CallSlot {
        index: 0,
        provider_tool_id: "after-512".into(),
        call_id: Uuid::new_v4(),
        primary_result_event_id: Uuid::new_v4(),
        name: "file.read".into(),
        provider_tool_name: "file_read".into(),
        raw_arguments: json!({"path":"report.txt"}).to_string(),
    };
    f.runtime.call(f.session, run, &step, &slot).await.unwrap();
    assert!(!controls(&f).await.budget_exhausted);
    assert!(
        events(&f)
            .await
            .iter()
            .any(|event| event.kind == "tool.result" && event.payload["status"] == "completed")
    );
}

#[tokio::test]
async fn step_count_does_not_gate_begin_step() {
    let f = fixture(Vec::new(), RuntimeSettings::default()).await;
    let (run, _) = admission_owner(&f).await;
    {
        let mut coord = f.runtime.lock();
        let owner = coord
            .sessions
            .get_mut(&f.session)
            .unwrap()
            .owner
            .as_mut()
            .unwrap();
        owner.steps = 10_000;
        owner.step = None;
    }
    let step = f.runtime.begin_step(f.session, run).await.unwrap();
    assert_eq!(step.settings.max_steps, 0);
    assert!(!controls(&f).await.budget_exhausted);
}

#[tokio::test]
async fn retired_turn_wall_clock_does_not_stop_a_running_turn() {
    let f = fixture(
        vec![text("slow but complete")],
        RuntimeSettings {
            max_turn_seconds: 1,
            ..RuntimeSettings::default()
        },
    )
    .await;
    *f.mock.delay.lock().unwrap() = Some(Duration::from_millis(1_200));
    submit(&f).await;
    done(&f).await;
    assert_eq!(f.mock.requests.lock().unwrap().len(), 1);
    assert!(!controls(&f).await.budget_exhausted);
}

#[tokio::test]
async fn repeated_identical_tool_calls_get_advisory_reminders_without_blocking() {
    let mut replies = Vec::new();
    for index in 0..9 {
        let id = format!("same-{index}");
        replies.push(calls(&[(
            id.as_str(),
            "file.list",
            json!({"path":".","limit":1}),
        )]));
    }
    replies.push(text("done"));
    let f = fixture(replies, RuntimeSettings::default()).await;
    submit(&f).await;
    done(&f).await;
    let history = events(&f).await;
    let results: Vec<_> = history
        .iter()
        .filter(|event| event.kind == "tool.result")
        .collect();
    assert_eq!(results.len(), 9, "every repeated call still executed");
    assert!(
        results
            .iter()
            .all(|event| event.payload["status"] == "completed")
    );
    let reminders: Vec<_> = history
        .iter()
        .filter(|event| event.kind == "tool.repeat.reminder")
        .collect();
    assert_eq!(
        reminders
            .iter()
            .map(|event| event.payload["count"].as_u64().unwrap())
            .collect::<Vec<_>>(),
        vec![3, 5, 8]
    );
    assert!(reminders.iter().all(|event| {
        event.payload["advisory"] == true
            && event.payload["blocking"] == false
            && event.payload["tool"] == "file.list"
            && event.payload["timezone"] == "UTC"
    }));
    assert_eq!(
        history
            .iter()
            .find(|event| event.kind == "run.finished")
            .unwrap()
            .payload["status"],
        "completed"
    );
    assert_eq!(
        f.runtime.replay(f.session).await.unwrap()["replayable"],
        true
    );
    let requests = f.mock.requests.lock().unwrap();
    assert_eq!(requests.len(), 10);
    for index in [3usize, 5, 8] {
        assert!(
            requests[index]["messages"]
                .as_array()
                .unwrap()
                .iter()
                .any(|message| message["content"].as_str().is_some_and(|text| {
                    text.contains("source=system_reminder")
                        && text.contains("identical normalized arguments")
                        && text.contains("file_list")
                        && text.contains("advisory observation")
                })),
            "request {index} must see the advisory reminder"
        );
    }
}

#[tokio::test]
async fn direct_input_resets_repeated_tool_reminder_count() {
    let mut replies = Vec::new();
    for index in 0..4 {
        let id = format!("reset-{index}");
        replies.push(calls(&[(
            id.as_str(),
            "file.list",
            json!({"path":".","limit":1}),
        )]));
    }
    replies.push(text("done"));
    let f = fixture(replies, RuntimeSettings::default()).await;
    let gate = Arc::new(ModelAdmissionGate {
        entered: Notify::new(),
        release: Notify::new(),
    });
    *f.mock.hold_reply.lock().unwrap() = Some((2, gate.clone()));
    submit(&f).await;
    gate.entered.notified().await;
    // Deliver a direct input after the second request froze but before the
    // third identical call. The threshold must restart from one.
    f.runtime
        .submit(f.session, Uuid::new_v4(), "new direct input".into())
        .await
        .unwrap();
    gate.release.notify_one();
    done(&f).await;
    let reminders = events(&f)
        .await
        .into_iter()
        .filter(|event| event.kind == "tool.repeat.reminder")
        .count();
    assert_eq!(reminders, 0);
}

#[tokio::test]
async fn excluded_waiting_and_plan_tools_do_not_trigger_repeat_reminders() {
    let mut replies = Vec::new();
    for index in 0..3 {
        let id = format!("plan-{index}");
        replies.push(calls(&[(id.as_str(), "task.plan.get", json!({}))]));
    }
    replies.push(text("done"));
    let f = fixture(replies, RuntimeSettings::default()).await;
    submit(&f).await;
    done(&f).await;
    let history = events(&f).await;
    assert_eq!(
        history
            .iter()
            .filter(|event| event.kind == "tool.result")
            .count(),
        3
    );
    assert!(
        !history
            .iter()
            .any(|event| event.kind == "tool.repeat.reminder")
    );
}

#[tokio::test]
async fn exempt_tool_breaks_repeated_tool_streak() {
    let f = fixture(
        vec![
            calls(&[("one", "file.list", json!({"path":".","limit":1}))]),
            calls(&[("two", "file.list", json!({"path":".","limit":1}))]),
            calls(&[("break", "task.plan.get", json!({}))]),
            calls(&[("three", "file.list", json!({"path":".","limit":1}))]),
            calls(&[("four", "file.list", json!({"path":".","limit":1}))]),
            text("done"),
        ],
        RuntimeSettings::default(),
    )
    .await;
    submit(&f).await;
    done(&f).await;
    let history = events(&f).await;
    assert_eq!(
        history
            .iter()
            .filter(|event| event.kind == "tool.result")
            .count(),
        5
    );
    assert!(
        !history
            .iter()
            .any(|event| event.kind == "tool.repeat.reminder"),
        "an intervening exempt call must reset the streak"
    );
}

#[tokio::test]
async fn context_limit_blocks_before_model_without_truncation() {
    let settings = RuntimeSettings {
        context_budget_tokens: Some(32),
        compaction: crate::compaction::CompactionSettings {
            enabled: false,
            ..Default::default()
        },
        ..RuntimeSettings::default()
    };
    let f = fixture(vec![text("must not run")], settings).await;
    submit(&f).await;
    done(&f).await;
    assert!(controls(&f).await.budget_exhausted);
    assert!(f.mock.requests.lock().unwrap().is_empty());
    let history = events(&f).await;
    assert!(history.iter().any(|event| event.kind == "user.message"));
    assert!(history.iter().any(|event| {
        event.kind == "run.finished"
            && event.payload["reason"] == "context_input_budget_exceeded"
            && event.payload["context_block_reason"] == "compaction_disabled"
            && event.payload["context_input_limit_tokens"] == 0
            && event.payload["context_input_tokens"]
                .as_u64()
                .is_some_and(|n| n > 0)
    }));
    // Disabled compaction keeps the legacy M1 path: no snapshot, no summary,
    // no context_blocked audit, and no truncation was invented.
    assert!(
        history
            .iter()
            .all(|event| event.kind != "request.snapshot" && event.kind != "context.summary")
    );
    assert!(!history.iter().any(|event| event.kind == "audit.note"
        && event.payload["action"] == "context_blocked"));
}

mod approval_foundation;
mod audit_regressions;

#[tokio::test]
async fn state_projects_request_usage_and_context_budget_read_only() {
    let settings = RuntimeSettings {
        context_budget_tokens: Some(32768),
        ..RuntimeSettings::default()
    };
    let f = fixture(vec![text("usage fixture")], settings).await;

    // Before any turn the projection is empty and honest: no fabricated zeros,
    // no model window for an unbound session.
    let before = f.runtime.state(f.session).await.unwrap();
    assert_eq!(before["usage"]["requests"], 0);
    assert_eq!(before["usage"]["missing_usage"], 0);
    assert!(before["usage"]["totals"].is_null());
    assert!(before["usage"]["last"].is_null());
    assert_eq!(before["usage"]["steps"], json!([]));
    assert!(before["usage"]["budget"]["context_budget_tokens"].is_null());
    assert_eq!(
        before["usage"]["budget"]["configured_context_budget_tokens"],
        32768
    );
    assert_eq!(
        before["usage"]["budget"]["context_budget_source"],
        "unavailable"
    );
    assert!(before["usage"]["budget"]["context_window"].is_null());
    assert!(before["usage"]["budget"]["last_prompt_tokens"].is_null());
    assert!(before["usage"]["budget"]["remaining_context_tokens"].is_null());
    assert_eq!(before["usage"]["budget"]["source"], "unavailable");
    assert_eq!(
        before["usage"]["budget"]["context_window_source"],
        "unavailable"
    );
    assert!(before["usage"]["budget"]["max_output_tokens"].is_null());
    assert_eq!(
        before["usage"]["budget"]["max_output_source"],
        "unavailable"
    );

    submit(&f).await;
    done(&f).await;
    let state = f.runtime.state(f.session).await.unwrap();
    let usage = &state["usage"];
    assert_eq!(usage["requests"], 1);
    assert_eq!(usage["missing_usage"], 0);
    // The fixture mock reports {prompt:1, completion:1, total:2}.
    assert_eq!(usage["totals"]["prompt_tokens"], 1);
    assert_eq!(usage["totals"]["completion_tokens"], 1);
    assert_eq!(usage["totals"]["total_tokens"], 2);
    assert!(usage["totals"]["cached_tokens"].is_null());
    assert!(usage["totals"]["reasoning_tokens"].is_null());
    assert!(usage["totals"]["cache_hit_tokens"].is_null());
    let steps = usage["steps"].as_array().unwrap();
    assert_eq!(steps.len(), 1);
    assert_eq!(steps[0]["usage"]["total_tokens"], 2);
    assert_eq!(usage["last"]["seq"], steps[0]["seq"]);
    assert_eq!(usage["last"]["usage"]["prompt_tokens"], 1);
    assert!(usage["last"]["estimated_input_tokens"].as_u64().unwrap() > 0);
    // The legacy fixture catalog derives its window from the harness budget.
    assert_eq!(usage["budget"]["context_window"], 32768);
    assert_eq!(usage["budget"]["context_budget_tokens"], 32768);
    assert_eq!(usage["budget"]["configured_context_budget_tokens"], 32768);
    assert_eq!(usage["budget"]["context_budget_source"], "operator_cap");
    assert_eq!(usage["budget"]["source"], "legacy_harness_budget");
    assert_eq!(
        usage["budget"]["context_window_source"],
        "legacy_harness_budget"
    );
    assert_eq!(usage["budget"]["max_output_tokens"], 128);
    assert_eq!(usage["budget"]["max_output_source"], "declared");
    assert_eq!(usage["budget"]["last_prompt_tokens"], 1);
    assert_eq!(usage["budget"]["remaining_context_tokens"], 32767);

    // Observation is read-only: the same projection can be recomputed and the
    // journal gains no events.
    let events_before = events(&f).await.len();
    let again = f.runtime.state(f.session).await.unwrap();
    assert_eq!(again["usage"], state["usage"]);
    assert_eq!(events(&f).await.len(), events_before);
    assert!(
        !state["usage"]
            .to_string()
            .contains("Please perform this bounded test")
    );
}

fn collect_asset_refs(value: &Value, refs: &mut Vec<crate::journal::AssetRef>) {
    match value {
        Value::Object(map) => {
            if let (Some(sha256), Some(bytes)) = (
                map.get("sha256").and_then(Value::as_str),
                map.get("bytes").and_then(Value::as_u64),
            ) && sha256.len() == 64
            {
                refs.push(crate::journal::AssetRef {
                    sha256: sha256.into(),
                    bytes,
                });
            }
            for nested in map.values() {
                collect_asset_refs(nested, refs);
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_asset_refs(item, refs);
            }
        }
        _ => {}
    }
}

fn event_message(
    event: &JournalEvent,
    assets: &std::collections::BTreeMap<String, Vec<u8>>,
) -> Value {
    if let Some(message) = event.payload.get("message") {
        return message.clone();
    }
    let sha256 = event.payload["message_asset"]["sha256"].as_str().unwrap();
    serde_json::from_slice(&assets[sha256]).unwrap()
}

async fn journal_asset_map(f: &Fixture) -> std::collections::BTreeMap<String, Vec<u8>> {
    let mut queue = Vec::new();
    for event in events(f).await {
        collect_asset_refs(&event.payload, &mut queue);
    }
    // Replacement assets are referenced from inside the frozen plan asset, not
    // from the snapshot payload, so decode plans and enqueue their refs too.
    let mut assets = std::collections::BTreeMap::new();
    let mut seen = std::collections::BTreeSet::new();
    while let Some(reference) = queue.pop() {
        if !seen.insert(reference.sha256.clone()) {
            continue;
        }
        let bytes = f.runtime.store.lock().unwrap().read_asset(&reference).ok();
        if let Some(bytes) = &bytes
            && let Ok(plan) = crate::compaction::decode_plan(bytes)
        {
            queue.extend(
                plan.l1
                    .transforms
                    .iter()
                    .map(|transform| transform.replacement_asset.clone()),
            );
        }
        if let Some(bytes) = bytes {
            assets.insert(reference.sha256, bytes);
        }
    }
    assets
}

fn replay_with_assets(
    session: Uuid,
    history: &[JournalEvent],
    assets: std::collections::BTreeMap<String, Vec<u8>>,
) -> Result<Value, RpcError> {
    let read = move |reference: &crate::journal::AssetRef| {
        assets
            .get(&reference.sha256)
            .filter(|bytes| bytes.len() as u64 == reference.bytes)
            .cloned()
            .ok_or_else(|| RpcError::new(CONFLICT, "missing test asset"))
    };
    crate::projection::replay_events(session, history, &read)
}

#[tokio::test]
async fn l1_compacts_only_a_blocking_request_and_replays_exactly() {
    let f = fixture(
        vec![
            calls(&[(
                "call-1",
                "file.list",
                json!({"path":"entries1","limit":256}),
            )]),
            text("first done"),
            calls(&[(
                "call-2",
                "file.list",
                json!({"path":"entries2","limit":256}),
            )]),
            text("second done"),
        ],
        RuntimeSettings {
            context_budget_tokens: Some(45_000),
            compaction: crate::compaction::CompactionSettings {
                enabled: true,
                l2_enabled: false,
                l1_keep_recent_messages: 2,
                ..Default::default()
            },
            ..RuntimeSettings::default()
        },
    )
    .await;
    // file.read only returns a bounded preview, so use two large directory
    // listings to produce genuinely large inline tool results.
    for directory in ["entries1", "entries2"] {
        let path = f.workspace.join(directory);
        std::fs::create_dir(&path).unwrap();
        for index in 0..256 {
            let name = format!("{directory}-{index:04}-{}", "n".repeat(200));
            std::fs::write(path.join(name), b"").unwrap();
        }
    }
    submit(&f).await;
    done(&f).await;
    submit(&f).await;
    done(&f).await;
    assert!(!controls(&f).await.budget_exhausted);
    assert_eq!(f.mock.requests.lock().unwrap().len(), 4);

    let history = events(&f).await;
    let snapshots: Vec<_> = history
        .iter()
        .filter(|event| event.kind == "request.snapshot")
        .collect();
    assert_eq!(snapshots.len(), 4);
    assert!(
        history.iter().all(|event| event.kind != "context.summary")
            && snapshots
                .iter()
                .all(|event| event.payload["purpose"] == "main"),
        "L1 alone must not call the summary model"
    );
    assert_eq!(
        snapshots
            .iter()
            .map(|event| event.payload["projection_version"].as_u64().unwrap())
            .collect::<Vec<_>>(),
        vec![2, 2, 2, 3]
    );
    // A request that fits keeps the exact v2 schema: no plan fields appear.
    for snapshot in &snapshots[..3] {
        for field in [
            "context_plan_asset",
            "context_plan_sha256",
            "context_plan_format_version",
            "context_plan_summary",
            "context_estimate_before_tokens",
        ] {
            assert!(snapshot.payload.get(field).is_none(), "v2 grew {field}");
        }
    }
    let v3 = snapshots[3];
    assert_eq!(
        v3.payload["context_plan_format_version"],
        crate::compaction::PLAN_FORMAT_VERSION
    );
    assert_eq!(v3.payload["context_plan_summary"]["l1"]["transforms"], 1);
    assert!(
        v3.payload["context_estimate_before_tokens"]
            .as_u64()
            .unwrap()
            > v3.payload["context_estimate_tokens"].as_u64().unwrap()
    );
    assert_eq!(
        v3.payload["request_sha256"],
        v3.payload["request_body_asset"]["sha256"]
    );

    let assets = journal_asset_map(&f).await;
    let plan_sha = v3.payload["context_plan_asset"]["sha256"].as_str().unwrap();
    let plan = crate::compaction::decode_plan(&assets[plan_sha]).unwrap();
    assert_eq!(plan.l1.applied, 1);
    let transform = &plan.l1.transforms[0];
    assert_eq!(transform.kind, crate::compaction::KIND_TOOL_RESULT_REPLACE);
    assert_eq!(transform.strategy, crate::compaction::STRATEGY_HEAD_TAIL);
    let tool_results: Vec<_> = history
        .iter()
        .filter(|event| event.kind == "tool.result")
        .collect();
    assert_eq!(tool_results.len(), 2);
    assert_eq!(transform.target_event_id, tool_results[0].event_id);
    assert_eq!(transform.target_seq, tool_results[0].seq);
    assert_eq!(
        transform.call_id.to_string(),
        tool_results[0].payload["call_id"].as_str().unwrap()
    );
    // The journal keeps both original tool results verbatim; only the frozen
    // request body is transformed.
    for event in &tool_results {
        let message = event_message(event, &assets);
        let content = message["content"].as_str().unwrap();
        assert!(content.len() > 20000);
        assert!(!content.starts_with(crate::compaction::TRUNCATION_PREFIX));
    }

    let bodies = f.mock.requests.lock().unwrap().clone();
    let truncated_per_request: Vec<_> = bodies
        .iter()
        .map(|body| {
            body["messages"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|message| {
                    message["role"] == "tool"
                        && message["content"]
                            .as_str()
                            .unwrap_or("")
                            .starts_with(crate::compaction::TRUNCATION_PREFIX)
                })
                .count()
        })
        .collect();
    assert_eq!(truncated_per_request, vec![0, 0, 0, 1]);
    let truncated = bodies[3]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|message| {
            message["content"]
                .as_str()
                .unwrap_or("")
                .starts_with(crate::compaction::TRUNCATION_PREFIX)
        })
        .unwrap();
    assert_eq!(truncated["tool_call_id"], "call-1");

    let replay = f.runtime.replay(f.session).await.unwrap();
    assert_eq!(replay["replayable"], true);
    assert_eq!(replay["projection_versions"], json!([2, 3]));
    assert_eq!(replay["requests"].as_array().unwrap().len(), 4);
    assert!(
        replay["requests"]
            .as_array()
            .unwrap()
            .iter()
            .all(|entry| entry["matches"] == true)
    );

    // Any replacement or plan byte change is an explicit replay failure.
    assert_eq!(
        replay_with_assets(f.session, &history, assets.clone()).unwrap()["replayable"],
        true
    );
    let mut bad_replacement = assets.clone();
    bad_replacement.insert(
        transform.replacement_asset.sha256.clone(),
        b"not the frozen replacement".to_vec(),
    );
    assert!(replay_with_assets(f.session, &history, bad_replacement).is_err());
    let mut bad_plan = assets.clone();
    bad_plan.insert(plan_sha.to_owned(), b"{}".to_vec());
    assert!(replay_with_assets(f.session, &history, bad_plan).is_err());

    // Full export goes through the v3 closed schema, dependency closure and
    // replay verification, then proves the same rebuilt bodies.
}

#[tokio::test]
async fn l1_enabled_still_blocks_without_a_legal_transform_and_audits() {
    let settings = RuntimeSettings {
        context_budget_tokens: Some(32),
        compaction: crate::compaction::CompactionSettings {
            enabled: true,
            ..Default::default()
        },
        ..RuntimeSettings::default()
    };
    let f = fixture(vec![text("must not run")], settings).await;
    submit(&f).await;
    done(&f).await;
    assert!(controls(&f).await.budget_exhausted);
    assert!(f.mock.requests.lock().unwrap().is_empty());
    let history = events(&f).await;
    assert!(
        history
            .iter()
            .all(|event| event.kind != "request.snapshot" && event.kind != "context.summary")
    );
    let blocked = history
        .iter()
        .find(|event| event.kind == "audit.note" && event.payload["action"] == "context_blocked")
        .expect("blocked audit note");
    // L2 was considered but no legal coverage exists, so the static block
    // reason is explicit rather than the old L1-only diagnostic.
    assert_eq!(blocked.payload["reason"], "l2_no_legal_coverage");
    let state = f.runtime.state_window(f.session).await.unwrap();
    let run = &state["runs"][0];
    assert_eq!(run["context_block_reason"], blocked.payload["reason"]);
    assert_eq!(
        run["context_input_tokens"],
        blocked.payload["detail"]["pressure_input_tokens"]
    );
    assert!(run["context_input_tokens"].as_u64().is_some_and(|n| n > 0));
    assert_eq!(run["context_input_limit_tokens"], 0);
    assert_eq!(
        state["usage"]["compaction"]["history"][0]["outcome"],
        "blocked"
    );
    assert!(state["usage"]["budget"]["current_input_tokens"].is_null());
    assert!(
        blocked.payload["detail"]["before_body_bytes"]
            .as_u64()
            .unwrap()
            > 0
    );
}

#[tokio::test]
async fn harness_hot_prompt_applies_to_the_next_step_only() {
    let f = fixture(
        vec![
            calls(&[("call-1", "help", json!({"names":["file.read"]}))]),
            text("done"),
        ],
        RuntimeSettings::default(),
    )
    .await;
    let gate = Arc::new(ModelAdmissionGate {
        entered: Notify::new(),
        release: Notify::new(),
    });
    *f.runtime.model_admission_gate.lock().unwrap() = Some(gate.clone());
    submit(&f).await;
    gate.entered.notified().await;
    // Only the first attempt is gated; later steps must run normally.
    *f.runtime.model_admission_gate.lock().unwrap() = None;
    // The first step and its request snapshot are already frozen.
    f.runtime
        .install_prompt_settings(crate::prompts::PromptSettings {
            global: Some("HOT HARNESS PROMPT".into()),
            workspace: None,
        });
    gate.release.notify_one();
    done(&f).await;
    let bodies = f.mock.requests.lock().unwrap().clone();
    assert_eq!(bodies.len(), 2);
    let system = |body: &Value| {
        body["messages"][0]["content"]
            .as_str()
            .unwrap_or("")
            .to_owned()
    };
    assert!(!system(&bodies[0]).contains("HOT HARNESS PROMPT"));
    assert!(system(&bodies[1]).contains("HOT HARNESS PROMPT"));
    assert_eq!(
        f.runtime.configuration_status()["settings"]["empty_reply_limit"],
        json!(RuntimeSettings::default().empty_reply_limit)
    );
}

#[tokio::test]
async fn harness_hot_runtime_settings_gate_the_next_step() {
    let f = fixture(
        vec![
            calls(&[("call-1", "help", json!({"names":["file.read"]}))]),
            text("must not be reached"),
        ],
        RuntimeSettings::default(),
    )
    .await;
    let gate = Arc::new(ModelAdmissionGate {
        entered: Notify::new(),
        release: Notify::new(),
    });
    *f.runtime.model_admission_gate.lock().unwrap() = Some(gate.clone());
    submit(&f).await;
    gate.entered.notified().await;
    *f.runtime.model_admission_gate.lock().unwrap() = None;
    let mut settings = f.runtime.live_settings();
    settings.context_budget_tokens = Some(32);
    f.runtime.install_runtime_settings(settings);
    gate.release.notify_one();
    done(&f).await;
    // The frozen first step still ran; the next step observed the new budget
    // and was blocked before a second model request.
    assert_eq!(f.mock.requests.lock().unwrap().len(), 1);
    assert!(controls(&f).await.budget_exhausted);
    assert_eq!(
        f.runtime.configuration_status()["settings"]["context_budget_tokens"],
        json!(32)
    );
}

#[tokio::test]
async fn begin_step_freezes_runtime_and_prompts_from_one_generation() {
    let f = fixture(
        vec![
            calls(&[("call-1", "help", json!({"names":["file.read"]}))]),
            text("done"),
        ],
        RuntimeSettings::default(),
    )
    .await;
    let gate = Arc::new(SnapshotGate {
        entered: Notify::new(),
        release: Notify::new(),
    });
    *f.runtime.snapshot_gate.lock().unwrap() = Some(gate.clone());
    submit(&f).await;
    gate.entered.notified().await;
    *f.runtime.snapshot_gate.lock().unwrap() = None;
    // Inject a save in the admission/freeze window. The step already captured
    // one generation; only the next step may observe this configuration.
    let mut settings = f.runtime.live_settings();
    settings.empty_reply_limit = 7;
    f.runtime.install_configuration(
        settings,
        crate::prompts::PromptSettings {
            global: Some("NEW GENERATION PROMPT".into()),
            workspace: None,
        },
    );
    gate.release.notify_one();
    done(&f).await;
    let bodies = f.mock.requests.lock().unwrap().clone();
    assert_eq!(bodies.len(), 2);
    let system = |body: &Value| {
        body["messages"][0]["content"]
            .as_str()
            .unwrap_or("")
            .to_owned()
    };
    assert!(!system(&bodies[0]).contains("NEW GENERATION PROMPT"));
    assert!(system(&bodies[1]).contains("NEW GENERATION PROMPT"));
    assert_eq!(f.runtime.live_settings().empty_reply_limit, 7);
}

#[tokio::test]
async fn l2_summarizes_a_blocking_request_and_next_main_request_replays_as_v4() {
    let summary_json = json!({
        "goal": "SUMMARY_SECRET_BODY bounded continuation",
        "constraints": ["keep the frozen step"],
        "completed": [{"action":"seeded history","result_ref":"event:seed","unknown":false}],
        "open": ["finish the task"],
        "risks": ["none"],
        "next": ["answer with done"]
    });
    let summary_reply = text(&serde_json::to_string(&summary_json).unwrap());
    let f = fixture(
        vec![summary_reply, text("done")],
        RuntimeSettings {
            context_budget_tokens: Some(
                24000
                    + H06_TOOL_SCHEMA_BUDGET_DELTA
                    + H10_TOOL_SCHEMA_BUDGET_DELTA
                    + R01_TOOL_SCHEMA_BUDGET_DELTA
                    + DESCRIPTION_TOOL_SCHEMA_BUDGET_DELTA,
            ),
            compaction: crate::compaction::CompactionSettings {
                enabled: true,
                l1_keep_recent_messages: 2,
                ..Default::default()
            },
            ..RuntimeSettings::default()
        },
    )
    .await;
    f.runtime.hydrate(f.session).await.unwrap();
    f.runtime.bind_session_model(f.session).await.unwrap();
    // Four large legacy user messages make the original request overflow. The
    // last two are protected by the frozen keep=2 window, so only the oldest
    // three may be summarized.
    for _ in 0..4 {
        let message = json!({"role":"user","content":"old".repeat(12000)});
        f.runtime
            .append(
                f.session,
                "user.message",
                json!({"message":message,"input_id":Uuid::new_v4(),
                    "operation_id":Uuid::new_v4(),"step_id":Uuid::new_v4(),
                    "injected_at":now()}),
            )
            .await
            .unwrap();
    }
    f.runtime.activate();
    f.runtime
        .submit(f.session, Uuid::new_v4(), "newest small".into())
        .await
        .unwrap();
    done(&f).await;
    assert!(!controls(&f).await.budget_exhausted);

    let requests = f.mock.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 2, "one summary + one main request");
    let summary_request = &requests[0];
    assert!(
        summary_request.get("tools").is_none()
            || summary_request["tools"]
                .as_array()
                .is_some_and(Vec::is_empty),
        "summary request must not expose tools"
    );
    let summary_messages = summary_request["messages"].as_array().unwrap();
    assert_eq!(summary_messages.len(), 2);
    assert!(
        summary_messages[0]["content"]
            .as_str()
            .unwrap()
            .starts_with("You are producing a bounded")
    );
    assert!(
        summary_messages[1]["content"]
            .as_str()
            .unwrap()
            .contains(crate::compaction::L2_SUMMARY_INPUT_PREFIX)
    );

    let main_request = &requests[1];
    assert_eq!(main_request["messages"].as_array().unwrap().len(), 4);
    let summary_message = &main_request["messages"][1];
    assert_eq!(summary_message["role"], "assistant");
    assert_ne!(summary_message["role"], "system");
    assert_ne!(summary_message["role"], "user");
    assert_ne!(summary_message["role"], "developer");
    assert!(summary_message.get("tool_calls").is_none());
    assert!(
        summary_message["content"]
            .as_str()
            .unwrap()
            .starts_with(crate::compaction::L2_SUMMARY_PREFIX)
    );

    let history = events(&f).await;
    let snapshots: Vec<_> = history
        .iter()
        .filter(|event| event.kind == "request.snapshot")
        .collect();
    assert_eq!(snapshots.len(), 2);
    assert_eq!(snapshots[0].payload["purpose"], "context_summary");
    assert_eq!(snapshots[0].payload["projection_version"], 2);
    assert_eq!(snapshots[0].payload["context_event_ids"], json!([]));
    assert!(snapshots[0].payload.get("context_plan_asset").is_none());
    assert_eq!(snapshots[1].payload["purpose"], "main");
    assert_eq!(snapshots[1].payload["projection_version"], 4);
    assert_eq!(
        snapshots[1].payload["context_plan_format_version"],
        crate::compaction::PLAN_FORMAT_VERSION_V2
    );

    let assets = journal_asset_map(&f).await;
    let plan_sha = snapshots[1].payload["context_plan_asset"]["sha256"]
        .as_str()
        .unwrap();
    let plan = crate::compaction::decode_plan(&assets[plan_sha]).unwrap();
    let l2 = plan.l2.as_ref().unwrap();
    assert_eq!(l2.covered.count, 3);
    assert_eq!(l2.keep_recent_messages, 2);
    assert_eq!(l2.l1_keep_recent_messages, 2);
    assert_eq!(
        snapshots[1].payload["context_plan_summary"]["l2"]["covered"]["count"],
        3
    );
    let summary_asset = &l2.summary_asset;
    assert_eq!(
        assets[&summary_asset.sha256].len() as u64,
        summary_asset.bytes
    );
    assert!(
        std::str::from_utf8(&assets[&summary_asset.sha256])
            .unwrap()
            .contains("SUMMARY_SECRET_BODY")
    );
    // The summary body itself never enters the event payload.
    let summary_event = history
        .iter()
        .find(|event| event.kind == "context.summary")
        .expect("successful summary audit");
    let serialized = encode(&summary_event.payload).unwrap();
    let serialized_text = String::from_utf8(serialized).unwrap();
    assert!(!serialized_text.contains("SUMMARY_SECRET_BODY"));
    assert_eq!(summary_event.payload["status"], "ok");
    assert_eq!(summary_event.payload["mode"], "automatic");
    let cumulative = f.runtime.state(f.session).await.unwrap()["usage"]["cumulative"].clone();
    assert_eq!(cumulative["by_purpose"]["context_summary"], 1);
    assert_eq!(
        cumulative["requests"],
        f.mock.requests.lock().unwrap().len()
    );
    assert_eq!(
        summary_event.payload["summary_sha256"],
        summary_asset.sha256
    );
    assert_eq!(summary_event.payload["covered_count"], 3);
    assert!(
        summary_event.payload["usage"]["total_tokens"]
            .as_u64()
            .is_some()
    );
    assert!(!history.iter().any(
        |event| event.kind == "model.response" && event.payload["purpose"] == "context_summary"
    ));
    let history_json = String::from_utf8(encode(&history).unwrap()).unwrap();
    assert!(!history_json.contains("loopback-test-only"));
    assert!(!history_json.contains("SUMMARY_SECRET_BODY"));

    let replay = f.runtime.replay(f.session).await.unwrap();
    assert_eq!(replay["replayable"], true);
    assert_eq!(replay["projection_versions"], json!([2, 4]));
    assert!(
        replay["requests"]
            .as_array()
            .unwrap()
            .iter()
            .all(|entry| entry["matches"] == true)
    );
}

fn l2_reply(goal: &str) -> (u16, Value) {
    text(
        &serde_json::to_string(&json!({
            "goal": goal,
            "constraints": [],
            "completed": [],
            "open": [],
            "risks": [],
            "next": []
        }))
        .unwrap(),
    )
}

fn old_user_payload(content: String) -> Value {
    json!({"message":json!({"role":"user","content":content}),
        "input_id":Uuid::new_v4(),"operation_id":Uuid::new_v4(),
        "step_id":Uuid::new_v4(),"injected_at":now()})
}

#[tokio::test]
async fn proactive_l2_attempts_before_hard_gate_and_falls_back_if_summary_is_invalid() {
    async fn run(f: &Fixture) {
        f.runtime.hydrate(f.session).await.unwrap();
        f.runtime.bind_session_model(f.session).await.unwrap();
        for _ in 0..4 {
            f.runtime
                .append(
                    f.session,
                    "user.message",
                    old_user_payload("old".repeat(2_000)),
                )
                .await
                .unwrap();
        }
        f.runtime.activate();
        f.runtime
            .submit(f.session, Uuid::new_v4(), "newest small".into())
            .await
            .unwrap();
        done(f).await;
    }

    let baseline = fixture(vec![text("done")], RuntimeSettings::default()).await;
    run(&baseline).await;
    let baseline_history = events(&baseline).await;
    let main = baseline_history
        .iter()
        .find(|e| e.kind == "request.snapshot")
        .unwrap();
    assert_eq!(main.payload["projection_version"], 2);
    let hard_input = main.payload["context_estimate_tokens"].as_u64().unwrap() as usize - 128;

    for (mut replies, retries, expect_compacted) in [
        (vec![l2_reply("proactive")], 1, true),
        (vec![text("not JSON")], 0, false),
        (vec![text("{}"), l2_reply("recovered")], 1, true),
    ] {
        let cap = hard_input * 100 / 74;
        replies.push(text("done"));
        let expected_calls = replies.len();
        let f = fixture(
            replies,
            RuntimeSettings {
                model_retry_limit: retries,
                context_budget_tokens: Some(cap),
                compaction: crate::compaction::CompactionSettings {
                    l1_keep_recent_messages: 2,
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .await;
        run(&f).await;
        assert!(!controls(&f).await.budget_exhausted);
        {
            let requests = f.mock.requests.lock().unwrap();
            assert_eq!(requests.len(), expected_calls, "summary then main");
            if expected_calls == 3 {
                assert_eq!(requests[0], requests[1]);
            }
        }
        let history = events(&f).await;
        assert_eq!(
            history.iter().any(|e| e.kind == "context.summary"),
            expect_compacted
        );
        let main = history
            .iter()
            .rev()
            .find(|e| e.kind == "request.snapshot")
            .unwrap();
        assert_eq!(
            main.payload["projection_version"],
            if expect_compacted { 4 } else { 2 }
        );
        if expect_compacted {
            assert_eq!(
                f.runtime.replay(f.session).await.unwrap()["replayable"],
                true
            );
        }
    }
}

#[tokio::test]
async fn l2_frozen_l1_keep_eight_never_covers_the_recent_window() {
    let f = fixture(
        vec![l2_reply("keep-eight"), text("done")],
        RuntimeSettings {
            // Preserve the large-history L1/L2 boundary: raw remains over
            // budget after tool-description de-duplication; legal v4 fits.
            context_budget_tokens: Some(27_500),
            compaction: crate::compaction::CompactionSettings {
                enabled: true,
                l1_keep_recent_messages: 8,
                ..Default::default()
            },
            ..RuntimeSettings::default()
        },
    )
    .await;
    f.runtime.hydrate(f.session).await.unwrap();
    f.runtime.bind_session_model(f.session).await.unwrap();
    for content in [
        "old-large".repeat(5600),
        "old-large".repeat(5600),
        "small".into(),
        "small".into(),
        "small".into(),
        "small".into(),
        "small".into(),
        "small".into(),
        "small".into(),
        "small".into(),
    ] {
        f.runtime
            .append(
                f.session,
                "user.message",
                old_user_payload(content.to_string()),
            )
            .await
            .unwrap();
    }
    f.runtime.activate();
    f.runtime
        .submit(f.session, Uuid::new_v4(), "newest small".into())
        .await
        .unwrap();
    done(&f).await;

    let history = events(&f).await;
    let users: Vec<Uuid> = history
        .iter()
        .filter(|event| event.kind == "user.message")
        .map(|event| event.event_id)
        .collect();
    assert_eq!(users.len(), 11);
    let recent: std::collections::BTreeSet<Uuid> = users[3..].iter().copied().collect();
    let assets = journal_asset_map(&f).await;
    let snapshot = history
        .iter()
        .find(|event| event.kind == "request.snapshot" && event.payload["projection_version"] == 4)
        .expect("v4 snapshot");
    let plan_sha = snapshot.payload["context_plan_asset"]["sha256"]
        .as_str()
        .unwrap();
    let plan = crate::compaction::decode_plan(&assets[plan_sha]).unwrap();
    let l2 = plan.l2.as_ref().unwrap();
    assert_eq!(l2.l1_keep_recent_messages, 8);
    assert_eq!(l2.keep_recent_messages, 8);
    assert!(plan.gate.before_estimate_tokens > plan.gate.budget_tokens);
    assert!(plan.gate.after_estimate_tokens <= plan.gate.budget_tokens);
    assert!(l2.covered.count <= 3);
    for covered in &l2.covered.messages {
        assert!(
            !recent.contains(&covered.event_id),
            "covered the frozen recent window"
        );
    }
    let replay = f.runtime.replay(f.session).await.unwrap();
    assert_eq!(replay["projection_versions"], json!([2, 4]));
    assert_eq!(replay["replayable"], true);
}

#[tokio::test]
async fn l2_invalid_output_blocks_without_a_plan_or_main_snapshot() {
    let f = fixture(
        vec![text("not a JSON object"), text("still not JSON")],
        RuntimeSettings {
            context_budget_tokens: Some(24000),
            compaction: crate::compaction::CompactionSettings {
                enabled: true,
                l1_keep_recent_messages: 2,
                ..Default::default()
            },
            ..RuntimeSettings::default()
        },
    )
    .await;
    f.runtime.hydrate(f.session).await.unwrap();
    f.runtime.bind_session_model(f.session).await.unwrap();
    for _ in 0..4 {
        f.runtime
            .append(
                f.session,
                "user.message",
                old_user_payload("old".repeat(7500)),
            )
            .await
            .unwrap();
    }
    f.runtime.activate();
    f.runtime
        .submit(f.session, Uuid::new_v4(), "newest small".into())
        .await
        .unwrap();
    done(&f).await;
    assert!(controls(&f).await.budget_exhausted);
    {
        let requests = f.mock.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0], requests[1]);
    }
    let history = events(&f).await;
    assert_eq!(
        history
            .iter()
            .filter(|event| event.kind == "request.snapshot"
                && event.payload["purpose"] == "context_summary")
            .count(),
        2,
        "only summary attempts may exist"
    );
    assert!(history.iter().all(|event| event.kind != "context.summary"
        && !(event.kind == "request.snapshot" && event.payload["projection_version"] == 4)));
    let blocked = history
        .iter()
        .find(|event| event.kind == "audit.note" && event.payload["action"] == "context_blocked")
        .unwrap();
    assert_eq!(blocked.payload["reason"], "l2_summary_invalid_output");
    assert_eq!(blocked.payload["detail"]["l2"]["reason"], "invalid_json");
}

#[tokio::test]
async fn l2_provider_failure_blocks_without_retry_or_main_snapshot() {
    let f = fixture(
        vec![(500, json!({"error":"boom"})), text("must not run")],
        RuntimeSettings {
            context_budget_tokens: Some(24000),
            compaction: crate::compaction::CompactionSettings {
                enabled: true,
                l1_keep_recent_messages: 2,
                ..Default::default()
            },
            ..RuntimeSettings::default()
        },
    )
    .await;
    f.runtime.hydrate(f.session).await.unwrap();
    f.runtime.bind_session_model(f.session).await.unwrap();
    for _ in 0..4 {
        f.runtime
            .append(
                f.session,
                "user.message",
                old_user_payload("old".repeat(7500)),
            )
            .await
            .unwrap();
    }
    f.runtime.activate();
    f.runtime
        .submit(f.session, Uuid::new_v4(), "newest small".into())
        .await
        .unwrap();
    done(&f).await;
    assert_eq!(
        f.mock.requests.lock().unwrap().len(),
        1,
        "exactly one summary attempt, no retry"
    );
    let history = events(&f).await;
    assert!(history.iter().all(|event| event.kind != "context.summary"
        && !(event.kind == "request.snapshot" && event.payload["projection_version"] == 4)));
    let blocked = history
        .iter()
        .find(|event| event.kind == "audit.note" && event.payload["action"] == "context_blocked")
        .unwrap();
    assert_eq!(blocked.payload["reason"], "l2_summary_request_failed");
}

#[tokio::test]
async fn l2_provider_timeout_blocks_without_a_plan_or_retry() {
    let f = fixture(
        vec![l2_reply("must timeout"), text("must not run")],
        RuntimeSettings {
            context_budget_tokens: Some(24000),
            compaction: crate::compaction::CompactionSettings {
                enabled: true,
                l1_keep_recent_messages: 2,
                ..Default::default()
            },
            ..RuntimeSettings::default()
        },
    )
    .await;
    f.runtime.hydrate(f.session).await.unwrap();
    f.runtime.bind_session_model(f.session).await.unwrap();
    for _ in 0..4 {
        f.runtime
            .append(
                f.session,
                "user.message",
                old_user_payload("old".repeat(7500)),
            )
            .await
            .unwrap();
    }
    *f.mock.delay.lock().unwrap() = Some(Duration::from_millis(3500));
    f.runtime.activate();
    f.runtime
        .submit(f.session, Uuid::new_v4(), "newest small".into())
        .await
        .unwrap();
    done(&f).await;
    assert_eq!(
        f.mock.requests.lock().unwrap().len(),
        1,
        "timeout must not retry the summary request"
    );
    let history = events(&f).await;
    assert!(history.iter().all(|event| event.kind != "context.summary"
        && !(event.kind == "request.snapshot" && event.payload["projection_version"] == 4)));
    let blocked = history
        .iter()
        .find(|event| event.kind == "audit.note" && event.payload["action"] == "context_blocked")
        .unwrap();
    assert_eq!(blocked.payload["reason"], "l2_summary_request_failed");
}

#[tokio::test]
async fn l2_stop_immediately_cancels_the_summary_without_publishing() {
    let f = fixture(
        vec![l2_reply("cancelled"), text("must not run")],
        RuntimeSettings {
            context_budget_tokens: Some(24000),
            compaction: crate::compaction::CompactionSettings {
                enabled: true,
                l1_keep_recent_messages: 2,
                ..Default::default()
            },
            ..RuntimeSettings::default()
        },
    )
    .await;
    f.runtime.hydrate(f.session).await.unwrap();
    f.runtime.bind_session_model(f.session).await.unwrap();
    for _ in 0..4 {
        f.runtime
            .append(
                f.session,
                "user.message",
                old_user_payload("old".repeat(7500)),
            )
            .await
            .unwrap();
    }
    let gate = Arc::new(ModelAdmissionGate {
        entered: Notify::new(),
        release: Notify::new(),
    });
    *f.runtime.model_admission_gate.lock().unwrap() = Some(gate.clone());
    f.runtime.activate();
    f.runtime
        .submit(f.session, Uuid::new_v4(), "newest small".into())
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), gate.entered.notified())
        .await
        .unwrap();
    f.runtime
        .stop(f.session, StopMode::Immediate)
        .await
        .unwrap();
    gate.release.notify_one();
    done(&f).await;
    assert!(controls(&f).await.user_stopped);
    assert!(f.mock.requests.lock().unwrap().is_empty());
    let history = events(&f).await;
    assert!(history.iter().all(|event| event.kind != "context.summary"
        && !(event.kind == "request.snapshot"
            && (event.payload["purpose"] == "main" || event.payload["projection_version"] == 4))));
    assert!(history.iter().any(|event| event.kind == "control.stop"));
}

#[tokio::test]
async fn l2_uses_the_frozen_step_settings_despite_an_active_turn_save() {
    let f = fixture(
        vec![l2_reply("frozen settings"), text("done")],
        RuntimeSettings {
            context_budget_tokens: Some(
                24000
                    + H06_TOOL_SCHEMA_BUDGET_DELTA
                    + H10_TOOL_SCHEMA_BUDGET_DELTA
                    + R01_TOOL_SCHEMA_BUDGET_DELTA
                    + DESCRIPTION_TOOL_SCHEMA_BUDGET_DELTA,
            ),
            compaction: crate::compaction::CompactionSettings {
                enabled: true,
                l1_keep_recent_messages: 2,
                ..Default::default()
            },
            ..RuntimeSettings::default()
        },
    )
    .await;
    f.runtime.hydrate(f.session).await.unwrap();
    f.runtime.bind_session_model(f.session).await.unwrap();
    for _ in 0..4 {
        f.runtime
            .append(
                f.session,
                "user.message",
                old_user_payload("old".repeat(12000)),
            )
            .await
            .unwrap();
    }
    let gate = Arc::new(ModelAdmissionGate {
        entered: Notify::new(),
        release: Notify::new(),
    });
    *f.runtime.model_admission_gate.lock().unwrap() = Some(gate.clone());
    f.runtime.activate();
    f.runtime
        .submit(f.session, Uuid::new_v4(), "newest small".into())
        .await
        .unwrap();
    gate.entered.notified().await;
    // Only the summary call is gated; the main request must run normally.
    *f.runtime.model_admission_gate.lock().unwrap() = None;
    // A save while the summary request is in flight publishes a new generation
    // but this step keeps its old frozen keep/settings.
    f.runtime.install_runtime_settings(RuntimeSettings {
        context_budget_tokens: Some(60000),
        compaction: crate::compaction::CompactionSettings {
            enabled: true,
            l1_keep_recent_messages: 8,
            ..Default::default()
        },
        ..RuntimeSettings::default()
    });
    gate.release.notify_one();
    done(&f).await;
    let history = events(&f).await;
    let assets = journal_asset_map(&f).await;
    let snapshot = history
        .iter()
        .find(|event| event.kind == "request.snapshot" && event.payload["projection_version"] == 4)
        .unwrap();
    let plan_sha = snapshot.payload["context_plan_asset"]["sha256"]
        .as_str()
        .unwrap();
    let plan = crate::compaction::decode_plan(&assets[plan_sha]).unwrap();
    let l2 = plan.l2.as_ref().unwrap();
    assert_eq!(l2.keep_recent_messages, 2);
    assert_eq!(l2.l1_keep_recent_messages, 2);
    assert_eq!(f.runtime.live_settings().context_budget_tokens, Some(60000));
}

#[tokio::test]
async fn l1_plus_l2_plan_can_supersede_an_l1_target_and_replays() {
    let f = fixture(
        vec![
            calls(&[(
                "call-1",
                "file.list",
                json!({"path":"entries1","limit":256}),
            )]),
            text("first done"),
            calls(&[(
                "call-2",
                "file.list",
                json!({"path":"entries2","limit":256}),
            )]),
            text("second done"),
            l2_reply("l1-plus-l2"),
            text("third done"),
        ],
        RuntimeSettings {
            // Seed two large tool results before enabling compaction.
            context_budget_tokens: Some(300000),
            compaction: crate::compaction::CompactionSettings::default(),
            ..RuntimeSettings::default()
        },
    )
    .await;
    for directory in ["entries1", "entries2"] {
        let path = f.workspace.join(directory);
        std::fs::create_dir(&path).unwrap();
        for index in 0..256 {
            let name = format!("{directory}-{index:04}-{}", "n".repeat(200));
            std::fs::write(path.join(name), b"").unwrap();
        }
    }
    submit(&f).await;
    done(&f).await;
    submit(&f).await;
    done(&f).await;
    let initial_estimate = events(&f)
        .await
        .iter()
        .find(|event| event.kind == "request.snapshot" && event.payload["purpose"] == "main")
        .unwrap()
        .payload["context_estimate_tokens"]
        .as_u64()
        .unwrap() as usize;
    let recall_schema_tokens =
        crate::compaction::estimate_tokens(&encode(&super::recall_tools::definitions()).unwrap())
            as usize;
    f.runtime.install_runtime_settings(RuntimeSettings {
        // The first request freezes the real system, tools and estimator
        // overhead. Leave room for recall schemas and a short L2 summary,
        // while keeping the budget below the two L1 replacement windows.
        context_budget_tokens: Some(initial_estimate + recall_schema_tokens + 900),
        compaction: crate::compaction::CompactionSettings {
            enabled: true,
            l1_keep_recent_messages: 2,
            ..Default::default()
        },
        ..RuntimeSettings::default()
    });
    submit(&f).await;
    done(&f).await;
    assert!(!controls(&f).await.budget_exhausted);

    let history = events(&f).await;
    let snapshots: Vec<_> = history
        .iter()
        .filter(|event| event.kind == "request.snapshot")
        .collect();
    let v4 = snapshots
        .iter()
        .find(|event| event.payload["projection_version"] == 4)
        .unwrap_or_else(|| {
            panic!(
                "expected an L1+L2 v4 snapshot, versions={:?}",
                snapshots
                    .iter()
                    .map(|event| event.payload["projection_version"].clone())
                    .collect::<Vec<_>>()
            )
        });
    let assets = journal_asset_map(&f).await;
    let plan_sha = v4.payload["context_plan_asset"]["sha256"].as_str().unwrap();
    let plan = crate::compaction::decode_plan(&assets[plan_sha]).unwrap();
    assert!(plan.l1.applied > 0);
    let l2 = plan.l2.as_ref().unwrap();
    let targets: std::collections::BTreeSet<Uuid> = plan
        .l1
        .transforms
        .iter()
        .map(|transform| transform.target_event_id)
        .collect();
    assert!(
        l2.covered
            .messages
            .iter()
            .any(|covered| targets.contains(&covered.event_id)),
        "the automatic plan must cover at least one L1 transform target"
    );
    assert_eq!(l2.l1_keep_recent_messages, 2);

    // The rebuild applies L1 first (post-L1 coverage digest) then L2. Replay and
    // Full export must verify the same summary/digests and final body.
    let replay = f.runtime.replay(f.session).await.unwrap();
    assert_eq!(replay["replayable"], true);
    assert!(
        replay["projection_versions"]
            .as_array()
            .unwrap()
            .contains(&json!(4))
    );
    assert!(
        replay["requests"]
            .as_array()
            .unwrap()
            .iter()
            .all(|entry| entry["matches"] == true)
    );
}

#[tokio::test]
async fn l2_with_two_requests_succeeds_summary_then_main() {
    let f = fixture(
        vec![l2_reply("request budget two"), text("done")],
        RuntimeSettings {
            context_budget_tokens: Some(
                24000
                    + H06_TOOL_SCHEMA_BUDGET_DELTA
                    + H10_TOOL_SCHEMA_BUDGET_DELTA
                    + R01_TOOL_SCHEMA_BUDGET_DELTA
                    + DESCRIPTION_TOOL_SCHEMA_BUDGET_DELTA,
            ),
            compaction: crate::compaction::CompactionSettings {
                enabled: true,
                l1_keep_recent_messages: 2,
                ..Default::default()
            },
            ..RuntimeSettings::default()
        },
    )
    .await;
    f.runtime.hydrate(f.session).await.unwrap();
    f.runtime.bind_session_model(f.session).await.unwrap();
    for _ in 0..4 {
        f.runtime
            .append(
                f.session,
                "user.message",
                old_user_payload("old".repeat(12000)),
            )
            .await
            .unwrap();
    }
    f.runtime.activate();
    f.runtime
        .submit(f.session, Uuid::new_v4(), "newest small".into())
        .await
        .unwrap();
    done(&f).await;
    assert!(!controls(&f).await.budget_exhausted);
    assert_eq!(f.mock.requests.lock().unwrap().len(), 2);
    let history = events(&f).await;
    let versions: Vec<_> = history
        .iter()
        .filter(|event| event.kind == "request.snapshot")
        .map(|event| event.payload["projection_version"].as_u64().unwrap())
        .collect();
    assert_eq!(versions, vec![2, 4]);
    assert!(history.iter().any(|event| event.kind == "context.summary"));
    let replay = f.runtime.replay(f.session).await.unwrap();
    assert_eq!(replay["replayable"], true);
    assert_eq!(replay["projection_versions"], json!([2, 4]));
}

#[tokio::test]
async fn l2_summary_and_main_ignore_retired_request_limit() {
    let f = fixture(
        vec![l2_reply("retired request cap"), text("done")],
        RuntimeSettings {
            max_requests: 1,
            context_budget_tokens: Some(
                24000
                    + H06_TOOL_SCHEMA_BUDGET_DELTA
                    + H10_TOOL_SCHEMA_BUDGET_DELTA
                    + R01_TOOL_SCHEMA_BUDGET_DELTA
                    + DESCRIPTION_TOOL_SCHEMA_BUDGET_DELTA,
            ),
            compaction: crate::compaction::CompactionSettings {
                enabled: true,
                l1_keep_recent_messages: 2,
                ..Default::default()
            },
            ..RuntimeSettings::default()
        },
    )
    .await;
    f.runtime.hydrate(f.session).await.unwrap();
    f.runtime.bind_session_model(f.session).await.unwrap();
    for _ in 0..4 {
        f.runtime
            .append(
                f.session,
                "user.message",
                old_user_payload("old".repeat(12000)),
            )
            .await
            .unwrap();
    }
    f.runtime.activate();
    f.runtime
        .submit(f.session, Uuid::new_v4(), "newest small".into())
        .await
        .unwrap();
    done(&f).await;
    assert!(!controls(&f).await.budget_exhausted);
    assert_eq!(f.mock.requests.lock().unwrap().len(), 2);
    let history = events(&f).await;
    let versions: Vec<_> = history
        .iter()
        .filter(|event| event.kind == "request.snapshot")
        .map(|event| event.payload["projection_version"].as_u64().unwrap())
        .collect();
    assert_eq!(versions, vec![2, 4]);
    assert!(history.iter().any(|event| event.kind == "context.summary"));
}

#[tokio::test]
async fn manual_compact_replays_a_reused_tool_id_on_both_sides_of_the_checkpoint() {
    let list = || calls(&[("call_1", "file.list", json!({"path":".","limit":1}))]);
    let mut f = fixture(
        vec![
            list(),
            text("first"),
            list(),
            text("second"),
            l2_reply("saved first turn"),
            text("continued"),
        ],
        RuntimeSettings {
            compaction: crate::compaction::CompactionSettings {
                l1_keep_recent_messages: 3,
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .await;
    f.runtime.activate();
    for input in ["previous user notes ".repeat(300), "next".into()] {
        f.runtime
            .submit(f.session, Uuid::new_v4(), input)
            .await
            .unwrap();
        done(&f).await;
    }
    f.runtime.request_compact(f.session).await.unwrap();
    done(&f).await;
    let history = events(&f).await;
    let results: Vec<_> = history.iter().filter(|e| e.kind == "tool.result").collect();
    assert_eq!(results.len(), 2);
    assert_ne!(results[0].payload["call_id"], results[1].payload["call_id"]);
    let summary = history
        .iter()
        .find(|e| e.kind == "context.summary")
        .unwrap();
    let covered = summary.payload["covered_event_ids"].as_array().unwrap();
    assert!(covered.contains(&json!(results[0].event_id)));
    assert!(!covered.contains(&json!(results[1].event_id)));
    assert!(
        history
            .iter()
            .any(|e| e.kind == crate::projection::CHECKPOINT_KIND)
    );

    reopen_fixture(&mut f).await;
    submit(&f).await;
    done(&f).await;
    assert_eq!(
        f.runtime.replay(f.session).await.unwrap()["replayable"],
        true
    );
    let requests = f.mock.requests.lock().unwrap();
    assert_eq!(requests.len(), 6);
    let messages = &requests[5]["messages"];
    assert!(messages.to_string().contains("saved first turn"));
    assert_eq!(
        messages
            .as_array()
            .unwrap()
            .iter()
            .filter(|m| m["tool_call_id"] == "call_1")
            .count(),
        1
    );
}

#[tokio::test]
async fn manual_compact_forces_l2_on_a_fitting_request_and_replays_v4() {
    let f = fixture(
        vec![l2_reply("manual summary"), text("manual done")],
        RuntimeSettings {
            context_budget_tokens: Some(60000),
            compaction: crate::compaction::CompactionSettings {
                enabled: true,
                l1_keep_recent_messages: 2,
                ..Default::default()
            },
            ..RuntimeSettings::default()
        },
    )
    .await;
    f.runtime.hydrate(f.session).await.unwrap();
    f.runtime.bind_session_model(f.session).await.unwrap();
    for _ in 0..4 {
        f.runtime
            .append(
                f.session,
                "user.message",
                old_user_payload("old".repeat(2000)),
            )
            .await
            .unwrap();
    }
    f.runtime.activate();
    let queued = f.runtime.queue_compact(f.session).await.unwrap();
    assert_eq!(queued["queued"], true);
    assert_eq!(queued["pending"], true);
    assert_eq!(queued["already_queued"], false);
    let repeated = f.runtime.queue_compact(f.session).await.unwrap();
    assert_eq!(repeated["queued"], true);
    assert_eq!(repeated["already_queued"], true);

    f.runtime
        .submit(f.session, Uuid::new_v4(), "newest small".into())
        .await
        .unwrap();
    done(&f).await;
    assert!(!controls(&f).await.budget_exhausted);
    assert_eq!(f.mock.requests.lock().unwrap().len(), 2);
    let history = events(&f).await;
    let summary = history
        .iter()
        .find(|event| event.kind == "context.summary")
        .unwrap();
    assert_eq!(summary.payload["mode"], "manual");
    assert!(summary.payload["covered_count"].as_u64().unwrap() > 0);
    assert!(summary.payload.get("content").is_none());
    let versions: Vec<_> = history
        .iter()
        .filter(|event| event.kind == "request.snapshot")
        .map(|event| event.payload["projection_version"].as_u64().unwrap())
        .collect();
    assert_eq!(versions, vec![2, 4]);
    let replay = f.runtime.replay(f.session).await.unwrap();
    assert_eq!(replay["replayable"], true);
    assert_eq!(replay["projection_versions"], json!([2, 4]));
    let usage = f.runtime.state(f.session).await.unwrap()["usage"].clone();
    assert_eq!(usage["compaction"]["mode"], "manual");
    assert_eq!(usage["compaction"]["summary_requests"], 1);
    assert_eq!(usage["compaction"]["last_summary"]["mode"], "manual");
    assert_eq!(
        usage["compaction"]["last_summary"]["covered_count"],
        summary.payload["covered_count"]
    );
    assert_eq!(
        usage["compaction"]["last_summary"]["summary_asset"],
        summary.payload["summary_asset"]
    );
    // A subsequent request can prove its exact suffix from this committed summary.
    let anchor = history
        .iter()
        .find(|e| e.kind == "request.snapshot" && e.payload["projection_version"] == 4)
        .unwrap();
    let last: Uuid = serde_json::from_value(
        anchor.payload["context_plan_summary"]["l2"]["covered"]["last_event_id"].clone(),
    )
    .unwrap();
    let cutoff = history.iter().position(|e| e.event_id == last).unwrap();
    let live = crate::projection::live_model_history(&history);
    let mut ids = vec![anchor.event_id];
    ids.extend(
        history[cutoff + 1..]
            .iter()
            .filter(|e| live(e))
            .map(|e| e.event_id),
    );
    let mut next = anchor.clone();
    next.event_id = Uuid::new_v4();
    next.seq = (history.last().unwrap().seq.parse::<u64>().unwrap() + 1).to_string();
    next.payload[crate::projection::CHECKPOINT_FIELD] = json!(anchor.event_id);
    next.payload["context_event_ids"] = json!(ids);
    let store = f.runtime.store.lock().unwrap();
    let read = |r: &crate::journal::AssetRef| store.read_asset(r);
    let proof = crate::projection::context_checkpoint(&read, &history, &next)
        .unwrap()
        .unwrap();
    assert_eq!(proof.snapshot_id, anchor.event_id);
    assert!(
        proof.summaries[&proof.snapshot_id]
            .text
            .contains("manual summary")
    );
    next.payload["context_event_ids"]
        .as_array_mut()
        .unwrap()
        .pop();
    assert!(crate::projection::context_checkpoint(&read, &history, &next).is_err());
}

#[tokio::test]
async fn manual_compact_failure_falls_back_uncompressed_without_budget_exhaustion() {
    let f = fixture(
        vec![text("not valid summary json"), text("fallback done")],
        RuntimeSettings {
            model_retry_limit: 0,
            context_budget_tokens: Some(60000),
            compaction: crate::compaction::CompactionSettings {
                enabled: true,
                l1_keep_recent_messages: 2,
                ..Default::default()
            },
            ..RuntimeSettings::default()
        },
    )
    .await;
    f.runtime.hydrate(f.session).await.unwrap();
    f.runtime.bind_session_model(f.session).await.unwrap();
    for _ in 0..4 {
        f.runtime
            .append(
                f.session,
                "user.message",
                old_user_payload("old".repeat(2000)),
            )
            .await
            .unwrap();
    }
    f.runtime.activate();
    f.runtime.queue_compact(f.session).await.unwrap();
    f.runtime
        .submit(f.session, Uuid::new_v4(), "newest small".into())
        .await
        .unwrap();
    done(&f).await;
    let history = events(&f).await;
    assert!(!controls(&f).await.budget_exhausted);
    assert_eq!(f.mock.requests.lock().unwrap().len(), 2);
    assert!(
        history.iter().all(
            |event| event.kind != "context.summary" && event.payload["projection_version"] != 4
        )
    );
    let failed = history
        .iter()
        .find(|event| {
            event.kind == "audit.note" && event.payload["action"] == "manual_compact_failed"
        })
        .unwrap();
    assert_eq!(failed.payload["reason"], "l2_summary_invalid_output");
    assert!(history.iter().any(|event| event.kind == "model.response"
        && event.payload["message"]["content"] == "fallback done"));
}

#[tokio::test]
async fn queued_manual_compact_failure_retains_its_mode_when_blocked() {
    let f = fixture(
        vec![text("not valid summary json"), text("unused")],
        RuntimeSettings {
            model_retry_limit: 0,
            context_budget_tokens: Some(24000),
            compaction: crate::compaction::CompactionSettings {
                enabled: true,
                l1_keep_recent_messages: 2,
                ..Default::default()
            },
            ..RuntimeSettings::default()
        },
    )
    .await;
    f.runtime.hydrate(f.session).await.unwrap();
    f.runtime.bind_session_model(f.session).await.unwrap();
    for _ in 0..4 {
        f.runtime
            .append(
                f.session,
                "user.message",
                old_user_payload("old".repeat(7500)),
            )
            .await
            .unwrap();
    }
    f.runtime.activate();
    f.runtime.queue_compact(f.session).await.unwrap();
    f.runtime
        .submit(f.session, Uuid::new_v4(), "newest small".into())
        .await
        .unwrap();
    done(&f).await;
    assert!(controls(&f).await.budget_exhausted);
    assert_eq!(f.mock.requests.lock().unwrap().len(), 1);
    let history = events(&f).await;
    assert!(
        history
            .iter()
            .all(|event| event.kind != "context.summary" && event.kind != "model.response")
    );
    let blocked = history
        .iter()
        .find(|event| event.kind == "audit.note" && event.payload["action"] == "context_blocked")
        .unwrap();
    assert_eq!(blocked.payload["reason"], "l2_summary_invalid_output");
    let finished = history
        .iter()
        .find(|event| event.kind == "run.finished")
        .unwrap();
    let state = f.runtime.state_window(f.session).await.unwrap();
    let rows = state["usage"]["compaction"]["history"].as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["mode"], "manual");
    assert_eq!(rows[0]["trigger"], "manual");
    assert_eq!(rows[0]["outcome"], "blocked");
    assert_eq!(rows[0]["run_id"], finished.payload["run_id"]);
}

#[tokio::test]
async fn l2_disabled_blocks_an_automatic_request_after_l1_without_a_summary_call() {
    let settings = RuntimeSettings {
        context_budget_tokens: Some(32),
        compaction: crate::compaction::CompactionSettings {
            enabled: true,
            l2_enabled: false,
            ..Default::default()
        },
        ..RuntimeSettings::default()
    };
    let f = fixture(vec![text("must not run")], settings).await;
    submit(&f).await;
    done(&f).await;
    assert!(controls(&f).await.budget_exhausted);
    assert!(f.mock.requests.lock().unwrap().is_empty());
    let history = events(&f).await;
    assert!(
        history
            .iter()
            .all(|event| event.kind != "request.snapshot" && event.kind != "context.summary")
    );
    let blocked = history
        .iter()
        .find(|event| event.kind == "audit.note" && event.payload["action"] == "context_blocked")
        .unwrap();
    assert_eq!(blocked.payload["reason"], "l2_disabled");
    assert_eq!(blocked.payload["detail"]["l2"]["stage"], "disabled");
}

#[tokio::test]
async fn l1_disabled_l2_enabled_auto_summarizes_directly_with_l1_applied_zero() {
    let f = fixture(
        vec![l2_reply("direct summary"), text("direct done")],
        RuntimeSettings {
            context_budget_tokens: Some(
                24000
                    + H06_TOOL_SCHEMA_BUDGET_DELTA
                    + H10_TOOL_SCHEMA_BUDGET_DELTA
                    + R01_TOOL_SCHEMA_BUDGET_DELTA
                    + DESCRIPTION_TOOL_SCHEMA_BUDGET_DELTA,
            ),
            compaction: crate::compaction::CompactionSettings {
                enabled: true,
                l1_enabled: false,
                l2_enabled: true,
                l1_keep_recent_messages: 2,
                ..Default::default()
            },
            ..RuntimeSettings::default()
        },
    )
    .await;
    f.runtime.hydrate(f.session).await.unwrap();
    f.runtime.bind_session_model(f.session).await.unwrap();
    for _ in 0..4 {
        f.runtime
            .append(
                f.session,
                "user.message",
                old_user_payload("old".repeat(12000)),
            )
            .await
            .unwrap();
    }
    submit(&f).await;
    done(&f).await;
    assert!(!controls(&f).await.budget_exhausted);
    assert_eq!(f.mock.requests.lock().unwrap().len(), 2);
    let history = events(&f).await;
    let snapshots: Vec<_> = history
        .iter()
        .filter(|event| event.kind == "request.snapshot")
        .collect();
    assert_eq!(snapshots.len(), 2);
    assert_eq!(snapshots[0].payload["purpose"], "context_summary");
    assert_eq!(snapshots[1].payload["projection_version"], 4);
    assert_eq!(
        snapshots[1].payload["context_plan_summary"]["l1"]["transforms"],
        0
    );
    assert_eq!(
        snapshots[1].payload["context_plan_summary"]["l2"]["covered"]["count"],
        3
    );
    assert!(
        history
            .iter()
            .any(|event| event.kind == "context.summary" && event.payload["mode"] == "automatic")
    );
    let replay = f.runtime.replay(f.session).await.unwrap();
    assert_eq!(replay["replayable"], true);
    assert_eq!(replay["projection_versions"], json!([2, 4]));
}

#[tokio::test]
async fn both_compaction_switches_off_never_summarize_or_transform() {
    let settings = RuntimeSettings {
        context_budget_tokens: Some(32),
        compaction: crate::compaction::CompactionSettings {
            enabled: true,
            l1_enabled: false,
            l2_enabled: false,
            ..Default::default()
        },
        ..RuntimeSettings::default()
    };
    let f = fixture(vec![text("must not run")], settings).await;
    submit(&f).await;
    done(&f).await;
    assert!(controls(&f).await.budget_exhausted);
    assert!(f.mock.requests.lock().unwrap().is_empty());
    let history = events(&f).await;
    assert!(
        history
            .iter()
            .all(|event| event.kind != "request.snapshot" && event.kind != "context.summary")
    );
}

#[tokio::test]
async fn manual_compact_with_l2_disabled_falls_back_without_a_summary_request() {
    let f = fixture(
        vec![text("main only")],
        RuntimeSettings {
            context_budget_tokens: Some(60000),
            compaction: crate::compaction::CompactionSettings {
                enabled: true,
                l2_enabled: false,
                l1_keep_recent_messages: 2,
                ..Default::default()
            },
            ..RuntimeSettings::default()
        },
    )
    .await;
    f.runtime.hydrate(f.session).await.unwrap();
    f.runtime.bind_session_model(f.session).await.unwrap();
    for _ in 0..4 {
        f.runtime
            .append(
                f.session,
                "user.message",
                old_user_payload("old".repeat(2000)),
            )
            .await
            .unwrap();
    }
    f.runtime.activate();
    f.runtime.queue_compact(f.session).await.unwrap();
    f.runtime
        .submit(f.session, Uuid::new_v4(), "newest small".into())
        .await
        .unwrap();
    done(&f).await;
    assert!(!controls(&f).await.budget_exhausted);
    assert_eq!(f.mock.requests.lock().unwrap().len(), 1);
    let history = events(&f).await;
    assert!(
        history.iter().all(|event| event.kind != "context.summary"
            && event.payload["purpose"] != "context_summary")
    );
    let failed = history
        .iter()
        .find(|event| {
            event.kind == "audit.note" && event.payload["action"] == "manual_compact_failed"
        })
        .unwrap();
    assert_eq!(failed.payload["reason"], "l2_disabled");
    let state = f.runtime.state_window(f.session).await.unwrap();
    let compaction = &state["usage"]["compaction"];
    assert_eq!(compaction["manual_pending"], false);
    assert_eq!(compaction["history"][0]["reason"], "l2_disabled");
    assert_eq!(compaction["history"][0]["outcome"], "skipped");
    let main = history
        .iter()
        .find(|event| event.kind == "request.snapshot" && event.payload["purpose"] == "main")
        .unwrap();
    assert_eq!(main.payload["projection_version"], 2);
}

#[tokio::test]
async fn manual_compact_over_budget_with_l2_disabled_blocks_without_a_summary_call() {
    let f = fixture(
        vec![text("must not run")],
        RuntimeSettings {
            context_budget_tokens: Some(24000),
            compaction: crate::compaction::CompactionSettings {
                enabled: true,
                l2_enabled: false,
                l1_keep_recent_messages: 2,
                ..Default::default()
            },
            ..RuntimeSettings::default()
        },
    )
    .await;
    f.runtime.hydrate(f.session).await.unwrap();
    f.runtime.bind_session_model(f.session).await.unwrap();
    for _ in 0..4 {
        f.runtime
            .append(
                f.session,
                "user.message",
                old_user_payload("old".repeat(7500)),
            )
            .await
            .unwrap();
    }
    f.runtime.activate();
    f.runtime.queue_compact(f.session).await.unwrap();
    f.runtime
        .submit(f.session, Uuid::new_v4(), "newest small".into())
        .await
        .unwrap();
    done(&f).await;
    assert!(controls(&f).await.budget_exhausted);
    assert!(f.mock.requests.lock().unwrap().is_empty());
    let history = events(&f).await;
    assert!(
        history.iter().all(|event| event.kind != "context.summary"
            && event.payload["purpose"] != "context_summary")
    );
    let blocked = history
        .iter()
        .find(|event| event.kind == "audit.note" && event.payload["action"] == "context_blocked")
        .unwrap();
    assert_eq!(blocked.payload["reason"], "l2_disabled");
    let state = f.runtime.state_window(f.session).await.unwrap();
    let rows = state["usage"]["compaction"]["history"].as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["mode"], "manual");
    assert_eq!(rows[0]["outcome"], "blocked");
}

#[path = "plan_tools.rs"]
mod plan_tools_tests;
#[path = "search_tools.rs"]
mod search_tools_tests;
#[path = "web_read_tools.rs"]
mod web_read_tools_tests;

fn team_read_only_from_history(history: &[JournalEvent]) -> Result<bool, RpcError> {
    team_read_only_from_history_with_unconsumed(history, &[])
}

fn team_read_only_from_history_with_unconsumed(
    history: &[JournalEvent],
    unconsumed: &[Uuid],
) -> Result<bool, RpcError> {
    let consumed = history
        .iter()
        .map(|event| event.event_id)
        .filter(|id| !unconsumed.contains(id))
        .collect();
    let mut authority = TeamInputAuthority::with_consumed(consumed);
    for event in history {
        authority.observe(event)?;
    }
    Ok(authority.read_only())
}

#[test]
fn team_read_only_history_matrix_is_fail_closed() {
    fn event(payload: Value) -> JournalEvent {
        JournalEvent {
            schema_version: 2,
            event_id: Uuid::new_v4(),
            session_id: Uuid::new_v4(),
            seq: "2".into(),
            kind: "user.message".into(),
            created_at: "2026-01-01T00:00:00Z".into(),
            payload,
            checksum: None,
        }
    }
    let step_a = Uuid::new_v4();
    let step_b = Uuid::new_v4();
    let direct = |step: Uuid| json!({"rendering_version":1,"origin":"user","step_id":step});
    let team = |step: Uuid| {
        let leader = Uuid::new_v4();
        json!({"rendering_version":1,"origin":"team_message","step_id":step,
        "team_message":{
            "message_id":Uuid::new_v4(),
            "team_id":Uuid::new_v4(),
            "member_id":leader,
            "sender_member_id":Uuid::new_v4(),
            "recipient_member_id":leader,
            "role":"assistant",
            "source_sha256":"a".repeat(64)
        }})
    };
    let team_with = |step: Uuid, metadata: Value| {
        json!({"rendering_version":1,"origin":"team_message","step_id":step,
            "team_message":metadata})
    };
    assert!(!team_read_only_from_history(&[]).unwrap());
    assert!(!team_read_only_from_history(&[event(json!({"message":{}}))]).unwrap());
    assert!(team_read_only_from_history(&[event(team(step_a))]).unwrap());
    assert!(!team_read_only_from_history(&[event(team(step_a)), event(direct(step_a))]).unwrap());
    assert!(
        !team_read_only_from_history(&[event(direct(step_a)), event(team(step_b))]).unwrap(),
        "a direct batch latches authority for later team-only batches"
    );
    assert!(!team_read_only_from_history(&[event(team(step_a)), event(direct(step_b))]).unwrap());
    assert!(
        !team_read_only_from_history(&[event(team(step_a)), event(json!({"message":{}}))]).unwrap()
    );
    assert!(
        team_read_only_from_history(&[event(json!({
            "rendering_version":1,"origin":"operator_verification","step_id":step_a
        }))])
        .is_ok_and(|value| !value)
    );
    let leader = Uuid::new_v4();
    let valid_meta = || {
        json!({"message_id":Uuid::new_v4(),"team_id":Uuid::new_v4(),
            "member_id":leader,"sender_member_id":Uuid::new_v4(),
            "recipient_member_id":leader,"role":"assistant",
            "source_sha256":"a".repeat(64)})
    };
    let bad_team = |step: Uuid, mutate: &dyn Fn(&mut Value)| {
        let mut metadata = valid_meta();
        mutate(&mut metadata);
        team_with(step, metadata)
    };
    let manual_meta = || {
        json!({"manual_notice_version":1,"producer":"manual_member_invoke",
            "completion_id":Uuid::new_v4(),"team_id":Uuid::new_v4(),
            "member_id":Uuid::new_v4(),"run_id":Uuid::new_v4(),"task_id":Uuid::new_v4(),
            "attempt":1,"status":"completed","source_sha256":"a".repeat(64)})
    };
    let manual_with = |step: Uuid, metadata: Value| {
        json!({"rendering_version":1,"origin":"team_manual_completion","step_id":step,
            "team_manual_completion":metadata})
    };
    assert!(team_read_only_from_history(&[event(manual_with(step_a, manual_meta()))]).unwrap());
    let bad_manual = |step: Uuid, mutate: &dyn Fn(&mut Value)| {
        let mut metadata = manual_meta();
        mutate(&mut metadata);
        manual_with(step, metadata)
    };
    for bad in [
        json!({"rendering_version":1,"step_id":step_a}),
        json!({"rendering_version":1,"origin":"team_message"}),
        json!({"rendering_version":1,"origin":"team_message","step_id":step_a}),
        json!({"rendering_version":1,"origin":"team_message","step_id":step_a,"team_message":null}),
        json!({"rendering_version":1,"origin":"user","step_id":step_a,"team_message":{}}),
        json!({"rendering_version":1,"origin":"other","step_id":step_a}),
        json!({"rendering_version":1,"origin":"team_completion","step_id":step_a}),
        json!({"origin":"team_completion"}),
        json!({"origin":"team_completion","team_completion":{}}),
        json!({"rendering_version":1,"origin":"user","step_id":step_a,"team_completion":{}}),
        json!({"rendering_version":1,"origin":"user"}),
        json!({"team_message":{}}),
        json!({"origin":"team_message"}),
        json!({"rendering_version":2,"origin":"user","step_id":step_a}),
        team_with(step_a, json!({})),
        bad_team(step_a, &|value| {
            value.as_object_mut().unwrap().remove("source_sha256");
        }),
        bad_team(step_a, &|value| value["role"] = json!("user")),
        bad_team(step_a, &|value| value["member_id"] = json!(Uuid::new_v4())),
        bad_team(step_a, &|value| {
            value["recipient_member_id"] = json!("not-a-uuid")
        }),
        bad_team(step_a, &|value| value["source_sha256"] = json!("ABC")),
        json!({"origin":"team_manual_completion"}),
        json!({"rendering_version":1,"origin":"team_manual_completion","step_id":step_a}),
        json!({"rendering_version":1,"origin":"team_manual_completion","step_id":step_a,"team_completion":{}}),
        json!({"rendering_version":1,"origin":"team_manual_completion","step_id":step_a,"team_message":{}}),
        json!({"rendering_version":1,"origin":"user","step_id":step_a,"team_manual_completion":{}}),
        bad_manual(step_a, &|value| value["manual_notice_version"] = json!(2)),
        bad_manual(step_a, &|value| value["producer"] = json!("automatic")),
        bad_manual(step_a, &|value| value["attempt"] = json!(2)),
        bad_manual(step_a, &|value| value["dispatch_id"] = Value::Null),
    ] {
        assert!(team_read_only_from_history(&[event(bad)]).is_err());
    }
}

#[test]
fn team_read_only_history_uses_consumed_snapshot_not_event_step() {
    fn event(payload: Value) -> JournalEvent {
        JournalEvent {
            schema_version: 2,
            event_id: Uuid::new_v4(),
            session_id: Uuid::new_v4(),
            seq: "2".into(),
            kind: "user.message".into(),
            created_at: "2026-01-01T00:00:00Z".into(),
            payload,
            checksum: None,
        }
    }
    let session = Uuid::new_v4();
    let direct_id = Uuid::new_v4();
    let team_id = Uuid::new_v4();
    let direct_step = Uuid::new_v4();
    let team_step = Uuid::new_v4();
    let leader = Uuid::new_v4();
    let mut direct = event(json!({
        "rendering_version":1,"origin":"user","step_id":direct_step
    }));
    direct.event_id = direct_id;
    direct.session_id = session;
    let mut team = event(json!({
        "rendering_version":1,"origin":"team_message","step_id":team_step,
        "team_message":{
            "message_id":Uuid::new_v4(),"team_id":Uuid::new_v4(),"member_id":leader,
            "sender_member_id":Uuid::new_v4(),"recipient_member_id":leader,
            "role":"assistant","source_sha256":"a".repeat(64)
        }
    }));
    team.event_id = team_id;
    team.session_id = session;
    let mut snapshot = event(json!({
        "purpose":"main","input_ids":[direct_id,team_id]
    }));
    snapshot.kind = "request.snapshot".into();
    snapshot.event_id = Uuid::new_v4();
    snapshot.session_id = session;

    assert!(
        !team_read_only_from_history(&[direct.clone(), team.clone(), snapshot]).unwrap(),
        "the consumed mixed batch must unlock even though the team event has the later step id"
    );
    // Histories without a usable main snapshot latch direct authority by
    // direct-event presence; team-only histories remain read-only.
    assert!(!team_read_only_from_history(&[direct, team]).unwrap());
}

#[test]
fn team_read_only_latches_consumed_direct_and_keeps_snapshot_histories_fail_closed() {
    fn event(kind: &str, id: Uuid, payload: Value) -> JournalEvent {
        JournalEvent {
            schema_version: 2,
            event_id: id,
            session_id: Uuid::new_v4(),
            seq: "2".into(),
            kind: kind.into(),
            created_at: "2026-01-01T00:00:00Z".into(),
            payload,
            checksum: None,
        }
    }
    let direct_id = Uuid::new_v4();
    let team_id = Uuid::new_v4();
    let step = Uuid::new_v4();
    let member = Uuid::new_v4();
    let direct = event(
        "user.message",
        direct_id,
        json!({"rendering_version":1,"origin":"user","step_id":step}),
    );
    let team = event(
        "user.message",
        team_id,
        json!({"rendering_version":1,"origin":"team_message","step_id":step,
        "team_message":{
            "message_id":Uuid::new_v4(),"team_id":Uuid::new_v4(),
            "member_id":member,"sender_member_id":Uuid::new_v4(),
            "recipient_member_id":member,"role":"assistant",
            "source_sha256":"a".repeat(64)
        }}),
    );
    let snapshot = |ids: Vec<Uuid>| {
        event(
            "request.snapshot",
            Uuid::new_v4(),
            json!({"purpose":"main","input_ids":ids}),
        )
    };

    // A consumed direct batch latches; a later pure-team snapshot cannot relock.
    assert!(
        !team_read_only_from_history(&[
            direct.clone(),
            snapshot(vec![direct_id]),
            team.clone(),
            snapshot(vec![team_id]),
        ])
        .unwrap()
    );
    // Team inputs alone never unlock, even with a snapshot.
    assert!(team_read_only_from_history(&[team.clone(), snapshot(vec![team_id])]).unwrap());
    // A direct event that no snapshot consumed and whose input row is still
    // pending does not establish authority.
    assert!(
        team_read_only_from_history_with_unconsumed(
            &[direct.clone(), team.clone(), snapshot(vec![team_id])],
            &[direct_id],
        )
        .unwrap()
    );
    // A snapshot naming an input that is not in the journal is inconsistent.
    assert!(
        team_read_only_from_history(&[direct.clone(), snapshot(vec![Uuid::new_v4()])]).is_err()
    );
    // An empty snapshot with an unconsumed direct record stays fail-closed.
    assert!(
        team_read_only_from_history_with_unconsumed(
            &[direct.clone(), snapshot(Vec::new())],
            &[direct_id],
        )
        .unwrap()
    );
    assert!(team_read_only_from_history(&[snapshot(Vec::new())]).unwrap());
    // Without any snapshot, an unconsumed direct record is still not authority.
    assert!(
        team_read_only_from_history_with_unconsumed(std::slice::from_ref(&direct), &[direct_id])
            .unwrap()
    );
    // Pre-snapshot legacy direct records use the input row's consumption as
    // fallback: consumed latches, still-pending fails closed.
    let legacy_id = Uuid::new_v4();
    let legacy_direct = event(
        "user.message",
        legacy_id,
        json!({"message":{"role":"user","content":"legacy"}}),
    );
    assert!(
        !team_read_only_from_history(&[
            legacy_direct.clone(),
            team.clone(),
            snapshot(vec![team_id])
        ])
        .unwrap()
    );
    assert!(
        team_read_only_from_history_with_unconsumed(
            &[legacy_direct, team, snapshot(vec![team_id])],
            &[legacy_id],
        )
        .unwrap()
    );
}

async fn seed_leader_message(f: &Fixture) -> Uuid {
    let session = f.session;
    let operation = Uuid::new_v4();
    f.runtime
        .db(move |store| {
            let team = store.ensure_team(session)?;
            let member = store.create_member(session, "alpha", None, "alpha")?;
            store.send_message_with_operation(
                session,
                Some(member.id),
                Some(team.leader_member_id),
                "team-only instruction",
                Some(operation),
            )?;
            Ok(operation)
        })
        .await
        .unwrap();
    operation
}

/// Build an automatic completion through the real storage dispatch/finalizer;
/// the leader runtime then consumes exactly the resulting durable notice.
async fn seed_leader_completion(f: &Fixture) -> Uuid {
    seed_leader_completion_with_output(f, "automatic answer\n世界").await
}

async fn seed_leader_completion_with_output(f: &Fixture, output: &str) -> Uuid {
    let session = f.session;
    let output = output.to_owned();
    f.runtime
        .db(move |store| {
            store.ensure_team(session)?;
            let selection = crate::journal::ModelSelection {
                provider_id: "mock".into(),
                model_id: "mock".into(),
            };
            let name = format!("auto-notice-{}", Uuid::new_v4());
            let member = store.create_member(session, &name, Some(&selection), "auto-notice")?;
            let task_id = store.seed_test_auto_task(session)?;
            let run = store.seed_legacy_dispatch_run(
                session,
                member.id,
                task_id,
                Uuid::new_v4(),
                Uuid::new_v4(),
                "runtime-completion-test",
                &selection,
                "automatic completion notice",
                None,
            )?;
            let finalized =
                store.complete_member_run(session, run.id, member.id, &output, "stop", None)?;
            let completion = finalized
                .completion_id
                .ok_or_else(|| RpcError::new(crate::wire::CONFLICT, "missing completion"))?;
            if finalized.notice_input_id != Some(completion) {
                return Err(RpcError::new(
                    crate::wire::CONFLICT,
                    "missing automatic completion notice",
                ));
            }
            Ok(completion)
        })
        .await
        .unwrap()
}

#[tokio::test]
async fn read_only_registry_and_help_are_synced_before_any_tool_call() {
    let f = fixture(Vec::new(), RuntimeSettings::default()).await;
    let (_, step) = admission_owner(&f).await;
    f.runtime
        .lock()
        .sessions
        .get_mut(&f.session)
        .unwrap()
        .team_read_only = true;
    let prefix = f.runtime.main_prefix(f.session, &step).await.unwrap();
    let names: Vec<_> = prefix
        .tools
        .iter()
        .filter_map(|definition| definition["function"]["name"].as_str())
        .collect();
    assert_eq!(
        names,
        vec![
            "get_system_time",
            "file_read",
            "file_list",
            "file_glob",
            "file_search",
            "git_diff",
            "help",
            "task_plan_get",
            "skill_read"
        ]
    );
    let help = prefix
        .registry
        .iter()
        .find(|definition| definition["function"]["name"] == "help")
        .unwrap();
    let enum_names: Vec<_> = help["function"]["parameters"]["properties"]["names"]["items"]["enum"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert_eq!(
        enum_names,
        vec![
            "file.read",
            "file.list",
            "file.glob",
            "file.search",
            "git_diff",
            "get_system_time",
            "help",
            "task.plan.get",
            "skill.read"
        ]
    );
    assert!(
        names
            .iter()
            .all(|name| !matches!(*name, "file_write" | "file_edit" | "command_execute"))
    );
    f.runtime.lock().sessions.get_mut(&f.session).unwrap().owner = None;
}

#[tokio::test]
async fn oversized_tool_batch_is_audited_without_executable_slots() {
    let calls: Vec<Value> = (0..=128)
        .map(|index| {
            json!({
                "id": format!("batch_{index}"),
                "type": "function",
                "function": {"name": "file_read", "arguments": "{\"path\":\"x\"}"},
            })
        })
        .collect();
    let batch = (
        200,
        json!({"role":"assistant","content":null,"tool_calls":calls}),
    );
    let f = fixture(vec![batch, text("done")], RuntimeSettings::default()).await;
    submit(&f).await;
    done(&f).await;

    let history = events(&f).await;
    let audit = history
        .iter()
        .find(|event| {
            event.kind == "audit.note" && event.payload["action"] == "model_tool_batch_rejected"
        })
        .expect("rejected batch must leave a bounded audit note");
    assert_eq!(audit.payload["reason"], "tool_call_batch_limit");
    assert_eq!(audit.payload["tool_call_count"], 129);
    assert_eq!(audit.payload["limit"], 128);
    assert!(
        history
            .iter()
            .all(|event| event.kind != "model.response" || event.payload["purpose"] != "main"),
        "a rejected batch must not become an executable model.response"
    );
    assert!(history.iter().all(|event| event.kind != "tool.intent"));
    let finished = history
        .iter()
        .find(|event| event.kind == "run.finished")
        .expect("rejected batch must finish the run");
    assert_eq!(finished.payload["reason"], "tool_call_batch_limit");
    let state = f.runtime.state_window(f.session).await.unwrap();
    assert_eq!(state["usage"]["requests"], 1);
}

#[tokio::test]
async fn rejected_result_after_write_preserves_uncertainty_without_reexecution() {
    let f = fixture(
        vec![calls(&[(
            "write",
            "file.write",
            json!({"path":"written.txt","content":"saved","create_new":true}),
        )])],
        RuntimeSettings::default(),
    )
    .await;
    *f.runtime.append_rejection_gate.lock().unwrap() = Some(Arc::new(AppendRejectionGate {
        session: f.session,
        kind: "tool.result",
    }));
    submit(&f).await;
    done(&f).await;
    assert_eq!(
        std::fs::read_to_string(f.workspace.join("written.txt")).unwrap(),
        "saved"
    );
    f.runtime.reconcile_calls(f.session).await.unwrap();
    let journal = events(&f).await;
    assert_eq!(
        journal.iter().filter(|e| e.kind == "tool.started").count(),
        1
    );
    let results: Vec<_> = journal.iter().filter(|e| e.kind == "tool.result").collect();
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].payload["effect"], "unknown");
    assert!(crate::journal::tool_result_requires_review(
        &results[0].payload
    ));
}

#[tokio::test]
async fn read_batch_preserves_result_order_and_write_barriers() {
    let f = fixture(
        vec![
            calls(&[
                ("a", "file.read", json!({"path":"source.txt"})),
                ("b", "file.read", json!({"path":"second.txt"})),
                ("c", "file.list", json!({"path":"."})),
                ("d", "file.read", json!({"path":"second.txt"})),
                ("e", "file.read", json!({"path":"source.txt"})),
                (
                    "write",
                    "file.write",
                    json!({"path":"new.txt","content":"after","create_new":true}),
                ),
                ("f", "file.read", json!({"path":"new.txt"})),
                ("g", "file.read", json!({"path":"source.txt"})),
            ]),
            text("done"),
        ],
        RuntimeSettings::default(),
    )
    .await;
    std::fs::write(f.workspace.join("source.txt"), "before").unwrap();
    std::fs::write(f.workspace.join("second.txt"), "second").unwrap();
    let db = tool_recovery::track_group_commits(&f);
    submit(&f).await;
    done(&f).await;
    assert_eq!(tool_recovery::group_sizes(&db), [4, 2]);

    let history = events(&f).await;
    let mut pending = 0;
    let mut widths = Vec::new();
    let mut results = Vec::new();
    for event in &history {
        match event.kind.as_str() {
            "tool.started" => pending += 1,
            "tool.result" => {
                widths.push(pending);
                pending -= 1;
                assert_eq!(event.payload["status"], "completed");
                results.push(event.payload["provider_tool_id"].as_str().unwrap());
            }
            _ => {}
        }
    }
    assert_eq!(widths, [4, 3, 2, 1, 1, 1, 2, 1]);
    let page = f.runtime.transcript(f.session, 0, 128).await.unwrap();
    let messages = page["messages"].as_array().unwrap();
    for result in history.iter().filter(|event| event.kind == "tool.result") {
        let timing = &result.payload["timing"];
        for field in ["queue_ms", "execution_ms", "result_wait_ms"] {
            assert!(timing[field].is_u64(), "missing {field} in {timing}");
        }
        let row = messages
            .iter()
            .find(|m| m["event_id"] == result.event_id.to_string())
            .unwrap();
        assert_eq!(row["duration_ms"], timing["execution_ms"]);
        assert!(
            !row["message"]["content"]
                .as_str()
                .unwrap()
                .contains("result_wait_ms")
        );
    }
    assert_eq!(results, ["a", "b", "c", "d", "e", "write", "f", "g"]);
    let requests = f.mock.requests.lock().unwrap();
    let tools: Vec<_> = requests[1]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["role"] == "tool")
        .collect();
    assert_eq!(tools.len(), 8);
    assert!(tools[6]["content"].as_str().unwrap().contains("after"));
}

#[tokio::test]
async fn read_batch_resets_format_streak_once_and_keeps_mixed_results_serial() {
    let f = fixture(
        vec![
            calls(&[
                ("bad", "missing", json!({})),
                ("a", "file.read", json!({"path":"source.txt"})),
                ("b", "file.list", json!({"path":"."})),
            ]),
            calls(&[
                ("absent", "file.read", json!({"path":"absent.txt"})),
                ("c", "file.read", json!({"path":"source.txt"})),
            ]),
            text("done"),
        ],
        RuntimeSettings::default(),
    )
    .await;
    std::fs::write(f.workspace.join("source.txt"), "test").unwrap();
    let db = tool_recovery::track_group_commits(&f);
    submit(&f).await;
    done(&f).await;
    assert_eq!(tool_recovery::group_sizes(&db), [2]);
    let history = events(&f).await;
    let results: Vec<_> = history.iter().filter(|e| e.kind == "tool.result").collect();
    assert_eq!(results.len(), 5);
    assert_eq!(results[1].payload["format_streak_reset"], true);
    assert_eq!(results[2].payload["format_streak_reset"], false);
    assert_eq!(results[3].payload["status"], "failed");
    assert_eq!(results[4].payload["status"], "completed");
    assert_eq!(f.runtime.lock().sessions[&f.session].format_failures, 0);
}

#[tokio::test]
async fn read_batch_rejected_result_does_not_reexecute_or_strand_other_reads() {
    let mut f = fixture(
        vec![
            calls(&[
                ("first", "file.read", json!({"path":"source.txt"})),
                ("second", "file.read", json!({"path":"source.txt"})),
            ]),
            text("done"),
        ],
        RuntimeSettings::default(),
    )
    .await;
    // No cached append proof: the grouped path must return both payloads for
    // serial settlement. Reject the first individual append only.
    f.runtime.shutdown();
    reopen_with_storage_settings(
        &mut f,
        crate::storage::StorageSettings {
            journal_cache_max_bytes: 0,
            ..Default::default()
        },
    )
    .await;
    std::fs::write(f.workspace.join("source.txt"), "test").unwrap();
    *f.runtime.append_rejection_gate.lock().unwrap() = Some(Arc::new(AppendRejectionGate {
        session: f.session,
        kind: "tool.result",
    }));
    submit(&f).await;
    done(&f).await;
    f.runtime.reconcile_calls(f.session).await.unwrap();
    let history = events(&f).await;
    assert_eq!(
        history.iter().filter(|e| e.kind == "tool.started").count(),
        2
    );
    let results: Vec<_> = history.iter().filter(|e| e.kind == "tool.result").collect();
    assert_eq!(results.len(), 2);
    assert_eq!(results[0].payload["status"], "interrupted");
    assert_eq!(results[1].payload["status"], "completed");
    assert_eq!(results[1].payload["provider_tool_id"], "second");
    assert!(
        results[1].payload["message"]["content"]
            .as_str()
            .unwrap()
            .contains("test")
    );
    assert!(!history.iter().any(|e| e.kind == "tool.late_evidence"));
}

#[tokio::test]
async fn read_batch_does_not_bypass_format_escalation() {
    let f = fixture(
        vec![
            calls(&[
                ("bad1", "missing", json!({})),
                ("bad2", "missing", json!({})),
                ("bad3", "missing", json!({})),
                ("bad4", "missing", json!({})),
                ("bad5", "file.read", json!({"path":"source.txt","limit":0})),
                ("first", "file.read", json!({"path":"source.txt"})),
                ("second", "file.list", json!({"path":"."})),
            ]),
            text("done"),
        ],
        RuntimeSettings::default(),
    )
    .await;
    std::fs::write(f.workspace.join("source.txt"), "content").unwrap();
    submit(&f).await;
    let request = waiting(&f, None).await;
    assert!(f.runtime.lock().sessions[&f.session].force_manual);
    assert!(
        !events(&f)
            .await
            .iter()
            .any(|event| event.kind == "tool.started")
    );
    f.runtime
        .approve(f.session, request, true, "allow read".into())
        .await
        .unwrap();
    done(&f).await;
    let history = events(&f).await;
    assert_eq!(
        history.iter().filter(|e| e.kind == "tool.started").count(),
        2
    );
    assert_eq!(
        history.iter().filter(|e| e.kind == "tool.result").count(),
        7
    );
}

#[tokio::test]
async fn failed_slot_does_not_strand_later_slots() {
    let f = fixture(
        vec![
            calls(&[
                ("bad", "file.read", json!({})),
                (
                    "good",
                    "file.read",
                    json!({"path":"source.txt","description":"Read source"}),
                ),
            ]),
            text("done"),
        ],
        RuntimeSettings::default(),
    )
    .await;
    std::fs::write(f.workspace.join("source.txt"), "read me").unwrap();
    submit(&f).await;
    done(&f).await;

    let history = events(&f).await;
    let results: Vec<_> = history
        .iter()
        .filter(|event| event.kind == "tool.result")
        .collect();
    assert_eq!(results.len(), 2);
    assert_eq!(results[0].payload["status"], "failed");
    assert_eq!(results[0].payload["effect"], "none");
    assert_eq!(results[1].payload["status"], "completed");
    assert!(results[0].seq < results[1].seq);
}

fn auto_continue_slot(args: Value) -> CallSlot {
    CallSlot {
        index: 0,
        provider_tool_id: format!("provider-{}", Uuid::new_v4()),
        call_id: Uuid::new_v4(),
        primary_result_event_id: Uuid::new_v4(),
        name: "auto.continue".into(),
        provider_tool_name: "auto_continue".into(),
        raw_arguments: args.to_string(),
    }
}

#[tokio::test]
async fn timeout_settles_later_slot_without_executing_it() {
    let f = fixture_with_printf(
        vec![
            calls(&[
                (
                    "slow",
                    "command.execute",
                    json!({
                        "description": "Run a command past its timeout",
                        "scripts": [{"executor":"sleep","args":["1"]}],
                        "timeout_ms": 50,
                    }),
                ),
                ("good", "file.read", json!({"path":"source.txt"})),
            ]),
            text("done"),
        ],
        RuntimeSettings::default(),
    )
    .await;
    std::fs::write(f.workspace.join("source.txt"), "read after timeout").unwrap();
    submit(&f).await;
    if let Some(approval) = maybe_waiting(&f, None, Duration::from_secs(5)).await {
        f.runtime
            .approve(f.session, approval, true, "approve timeout fixture".into())
            .await
            .unwrap();
    }
    done(&f).await;

    let history = events(&f).await;
    let results: Vec<_> = history
        .iter()
        .filter(|event| event.kind == "tool.result")
        .collect();
    assert_eq!(results.len(), 2);
    assert_eq!(results[0].payload["status"], "unknown");
    assert_eq!(results[0].payload["effect"], "unknown");
    // A timed-out command may have executed; its effect is unknown, so the
    // later slot is settled as interrupted rather than executed.
    assert_eq!(results[1].payload["status"], "interrupted");
    assert_eq!(results[1].payload["effect"], "none");
    assert!(results[0].seq < results[1].seq);
    assert_eq!(results[0].payload["requires_review"], false);
    assert_eq!(
        history
            .iter()
            .filter(|event| event.kind == "tool.started")
            .count(),
        1
    );
    f.runtime.reconcile_calls(f.session).await.unwrap();
    assert!(!controls(&f).await.needs_review);
    assert_eq!(
        f.runtime.verification_state(f.session).await.unwrap()["unresolved_total"],
        0
    );
    let requests = f.mock.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    let tools: Vec<_> = requests[1]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|message| message["role"] == "tool")
        .collect();
    assert_eq!(tools.len(), 2);
    assert_eq!(tools[0]["tool_call_id"], "slow");
    assert_eq!(tools[1]["tool_call_id"], "good");
    let first: Value = serde_json::from_str(tools[0]["content"].as_str().unwrap()).unwrap();
    let skipped: Value = serde_json::from_str(tools[1]["content"].as_str().unwrap()).unwrap();
    assert_eq!(first["effect"], "unknown");
    assert_eq!(first["result"]["code"], "timeout");
    assert!(
        first["result"]["hint"]
            .as_str()
            .unwrap()
            .contains("before retrying")
    );
    assert_eq!(skipped["result"]["not_executed"], true);
    assert_eq!(skipped["result"]["code"], "previous_command_uncertain");
}

#[tokio::test]
async fn auto_continue_tracks_start_stop_and_operator_controls() {
    let f = fixture(Vec::new(), RuntimeSettings::default()).await;
    let (run, step) = admission_owner(&f).await;

    let start = auto_continue_slot(json!({"action":"start","max_rounds":2}));
    crate::runtime::auto_continue_tools::call(
        &f.runtime,
        f.session,
        run,
        &step,
        &start,
        json!({"action":"start","max_rounds":2}),
    )
    .await
    .unwrap();
    let state = f.runtime.state_window(f.session).await.unwrap();
    assert_eq!(state["auto_continue"]["status"], "active");
    assert_eq!(state["auto_continue"]["max_rounds"], 2);
    assert_eq!(state["auto_continue"]["rounds_used"], 0);

    let repeat = auto_continue_slot(json!({"action":"start","max_rounds":256}));
    crate::runtime::auto_continue_tools::call(
        &f.runtime,
        f.session,
        run,
        &step,
        &repeat,
        json!({"action":"start","max_rounds":256}),
    )
    .await
    .unwrap();
    let state = f.runtime.state_window(f.session).await.unwrap();
    assert_eq!(state["auto_continue"]["status"], "active");
    assert_eq!(
        state["auto_continue"]["max_rounds"], 2,
        "repeat start must not inflate the cap"
    );

    let stop =
        auto_continue_slot(json!({"action":"stop","status":"blocked","reason":"needs input"}));
    crate::runtime::auto_continue_tools::call(
        &f.runtime,
        f.session,
        run,
        &step,
        &stop,
        json!({"action":"stop","status":"blocked","reason":"needs input"}),
    )
    .await
    .unwrap();
    let state = f.runtime.state_window(f.session).await.unwrap();
    assert_eq!(state["auto_continue"]["status"], "blocked");
    assert_eq!(state["auto_continue"]["reason"], "needs input");

    let restart = auto_continue_slot(json!({"action":"start","max_rounds":3}));
    crate::runtime::auto_continue_tools::call(
        &f.runtime,
        f.session,
        run,
        &step,
        &restart,
        json!({"action":"start","max_rounds":3}),
    )
    .await
    .unwrap();
    let paused = f
        .runtime
        .set_auto_continue(
            f.session,
            crate::runtime::auto_continue_tools::ControlAction::Pause,
        )
        .await
        .unwrap();
    assert_eq!(paused["auto_continue"]["status"], "paused");
    let resumed = f
        .runtime
        .set_auto_continue(
            f.session,
            crate::runtime::auto_continue_tools::ControlAction::Resume,
        )
        .await
        .unwrap();
    assert_eq!(resumed["auto_continue"]["status"], "active");
    let off = f
        .runtime
        .set_auto_continue(
            f.session,
            crate::runtime::auto_continue_tools::ControlAction::Off,
        )
        .await
        .unwrap();
    assert_eq!(off["auto_continue"]["status"], "idle");
}

#[tokio::test]
async fn preempted_auto_continue_round_is_returned_and_omitted_from_history() {
    let f = fixture(Vec::new(), RuntimeSettings::default()).await;
    let (run, step) = admission_owner(&f).await;
    {
        let mut c = f.runtime.lock();
        let s = c.sessions.get_mut(&f.session).unwrap();
        s.auto_continue = crate::runtime::state::AutoContinueState {
            status: crate::runtime::state::AutoContinueStatus::Active,
            rounds_used: 1,
            max_rounds: 32,
            no_progress_streak: 0,
            reason: None,
        };
    }
    let round = f
        .runtime
        .append(
            f.session,
            "goal.round",
            json!({
                "run_id": run,
                "step_id": step.id,
                "round": 1,
                "max_rounds": 32,
                "injected_at": "2026-12-13T00:00:00Z",
                "message": {"role":"user","content":"Auto-continue round 1/32."},
            }),
        )
        .await
        .unwrap();
    f.runtime
        .preempt_auto_continue_round(f.session, run, step.id, 1)
        .await;
    let state = f.runtime.state_window(f.session).await.unwrap();
    assert_eq!(
        state["auto_continue"]["rounds_used"], 0,
        "a preempted round must be returned to the budget"
    );
    let history = events(&f).await;
    assert!(history.iter().any(|event| {
        event.kind == "goal.changed"
            && event.payload["preempted_step_id"] == json!(step.id)
            && event.payload["auto_continue"] == true
    }));
    let live = crate::projection::live_model_history(&history);
    let prompt = history
        .iter()
        .find(|event| event.event_id == round.event_id)
        .unwrap();
    assert!(
        !live(prompt),
        "preempted auto-continue prompt must not enter later model history"
    );
}

#[tokio::test]
async fn stopped_auto_continue_round_is_returned_before_the_model_request() {
    let f = fixture(Vec::new(), RuntimeSettings::default()).await;
    f.runtime.hydrate(f.session).await.unwrap();
    f.runtime.activate();
    {
        let mut c = f.runtime.lock();
        let s = c.sessions.get_mut(&f.session).unwrap();
        s.auto_continue.status = crate::runtime::state::AutoContinueStatus::Active;
        s.auto_continue.rounds_used = 0;
        s.auto_continue.max_rounds = 4;
    }
    let gate = Arc::new(InputBatchGate {
        entered: Notify::new(),
        release: Notify::new(),
    });
    *f.runtime.pending_input_fence_gate.lock().unwrap() = Some(gate.clone());
    assert!(f.runtime.kick_with_auto_continue(f.session, true));
    tokio::time::timeout(Duration::from_secs(5), gate.entered.notified())
        .await
        .expect("auto-continue did not reach the input fence");
    {
        let mut c = f.runtime.lock();
        c.sessions
            .get_mut(&f.session)
            .unwrap()
            .controls
            .user_stopped = true;
    }
    *f.runtime.pending_input_fence_gate.lock().unwrap() = None;
    gate.release.notify_one();
    f.runtime.drain(Duration::from_secs(2)).await;

    let state = f.runtime.state_window(f.session).await.unwrap();
    assert_eq!(
        state["auto_continue"]["rounds_used"], 0,
        "a stopped round must be returned to the budget"
    );
    assert!(
        f.mock.requests.lock().unwrap().is_empty(),
        "a stopped round must not reach the provider"
    );
    let history = events(&f).await;
    let round = history
        .iter()
        .find(|event| event.kind == "goal.round")
        .expect("the round was admitted before the input fence");
    assert!(history.iter().any(|event| {
        event.kind == "goal.changed"
            && event.payload["preempted_step_id"] == round.payload["step_id"]
    }));
}

#[tokio::test]
async fn auto_continue_pauses_when_model_has_no_tools() {
    let mut f = fixture(Vec::new(), RuntimeSettings::default()).await;
    let mut catalog = f.runtime.registry().catalog().clone();
    catalog
        .providers
        .get_mut("legacy")
        .unwrap()
        .models
        .get_mut("default")
        .unwrap()
        .tools = false;
    let registry = Arc::new(
        ProviderRegistry::with_test_lookup(
            catalog,
            Arc::new(|_| Some("fake-capability-test-key".into())),
        )
        .unwrap(),
    );
    let (channel, _) = broadcast::channel(256);
    f.runtime = RuntimeService::new_configured(
        f.runtime.store.clone(),
        f.runtime.tools.clone(),
        registry,
        crate::prompts::PromptSettings::default(),
        RuntimeSettings::default(),
        channel,
    );
    f.runtime.recover().await.unwrap();
    f.runtime.hydrate(f.session).await.unwrap();
    f.runtime.activate();
    {
        let mut c = f.runtime.lock();
        let s = c.sessions.get_mut(&f.session).unwrap();
        s.auto_continue.status = crate::runtime::state::AutoContinueStatus::Active;
        s.auto_continue.rounds_used = 0;
        s.auto_continue.max_rounds = 4;
    }
    assert!(f.runtime.kick_with_auto_continue(f.session, true));
    f.runtime.drain(Duration::from_secs(2)).await;
    let state = f.runtime.state_window(f.session).await.unwrap();
    assert_eq!(state["auto_continue"]["status"], "paused");
    assert_eq!(state["auto_continue"]["rounds_used"], 0);
    assert_eq!(f.mock.requests.lock().unwrap().len(), 0);
}

#[tokio::test]
async fn read_only_tool_guard_denies_known_and_future_writes_without_side_effects() {
    let forged = calls(&[
        (
            "write",
            "file.write",
            json!({"path":"forged.txt","content":"forged"}),
        ),
        (
            "edit",
            "file.edit",
            json!({"path":"forged.txt","old":"forged","new":"changed"}),
        ),
        (
            "command",
            "command.execute",
            json!({"scripts":[{"executor":"sh","args":["-c","printf forged > command.txt"]}]}),
        ),
        (
            "plan",
            "task.plan.set",
            json!({"explanation":"forged","plan":[]}),
        ),
        ("auto_continue", "auto.continue", json!({"action":"start"})),
        (
            "board_write",
            "file.write",
            json!({"path":"@blackboard.md","content":"forged","create_new":true}),
        ),
        ("future", "future_write", json!({"path":"future.txt"})),
    ]);
    let f = fixture(vec![forged, text("done")], RuntimeSettings::default()).await;
    let operation = seed_leader_message(&f).await;
    f.runtime.activate();
    f.runtime.notify_team_message(f.session).await.unwrap();
    done(&f).await;
    let history = events(&f).await;
    assert_eq!(f.mock.requests.lock().unwrap().len(), 2);
    let results: Vec<_> = history
        .iter()
        .filter(|event| event.kind == "tool.result")
        .collect();
    assert_eq!(results.len(), 7);
    let assets = journal_asset_map(&f).await;
    for result in results {
        assert_eq!(result.payload["status"], "denied");
        assert_eq!(result.payload["effect"], "none");
        assert_eq!(result.payload["format_error"], false);
        assert_eq!(result.payload["tool_layer_failure"], false);
        let message = event_message(result, &assets);
        let normalized: Value = serde_json::from_str(message["content"].as_str().unwrap()).unwrap();
        assert_eq!(normalized["result"]["code"], "team_message_read_only");
        assert_eq!(normalized["result"]["format_error"], false);
    }
    assert!(!history.iter().any(|event| matches!(
        event.kind.as_str(),
        "tool.intent" | "tool.started" | "approval.requested"
    )));
    assert!(
        !history
            .iter()
            .any(|event| event.payload["tool_layer_failure"] == true)
    );
    assert!(
        !history
            .iter()
            .any(|event| event.payload["format_error"] == true)
    );
    let state = f.runtime.state(f.session).await.unwrap();
    assert_eq!(state["approval_state"]["format_failures"], 0);
    assert_eq!(state["approval_state"]["force_manual"], false);
    assert!(f.runtime.lock().sessions[&f.session].team_read_only);
    assert!(!f.workspace.join("forged.txt").exists());
    assert!(!f.workspace.join("command.txt").exists());
    assert!(!f.workspace.join("future.txt").exists());
    let _ = operation;
}

#[tokio::test]
async fn read_only_help_results_hide_write_definitions_and_sync_max_items() {
    let f = fixture(
        vec![
            calls(&[
                ("all", "help", json!({})),
                ("plan", "help", json!({"names":["help","task.plan.get"]})),
            ]),
            text("done"),
        ],
        RuntimeSettings::default(),
    )
    .await;
    let _operation = seed_leader_message(&f).await;
    f.runtime.activate();
    f.runtime.notify_team_message(f.session).await.unwrap();
    done(&f).await;
    let history = events(&f).await;
    let results: Vec<_> = history
        .iter()
        .filter(|event| event.kind == "tool.result")
        .collect();
    assert_eq!(results.len(), 2);
    let assets = journal_asset_map(&f).await;
    let allowed = [
        "file_read",
        "file_list",
        "file_glob",
        "file_search",
        "git_diff",
        "get_system_time",
        "help",
        "task_plan_get",
        "skill_read",
    ];
    for result in results {
        assert_eq!(result.payload["status"], "completed");
        let message = event_message(result, &assets);
        let normalized: Value = serde_json::from_str(message["content"].as_str().unwrap()).unwrap();
        let tools = normalized["result"]["tools"].as_array().unwrap();
        if normalized["result"]["index"] == true {
            for card in tools {
                assert!(card.get("function").is_none());
                let name = card["name"].as_str().unwrap();
                assert!(
                    allowed.contains(&name),
                    "unexpected exposed help tool {name}"
                );
            }
            continue;
        }
        for definition in tools {
            let name = definition["function"]["name"].as_str().unwrap();
            assert!(
                allowed.contains(&name),
                "unexpected exposed help tool {name}"
            );
        }
        if let Some(help) = tools
            .iter()
            .find(|definition| definition["function"]["name"] == "help")
        {
            let names = help["function"]["parameters"]["properties"]["names"]["items"]["enum"]
                .as_array()
                .unwrap();
            assert_eq!(
                names,
                &vec![
                    json!("file_read"),
                    json!("file_list"),
                    json!("file_glob"),
                    json!("file_search"),
                    json!("git_diff"),
                    json!("get_system_time"),
                    json!("help"),
                    json!("task_plan_get"),
                    json!("skill_read")
                ]
            );
            assert_eq!(
                help["function"]["parameters"]["properties"]["names"]["maxItems"],
                json!(9)
            );
        }
    }
}

#[tokio::test]
async fn team_message_persisted_before_recover_wakes_with_read_only_after_activate() {
    let mut f = fixture(
        vec![
            text("cold start done"),
            calls(&[(
                "resume-write",
                "file.write",
                json!({"path":"resumed-write.txt","content":"forged"}),
            )]),
            text("resumed after recover"),
        ],
        RuntimeSettings::default(),
    )
    .await;
    let operation = seed_leader_message(&f).await;
    assert!(f.mock.requests.lock().unwrap().is_empty());
    reopen_fixture(&mut f).await;
    assert!(f.mock.requests.lock().unwrap().is_empty());
    assert!(
        !f.runtime.lock().sessions[&f.session].team_read_only,
        "recover must not fabricate a team projection before the pending input is rendered"
    );
    f.runtime.activate();
    done(&f).await;
    assert_eq!(f.mock.requests.lock().unwrap().len(), 1);
    assert!(f.runtime.lock().sessions[&f.session].team_read_only);
    let session = f.session;
    let input = f
        .runtime
        .db(move |s| s.list_inputs(session))
        .await
        .unwrap()
        .into_iter()
        .find(|input| input.id == operation)
        .unwrap();
    assert!(input.consumed_by.is_some());
    f.runtime.resume(f.session, false).await.unwrap();
    done(&f).await;
    assert_eq!(f.mock.requests.lock().unwrap().len(), 3);
    assert!(
        f.runtime.lock().sessions[&f.session].team_read_only,
        "explicit resume with an empty input batch must not relock or unlock"
    );
    let history = events(&f).await;
    let result = history
        .iter()
        .find(|event| event.kind == "tool.result")
        .expect("resume continuation tried a write");
    assert_eq!(result.payload["status"], "denied");
    assert_eq!(result.payload["effect"], "none");
    assert_eq!(result.payload["format_error"], false);
    assert_eq!(result.payload["tool_layer_failure"], false);
    let assets = journal_asset_map(&f).await;
    let message = event_message(result, &assets);
    let normalized: Value = serde_json::from_str(message["content"].as_str().unwrap()).unwrap();
    assert_eq!(normalized["result"]["code"], "team_message_read_only");
    assert!(
        !history
            .iter()
            .any(|event| matches!(event.kind.as_str(), "tool.intent" | "tool.started"))
    );
    assert!(!f.workspace.join("resumed-write.txt").exists());
}

#[tokio::test]
async fn invalid_team_history_marks_session_unexecutable_before_any_model_call() {
    let f = fixture(Vec::new(), RuntimeSettings::default()).await;
    f.runtime
        .append(
            f.session,
            "user.message",
            json!({"input_id":Uuid::new_v4(),"operation_id":Uuid::new_v4(),
                "step_id":Uuid::new_v4(),"origin":"team_message",
                "created_at":"2026-01-01T00:00:00Z","injected_at":"2026-01-01T00:00:01Z",
                "timezone":"UTC","rendering_version":1,
                "message":{"role":"user","content":"forged"}}),
        )
        .await
        .unwrap();
    assert!(f.runtime.hydrate(f.session).await.is_err());
    {
        let c = f.runtime.lock();
        let state = &c.sessions[&f.session];
        assert!(!state.hydrated);
        assert!(state.team_read_only);
    }
    f.runtime.kick(f.session);
    done(&f).await;
    assert!(f.mock.requests.lock().unwrap().is_empty());
    assert!(
        !events(&f)
            .await
            .iter()
            .any(|event| event.kind == "run.started")
    );
    assert!(f.runtime.recover().await.is_ok());
    assert!(f.runtime.recovered.load(Ordering::SeqCst));
    {
        let c = f.runtime.lock();
        let state = &c.sessions[&f.session];
        assert!(!state.hydrated);
        assert!(state.team_read_only);
    }
    assert!(f.mock.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn active_owner_releases_team_input_at_the_next_legal_boundary_without_concurrent_owner() {
    let f = fixture(
        vec![text("first turn"), text("team turn")],
        RuntimeSettings::default(),
    )
    .await;
    submit(&f).await;
    done(&f).await;
    assert_eq!(f.mock.requests.lock().unwrap().len(), 1);
    let gate = Arc::new(SnapshotGate {
        entered: Notify::new(),
        release: Notify::new(),
    });
    *f.runtime.snapshot_gate.lock().unwrap() = Some(gate.clone());
    let runtime = f.runtime.clone();
    let session = f.session;
    let resume = tokio::spawn(async move { runtime.resume(session, false).await });
    tokio::time::timeout(Duration::from_secs(5), gate.entered.notified())
        .await
        .expect("continuation did not reach the active-owner gate");
    let owner_run = f.runtime.lock().sessions[&f.session]
        .owner
        .as_ref()
        .expect("active owner")
        .run;
    let operation = seed_leader_message(&f).await;
    f.runtime.notify_team_message(f.session).await.unwrap();
    assert_eq!(
        f.runtime.lock().sessions[&f.session]
            .owner
            .as_ref()
            .expect("owner must remain singular")
            .run,
        owner_run
    );
    assert_eq!(
        f.mock.requests.lock().unwrap().len(),
        1,
        "no model call may start before the current owner releases the boundary"
    );
    *f.runtime.snapshot_gate.lock().unwrap() = None;
    gate.release.notify_one();
    resume.await.unwrap().unwrap();
    done(&f).await;
    assert_eq!(f.mock.requests.lock().unwrap().len(), 2);
    assert!(
        !f.runtime.lock().sessions[&f.session].team_read_only,
        "the earlier direct batch keeps authority across the team-only boundary"
    );
    let history = events(&f).await;
    let team_snapshot = history
        .iter()
        .find(|event| {
            event.kind == "request.snapshot"
                && event.payload["input_ids"]
                    .as_array()
                    .is_some_and(|ids| ids.iter().any(|id| id == &json!(operation)))
        })
        .expect("team snapshot");
    let snapshots: Vec<_> = history
        .iter()
        .filter(|event| event.kind == "request.snapshot")
        .map(|event| event.payload["input_ids"].as_array().unwrap().clone())
        .collect();
    assert_eq!(
        snapshots.len(),
        2,
        "exactly one boundary before and after the gate"
    );
    assert!(!snapshots[0].contains(&json!(operation)));
    assert!(snapshots[1].contains(&json!(operation)));
    assert!(
        team_snapshot.seq.parse::<u64>().unwrap()
            > history
                .iter()
                .find(|event| event.kind == "control.resume")
                .unwrap()
                .seq
                .parse::<u64>()
                .unwrap()
    );
    let session = f.session;
    let input = f
        .runtime
        .db(move |s| s.list_inputs(session))
        .await
        .unwrap()
        .into_iter()
        .find(|input| input.id == operation)
        .unwrap();
    assert!(input.consumed_by.is_some());
}

#[tokio::test]
async fn warm_hydrate_refreshes_legal_history_only_when_no_owner_runs() {
    let f = fixture(Vec::new(), RuntimeSettings::default()).await;
    admission_owner(&f).await;
    f.runtime
        .lock()
        .sessions
        .get_mut(&f.session)
        .unwrap()
        .team_read_only = true;
    let session = f.session;
    let input = f
        .runtime
        .db(move |store| store.enqueue_input(session, Uuid::new_v4(), "legacy direct"))
        .await
        .unwrap();
    append_existing_user_message(&f, &input).await;
    f.runtime
        .append(
            f.session,
            "request.snapshot",
            json!({"purpose":"main","input_ids":[input.id]}),
        )
        .await
        .unwrap();
    f.runtime.hydrate(f.session).await.unwrap();
    assert!(
        f.runtime.lock().sessions[&f.session].team_read_only,
        "an active owner boundary must not be externally re-evaluated"
    );
    f.runtime.lock().sessions.get_mut(&f.session).unwrap().owner = None;
    f.runtime.hydrate(f.session).await.unwrap();
    assert!(
        !f.runtime.lock().sessions[&f.session].team_read_only,
        "idle warm hydrate follows the latest direct history"
    );
    let source = crate::team::TeamMessage {
        id: Uuid::new_v4(),
        team_id: Uuid::new_v4(),
        member_id: Some(Uuid::new_v4()),
        sender_member_id: Some(Uuid::new_v4()),
        recipient_member_id: None,
        role: "assistant".into(),
        content: "hydrated team source".into(),
        status: "delivered".into(),
        created_at: "2026-01-01T00:00:00Z".into(),
    };
    let mut source = source;
    source.recipient_member_id = source.member_id;
    source.sender_member_id = Some(Uuid::new_v4());
    let source = crate::team::TeamMessage {
        member_id: source.member_id,
        recipient_member_id: source.member_id,
        ..source
    };
    let rendered = crate::context::render_team_injection(
        &source,
        &source.created_at,
        "2026-01-01T00:00:01Z",
        &source.content,
    )
    .unwrap();
    f.runtime
        .append(
            f.session,
            "user.message",
            json!({"input_id":source.id,"operation_id":source.id,
                "step_id":Uuid::new_v4(),"origin":"team_message",
                "created_at":source.created_at,"injected_at":rendered.injected_at,
                "timezone":"UTC","rendering_version":1,"message":rendered.message,
                "original_content":source.content,"team_message":rendered.team_message}),
        )
        .await
        .unwrap();
    f.runtime.hydrate(f.session).await.unwrap();
    assert!(
        !f.runtime.lock().sessions[&f.session].team_read_only,
        "team history must not revoke authority latched by a direct batch"
    );
}

#[tokio::test]
async fn warm_hydrate_team_only_history_stays_read_only() {
    let f = fixture(Vec::new(), RuntimeSettings::default()).await;
    let operation = seed_leader_message(&f).await;
    f.runtime.hydrate(f.session).await.unwrap();
    append_existing_team_message(&f, operation).await;
    f.runtime.hydrate(f.session).await.unwrap();
    assert!(
        f.runtime.lock().sessions[&f.session].team_read_only,
        "a session that never consumed direct input stays read-only"
    );
}

#[tokio::test]
async fn pending_team_input_survives_stop_budget_recovery_and_is_rejudged() {
    let mut f = fixture(
        vec![text("recovered team turn")],
        RuntimeSettings::default(),
    )
    .await;
    f.runtime
        .stop(f.session, StopMode::Immediate)
        .await
        .unwrap();
    f.runtime
        .flag(f.session, ControlFlag::BudgetExhausted)
        .await
        .unwrap();
    let operation = seed_leader_message(&f).await;
    assert!(!f.runtime.lock().sessions[&f.session].team_read_only);
    reopen_fixture(&mut f).await;
    let session = f.session;
    let pending = f
        .runtime
        .db(move |s| s.pending_inputs(session))
        .await
        .unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].id, operation);
    assert_eq!(pending[0].origin, crate::journal::InputOrigin::TeamMessage);
    assert!(pending[0].consumed_by.is_none());
    assert!(f.mock.requests.lock().unwrap().is_empty());
    assert!(f.runtime.lock().sessions[&f.session].controls.user_stopped);
    assert!(
        f.runtime.lock().sessions[&f.session]
            .controls
            .budget_exhausted
    );
    f.runtime.resume(f.session, true).await.unwrap();
    f.runtime.activate();
    done(&f).await;
    assert_eq!(f.mock.requests.lock().unwrap().len(), 1);
    assert!(f.runtime.lock().sessions[&f.session].team_read_only);
    let pending = f
        .runtime
        .db(move |s| s.pending_inputs(session))
        .await
        .unwrap();
    assert!(pending.is_empty());
    assert!(!f.runtime.lock().sessions[&f.session].controls.user_stopped);
    assert!(
        !f.runtime.lock().sessions[&f.session]
            .controls
            .budget_exhausted
    );
}

#[tokio::test]
async fn duplicate_notify_for_consumed_team_input_creates_no_run_or_provider_request() {
    let f = fixture(vec![text("once")], RuntimeSettings::default()).await;
    let operation = seed_leader_message(&f).await;
    f.runtime.activate();
    f.runtime.notify_team_message(f.session).await.unwrap();
    done(&f).await;
    assert_eq!(f.mock.requests.lock().unwrap().len(), 1);
    let runs_before = {
        let session = f.session;
        f.runtime
            .db(move |s| s.list_runs(session))
            .await
            .unwrap()
            .len()
    };
    let started_before = events(&f)
        .await
        .iter()
        .filter(|event| event.kind == "run.started")
        .count();
    f.runtime.notify_team_message(f.session).await.unwrap();
    f.runtime.notify_team_message(f.session).await.unwrap();
    done(&f).await;
    assert_eq!(f.mock.requests.lock().unwrap().len(), 1);
    let session = f.session;
    assert_eq!(
        f.runtime
            .db(move |s| s.list_runs(session))
            .await
            .unwrap()
            .len(),
        runs_before
    );
    assert_eq!(
        events(&f)
            .await
            .iter()
            .filter(|event| event.kind == "run.started")
            .count(),
        started_before
    );
    let input = f
        .runtime
        .db(move |s| s.list_inputs(session))
        .await
        .unwrap()
        .into_iter()
        .find(|input| input.id == operation)
        .unwrap();
    assert!(input.consumed_by.is_some());
}

async fn append_existing_user_message(f: &Fixture, input: &crate::journal::InputRecord) {
    let rendered = crate::context::render_injected(
        crate::journal::InputOrigin::User,
        &input.created_at,
        &now(),
        &input.content,
    )
    .unwrap();
    f.runtime
        .append_id(
            f.session,
            input.id,
            "user.message",
            json!({"input_id":input.id,"operation_id":input.operation_id,
                "step_id":Uuid::new_v4(),"origin":"user","created_at":input.created_at,
                "injected_at":rendered.injected_at,"timezone":"UTC","rendering_version":1,
                "original_content":rendered.original_content,"message":rendered.message}),
        )
        .await
        .unwrap();
}

async fn append_existing_team_message(f: &Fixture, operation: Uuid) {
    let session = f.session;
    let source = f
        .runtime
        .db(move |s| s.team_message_source(session, operation))
        .await
        .unwrap();
    let rendered =
        crate::context::render_team_injection(&source, &source.created_at, &now(), &source.content)
            .unwrap();
    f.runtime
        .append_id(
            f.session,
            operation,
            "user.message",
            json!({"input_id":operation,"operation_id":operation,
                "step_id":Uuid::new_v4(),"origin":"team_message","created_at":source.created_at,
                "injected_at":rendered.injected_at,"timezone":"UTC","rendering_version":1,
                "original_content":source.content,"message":rendered.message,
                "team_message":rendered.team_message}),
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn committed_user_message_without_snapshot_recovers_without_duplicate() {
    let f = fixture(vec![text("recovered")], RuntimeSettings::default()).await;
    let session = f.session;
    let input = f
        .runtime
        .db(move |s| s.enqueue_input(session, Uuid::new_v4(), "crash window user"))
        .await
        .unwrap();
    f.runtime.hydrate(f.session).await.unwrap();
    f.runtime.bind_session_model(f.session).await.unwrap();
    append_existing_user_message(&f, &input).await;
    f.runtime.activate();
    done(&f).await;
    assert_eq!(f.mock.requests.lock().unwrap().len(), 1);
    let history = events(&f).await;
    assert_eq!(
        history
            .iter()
            .filter(|event| event.kind == "user.message"
                && event.payload["input_id"] == json!(input.id))
            .count(),
        1,
        "the pre-existing user.message must not be appended twice"
    );
    let snapshot = history
        .iter()
        .find(|event| event.kind == "request.snapshot")
        .unwrap();
    assert_eq!(snapshot.payload["input_ids"], json!([input.id]));
    let consumed = f
        .runtime
        .db(move |s| s.list_inputs(session))
        .await
        .unwrap()
        .into_iter()
        .find(|candidate| candidate.id == input.id)
        .unwrap();
    assert!(consumed.consumed_by.is_some());
}

#[tokio::test]
async fn committed_team_message_without_snapshot_recovers_single_read_only_turn() {
    let f = fixture(vec![text("recovered team")], RuntimeSettings::default()).await;
    let operation = seed_leader_message(&f).await;
    f.runtime.hydrate(f.session).await.unwrap();
    f.runtime.bind_session_model(f.session).await.unwrap();
    append_existing_team_message(&f, operation).await;
    f.runtime.activate();
    done(&f).await;
    assert_eq!(f.mock.requests.lock().unwrap().len(), 1);
    assert!(f.runtime.lock().sessions[&f.session].team_read_only);
    let history = events(&f).await;
    assert_eq!(
        history
            .iter()
            .filter(|event| event.kind == "user.message"
                && event.payload["input_id"] == json!(operation))
            .count(),
        1
    );
    let snapshot = history
        .iter()
        .find(|event| event.kind == "request.snapshot")
        .unwrap();
    assert_eq!(snapshot.payload["input_ids"], json!([operation]));
}

#[tokio::test]
async fn mixed_user_team_batch_projects_in_input_order_and_unlocks_normal_registry() {
    let f = fixture(vec![text("mixed done")], RuntimeSettings::default()).await;
    let session = f.session;
    let user = f
        .runtime
        .db(move |s| s.enqueue_input(session, Uuid::new_v4(), "mixed user"))
        .await
        .unwrap();
    let team = seed_leader_message(&f).await;
    f.runtime.activate();
    done(&f).await;
    assert_eq!(f.mock.requests.lock().unwrap().len(), 1);
    assert!(!f.runtime.lock().sessions[&f.session].team_read_only);
    let history = events(&f).await;
    let snapshot = history
        .iter()
        .find(|event| event.kind == "request.snapshot")
        .unwrap();
    assert_eq!(snapshot.payload["input_ids"], json!([user.id, team]));
    let registry: AssetRef =
        serde_json::from_value(snapshot.payload["tool_registry_asset"].clone()).unwrap();
    let bytes = f
        .runtime
        .store
        .lock()
        .unwrap()
        .read_asset(&registry)
        .unwrap();
    let definitions: Value = serde_json::from_slice(&bytes).unwrap();
    assert!(
        definitions
            .as_array()
            .unwrap()
            .iter()
            .any(|definition| { definition["function"]["name"] == "file.write" })
    );
    for id in [user.id, team] {
        assert_eq!(
            history
                .iter()
                .filter(
                    |event| event.kind == "user.message" && event.payload["input_id"] == json!(id)
                )
                .count(),
            1
        );
    }
    let pending = f
        .runtime
        .db(move |s| s.pending_inputs(session))
        .await
        .unwrap();
    assert!(pending.is_empty());
}

#[tokio::test]
async fn warm_hydrate_caches_unchanged_history_and_scans_once_after_append() {
    let f = fixture(Vec::new(), RuntimeSettings::default()).await;
    for index in 0..500 {
        f.runtime
            .append(
                f.session,
                "audit.note",
                json!({"action":"cache-fixture","index":index}),
            )
            .await
            .unwrap();
    }
    let session = f.session;
    let (event_count, indexed_events, query_plan) = f
        .runtime
        .db(move |store| {
            let count = store.event_count(session)?;
            let indexed = store.events(session, 0, 1000)?.len();
            let plan = store.event_count_query_plan(session)?;
            Ok((count, indexed, plan))
        })
        .await
        .unwrap();
    assert_eq!(event_count, indexed_events);
    assert!(
        query_plan.contains("SEARCH journal_heads USING INDEX sqlite_autoindex_journal_heads_1"),
        "history length must use the per-session journal-head receipt, not an event scan: {query_plan}"
    );
    let before = f.runtime.lock().sessions[&f.session].history_scans;
    tokio::time::timeout(Duration::from_secs(2), f.runtime.hydrate(f.session))
        .await
        .expect("a changed long history must rehydrate within the test bound")
        .unwrap();
    let scanned = f.runtime.lock().sessions[&f.session].history_scans;
    assert_eq!(scanned, before + 1);
    f.runtime.hydrate(f.session).await.unwrap();
    f.runtime.hydrate(f.session).await.unwrap();
    assert_eq!(
        f.runtime.lock().sessions[&f.session].history_scans,
        scanned,
        "unchanged append-only history must not be fully rescanned"
    );
    f.runtime
        .append(
            f.session,
            "audit.note",
            json!({"action":"cache-fixture","index":"after"}),
        )
        .await
        .unwrap();
    f.runtime.hydrate(f.session).await.unwrap();
    assert_eq!(
        f.runtime.lock().sessions[&f.session].history_scans,
        scanned + 1,
        "a newly committed event invalidates the cache once"
    );
}

#[tokio::test]
async fn completion_notice_cold_wake_duplicate_notify_and_resume_stay_read_only() {
    let mut f = fixture(
        vec![
            calls(&[(
                "cold-write",
                "file.write",
                json!({"path":"cold-completion-write.txt","content":"forged"}),
            )]),
            text("cold completion done"),
            calls(&[(
                "resume-write",
                "file.write",
                json!({"path":"resume-completion-write.txt","content":"forged"}),
            )]),
            text("resumed completion done"),
        ],
        RuntimeSettings::default(),
    )
    .await;
    let completion = seed_leader_completion(&f).await;
    assert!(f.mock.requests.lock().unwrap().is_empty());
    reopen_fixture(&mut f).await;
    assert!(f.mock.requests.lock().unwrap().is_empty());
    f.runtime.activate();
    done(&f).await;
    assert_eq!(f.mock.requests.lock().unwrap().len(), 2);
    // A projection without a matching journal version cannot grant direct-user authority.
    f.runtime
        .hydrate_observed(
            f.session,
            Some(RecoveredAuthority {
                version: None,
                read_only: false,
                ever_direct: false,
                count: 0,
            }),
        )
        .await
        .unwrap();
    assert!(f.runtime.lock().sessions[&f.session].team_read_only);
    for _ in 0..3 {
        f.runtime.notify_team_input(f.session).await.unwrap();
    }
    done(&f).await;
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(f.mock.requests.lock().unwrap().len(), 2);
    let session = f.session;
    let input = f
        .runtime
        .db(move |store| store.list_inputs(session))
        .await
        .unwrap()
        .into_iter()
        .find(|input| input.id == completion)
        .unwrap();
    assert!(input.consumed_by.is_some());
    let history = events(&f).await;
    let injected = history
        .iter()
        .find(|event| {
            event.kind == "user.message" && event.payload["input_id"] == json!(completion)
        })
        .unwrap();
    assert_eq!(injected.payload["origin"], "team_completion");
    assert_eq!(
        injected.payload["team_completion"]["completion_id"],
        json!(completion)
    );
    assert!(
        injected.payload["message"]["content"]
            .as_str()
            .unwrap()
            .contains("automatic answer\\n世界")
    );
    let snapshot = history
        .iter()
        .find(|event| {
            event.kind == "request.snapshot"
                && event.payload["input_ids"]
                    .as_array()
                    .is_some_and(|ids| ids.contains(&json!(completion)))
        })
        .unwrap();
    assert_eq!(snapshot.payload["input_ids"], json!([completion]));

    f.runtime.resume(f.session, false).await.unwrap();
    done(&f).await;
    assert_eq!(f.mock.requests.lock().unwrap().len(), 4);
    assert!(f.runtime.lock().sessions[&f.session].team_read_only);
    let history = events(&f).await;
    let assets = journal_asset_map(&f).await;
    let results: Vec<_> = history
        .iter()
        .filter(|event| event.kind == "tool.result")
        .collect();
    assert_eq!(results.len(), 2);
    for result in results {
        assert_eq!(result.payload["status"], "denied");
        assert_eq!(result.payload["effect"], "none");
        assert_eq!(result.payload["format_error"], false);
        assert_eq!(result.payload["tool_layer_failure"], false);
        let message = event_message(result, &assets);
        let normalized: Value = serde_json::from_str(message["content"].as_str().unwrap()).unwrap();
        assert_eq!(normalized["result"]["code"], "team_message_read_only");
    }
    assert!(!f.workspace.join("cold-completion-write.txt").exists());
    assert!(!f.workspace.join("resume-completion-write.txt").exists());
    assert!(!history.iter().any(|event| matches!(
        event.kind.as_str(),
        "tool.intent" | "tool.started" | "approval.requested"
    )));
}

#[tokio::test]
async fn leader_completion_injection_carries_the_full_report() {
    let f = fixture(vec![text("observed")], RuntimeSettings::default()).await;
    let tail = "FULL-REPORT-TAIL-9f3c";
    let report = format!("{}\n{tail}", "detail line\n".repeat(600));
    let completion = seed_leader_completion_with_output(&f, &report).await;
    f.runtime.activate();
    done(&f).await;
    assert_eq!(f.mock.requests.lock().unwrap().len(), 1);
    let request = f.mock.requests.lock().unwrap()[0].clone();
    let request_text = request["messages"].to_string();
    assert!(
        request_text.contains(tail),
        "the leader request must carry the full report, not only the 1024-char summary"
    );
    assert!(request_text.contains("detail line"));

    let history = events(&f).await;
    let injected = history
        .iter()
        .find(|event| {
            event.kind == "user.message" && event.payload["input_id"] == json!(completion)
        })
        .expect("completion input was injected");
    let content = injected.payload["message"]["content"].as_str().unwrap();
    assert!(content.contains(tail));
    assert!(content.contains("\"untrusted_report\""));
    assert_eq!(injected.payload["rendering_version"], json!(2));

    let session = f.session;
    let source = f
        .runtime
        .db(move |store| store.team_completion_source(session, completion))
        .await
        .unwrap();
    assert_eq!(source.untrusted_report.as_deref(), Some(report.as_str()));
    let input = f
        .runtime
        .db(move |store| store.list_inputs(session))
        .await
        .unwrap()
        .into_iter()
        .find(|input| input.id == completion)
        .unwrap();
    assert!(
        input.content.chars().count() <= 241,
        "bulk state listings must not carry the full report"
    );
    assert!(!input.content.contains(tail));
}

#[tokio::test]
async fn transcript_display_bounds_large_completion_report_and_keeps_json_valid() {
    let f = fixture(vec![text("observed")], RuntimeSettings::default()).await;
    let tail = "LARGE-REPORT-TAIL-a71d";
    let report = format!("{}\n{tail}", "detail line\n".repeat(10_000));
    let completion = seed_leader_completion_with_output(&f, &report).await;
    f.runtime.activate();
    done(&f).await;

    let transcript = f.runtime.transcript(f.session, 0, 128).await.unwrap();
    let rows = transcript["messages"].as_array().unwrap();
    let row = rows
        .iter()
        .find(|row| row["event_id"] == json!(completion))
        .expect("completion row is present in the transcript");
    let display = row["display_content"].as_str().unwrap();
    let parsed: Value =
        serde_json::from_str(display).expect("large notice display must stay valid JSON");
    let preview = parsed["untrusted_report"].as_str().unwrap();
    assert!(preview.len() < report.len());
    assert!(preview.contains("detail line"));
    assert!(!display.contains(tail));
    assert_eq!(parsed["untrusted_report_truncated"], json!(true));
    assert_eq!(parsed["untrusted_report_preview"], json!(true));
    // The model-visible injected notice and the durable input remain complete.
    let request_text = f.mock.requests.lock().unwrap()[0]["messages"].to_string();
    assert!(request_text.contains(tail));
}

#[tokio::test]
async fn completion_notice_stop_budget_and_resume_preserve_pending_read_only() {
    let f = fixture(
        vec![text("completion resumed once")],
        RuntimeSettings::default(),
    )
    .await;
    let completion = seed_leader_completion(&f).await;
    f.runtime
        .stop(f.session, StopMode::Immediate)
        .await
        .unwrap();
    f.runtime
        .flag(f.session, ControlFlag::BudgetExhausted)
        .await
        .unwrap();
    f.runtime.activate();
    f.runtime.notify_team_input(f.session).await.unwrap();
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(f.mock.requests.lock().unwrap().len(), 0);

    f.runtime.resume(f.session, false).await.unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        f.mock.requests.lock().unwrap().len(),
        0,
        "clearing stop without resetting budget must not execute the notice"
    );
    f.runtime.resume(f.session, true).await.unwrap();
    done(&f).await;
    assert_eq!(f.mock.requests.lock().unwrap().len(), 1);
    assert!(f.runtime.lock().sessions[&f.session].team_read_only);

    let session = f.session;
    let (inputs, runs) = f
        .runtime
        .db(move |store| Ok((store.list_inputs(session)?, store.list_runs(session)?)))
        .await
        .unwrap();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].requests, 1);
    assert!(inputs.iter().all(|input| input.consumed_by.is_some()));
    let history = events(&f).await;
    assert_eq!(
        history
            .iter()
            .filter(|event| event.kind == "user.message" && event.event_id == completion)
            .count(),
        1
    );
    let snapshot = history
        .iter()
        .find(|event| {
            event.kind == "request.snapshot"
                && event.payload["input_ids"]
                    .as_array()
                    .is_some_and(|ids| ids.contains(&json!(completion)))
        })
        .unwrap();
    let registry: AssetRef =
        serde_json::from_value(snapshot.payload["tool_registry_asset"].clone()).unwrap();
    let bytes = f
        .runtime
        .store
        .lock()
        .unwrap()
        .read_asset(&registry)
        .unwrap();
    let definitions: Value = serde_json::from_slice(&bytes).unwrap();
    assert!(
        definitions
            .as_array()
            .unwrap()
            .iter()
            .all(|definition| definition["function"]["name"] != "file.write")
    );
}

#[tokio::test]
async fn mixed_user_completion_unlocks_and_pure_completion_keeps_authority() {
    let f = fixture(
        vec![
            text("mixed completion done"),
            calls(&[(
                "pure-completion-write",
                "file.write",
                json!({"path":"pure-completion-write.txt","content":"forged","create_new":true}),
            )]),
            text("pure completion done"),
        ],
        RuntimeSettings::default(),
    )
    .await;
    let session = f.session;
    let user = f
        .runtime
        .db(move |store| store.enqueue_input(session, Uuid::new_v4(), "mixed direct user"))
        .await
        .unwrap();
    let first_completion = seed_leader_completion(&f).await;
    f.runtime.activate();
    done(&f).await;
    assert_eq!(f.mock.requests.lock().unwrap().len(), 1);
    assert!(!f.runtime.lock().sessions[&f.session].team_read_only);
    let first_history = events(&f).await;
    let mixed_snapshot = first_history
        .iter()
        .find(|event| {
            event.kind == "request.snapshot"
                && event.payload["input_ids"]
                    .as_array()
                    .is_some_and(|ids| ids.contains(&json!(user.id)))
        })
        .unwrap();
    assert_eq!(
        mixed_snapshot.payload["input_ids"],
        json!([user.id, first_completion])
    );
    let registry: AssetRef =
        serde_json::from_value(mixed_snapshot.payload["tool_registry_asset"].clone()).unwrap();
    let bytes = f
        .runtime
        .store
        .lock()
        .unwrap()
        .read_asset(&registry)
        .unwrap();
    let definitions: Value = serde_json::from_slice(&bytes).unwrap();
    assert!(
        definitions
            .as_array()
            .unwrap()
            .iter()
            .any(|definition| definition["function"]["name"] == "file.write")
    );

    let second_completion = seed_leader_completion(&f).await;
    f.runtime.notify_team_input(f.session).await.unwrap();
    done(&f).await;
    assert_eq!(f.mock.requests.lock().unwrap().len(), 3);
    assert!(
        !f.runtime.lock().sessions[&f.session].team_read_only,
        "a pure-team wake must not revoke authority granted by an earlier direct batch"
    );
    let history = events(&f).await;
    let pure_snapshot = history
        .iter()
        .find(|event| {
            event.kind == "request.snapshot"
                && event.payload["input_ids"]
                    .as_array()
                    .is_some_and(|ids| ids.contains(&json!(second_completion)))
        })
        .unwrap();
    assert_eq!(
        pure_snapshot.payload["input_ids"],
        json!([second_completion])
    );
    let registry: AssetRef =
        serde_json::from_value(pure_snapshot.payload["tool_registry_asset"].clone()).unwrap();
    let bytes = f
        .runtime
        .store
        .lock()
        .unwrap()
        .read_asset(&registry)
        .unwrap();
    let definitions: Value = serde_json::from_slice(&bytes).unwrap();
    assert!(
        definitions
            .as_array()
            .unwrap()
            .iter()
            .any(|definition| definition["function"]["name"] == "file.write"),
        "the latched authority keeps the normal tool registry"
    );
    let result = history
        .iter()
        .find(|event| event.kind == "tool.result")
        .unwrap();
    assert_eq!(result.payload["status"], "completed");
    assert_eq!(result.payload["effect"], "confirmed");
    assert_eq!(
        std::fs::read_to_string(f.workspace.join("pure-completion-write.txt")).unwrap(),
        "forged"
    );
}

#[tokio::test]
async fn cold_recovery_preserves_ever_direct_after_pure_team_wakes() {
    let mut f = fixture(
        vec![
            text("direct done"),
            text("pure team done"),
            text("third team done"),
        ],
        RuntimeSettings::default(),
    )
    .await;
    let session = f.session;
    f.runtime
        .db(move |store| store.enqueue_input(session, Uuid::new_v4(), "direct authority"))
        .await
        .unwrap();
    let _first = seed_leader_completion(&f).await;
    f.runtime.activate();
    done(&f).await;
    assert!(!f.runtime.lock().sessions[&f.session].team_read_only);

    let _second = seed_leader_completion(&f).await;
    f.runtime.notify_team_input(f.session).await.unwrap();
    done(&f).await;
    assert!(!f.runtime.lock().sessions[&f.session].team_read_only);
    assert!(f.runtime.lock().sessions[&f.session].ever_direct);

    reopen_fixture(&mut f).await;
    assert!(
        !f.runtime.lock().sessions[&f.session].team_read_only,
        "cold recovery must rebuild the direct latch from consumed snapshots"
    );
    assert!(f.runtime.lock().sessions[&f.session].ever_direct);

    let _third = seed_leader_completion(&f).await;
    f.runtime.notify_team_input(f.session).await.unwrap();
    done(&f).await;
    assert!(!f.runtime.lock().sessions[&f.session].team_read_only);
}

#[tokio::test]
async fn malformed_completion_pending_input_does_not_hot_loop_after_run_admission() {
    let f = fixture(Vec::new(), RuntimeSettings::default()).await;
    let completion = seed_leader_completion(&f).await;
    let connection =
        rusqlite::Connection::open(f._temp.path().join("data/storage.sqlite3")).unwrap();
    connection
        .execute(
            "UPDATE inputs SET content='{}' WHERE id=?1",
            [completion.to_string()],
        )
        .unwrap();
    drop(connection);
    f.runtime.activate();
    tokio::time::sleep(Duration::from_millis(200)).await;
    f.runtime.drain(Duration::from_millis(500)).await;
    assert_eq!(f.mock.requests.lock().unwrap().len(), 0);
    assert_eq!(f.runtime.leaders.load(Ordering::SeqCst), 0);
    assert!(f.runtime.lock().sessions[&f.session].owner.is_none());
    let session = f.session;
    let (inputs, runs) = f
        .runtime
        .db(move |store| Ok((store.list_inputs(session)?, store.list_runs(session)?)))
        .await
        .unwrap();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].status, "failed");
    assert_eq!(runs[0].requests, 0);
    assert_eq!(inputs.len(), 1);
    assert!(inputs[0].consumed_by.is_none());
}

#[tokio::test]
async fn malformed_completion_defers_behind_direct_input_without_hot_loop() {
    let f = fixture(
        vec![text("direct input completed")],
        RuntimeSettings::default(),
    )
    .await;
    let completion = seed_leader_completion(&f).await;
    let second_bad = seed_leader_completion(&f).await;
    let later_valid = seed_leader_completion(&f).await;
    let connection =
        rusqlite::Connection::open(f._temp.path().join("data/storage.sqlite3")).unwrap();
    for id in [completion, second_bad] {
        connection
            .execute(
                "UPDATE inputs SET content='{}' WHERE id=?1",
                [id.to_string()],
            )
            .unwrap();
    }
    drop(connection);

    let gate = Arc::new(InputBatchGate {
        entered: Notify::new(),
        release: Notify::new(),
    });
    *f.runtime.input_batch_gate.lock().unwrap() = Some(gate.clone());
    f.runtime.activate();
    tokio::time::timeout(Duration::from_secs(5), gate.entered.notified())
        .await
        .unwrap();
    let session = f.session;
    let user = f
        .runtime
        .db(move |store| store.enqueue_input(session, Uuid::new_v4(), "new direct input"))
        .await
        .unwrap();
    *f.runtime.input_batch_gate.lock().unwrap() = None;
    gate.release.notify_one();
    done(&f).await;
    tokio::time::sleep(Duration::from_millis(150)).await;

    assert_eq!(
        f.mock.requests.lock().unwrap().len(),
        1,
        "the direct input executes exactly once despite the malformed notice"
    );
    let (inputs, runs) = f
        .runtime
        .db(move |store| Ok((store.list_inputs(session)?, store.list_runs(session)?)))
        .await
        .unwrap();
    assert_eq!(
        runs.len(),
        3,
        "late valid snapshot is preempted, direct succeeds, then bad-only fails"
    );
    assert_eq!(runs[0].status, "completed");
    assert_eq!(
        runs[0].requests, 0,
        "late direct preempts the valid pure-team snapshot"
    );
    assert_eq!(runs[1].status, "completed");
    assert_eq!(runs[1].requests, 1);
    assert_eq!(runs[2].status, "failed");
    assert_eq!(runs[2].requests, 0);
    assert_eq!(inputs.len(), 4);
    let consumed = inputs
        .iter()
        .find(|input| input.id == user.id)
        .unwrap()
        .consumed_by;
    assert!(consumed.is_some(), "the direct input is consumed");
    for id in [completion, second_bad] {
        assert!(
            inputs
                .iter()
                .find(|input| input.id == id)
                .unwrap()
                .consumed_by
                .is_none(),
            "bad inputs remain pending and are never consumed"
        );
    }
    assert!(
        inputs
            .iter()
            .find(|input| input.id == later_valid)
            .unwrap()
            .consumed_by
            .is_some(),
        "the valid pure-team snapshot is consumed even though late direct preempts its model call"
    );
    let history = events(&f).await;
    assert_eq!(
        history
            .iter()
            .filter(|event| event.kind == "user.message" && event.event_id == user.id)
            .count(),
        1
    );
    assert!(history.iter().all(|event| {
        ![completion, second_bad].contains(&event.event_id) || event.kind != "user.message"
    }));
    let valid_snapshot = history
        .iter()
        .find(|event| {
            event.kind == "request.snapshot"
                && event.payload["input_ids"]
                    .as_array()
                    .is_some_and(|ids| ids.contains(&json!(later_valid)))
        })
        .unwrap();
    assert_eq!(valid_snapshot.payload["input_ids"], json!([later_valid]));
    assert!(
        history.iter().all(|event| {
            event.kind != "model.response"
                || event.payload["snapshot_event_id"] != json!(valid_snapshot.event_id)
        }),
        "late direct preempts the valid snapshot before its model response"
    );
    let direct_snapshot = history
        .iter()
        .find(|event| {
            event.kind == "request.snapshot"
                && event.payload["input_ids"]
                    .as_array()
                    .is_some_and(|ids| ids.contains(&json!(user.id)))
        })
        .unwrap();
    assert_eq!(direct_snapshot.payload["input_ids"], json!([user.id]));
    assert!(
        history
            .iter()
            .filter(|event| event.kind == "request.snapshot")
            .all(|event| {
                event.payload["input_ids"].as_array().is_some_and(|ids| {
                    ![completion, second_bad]
                        .iter()
                        .any(|id| ids.contains(&json!(id)))
                })
            }),
        "bad inputs are not admitted into the direct snapshot"
    );
    let registry: AssetRef =
        serde_json::from_value(direct_snapshot.payload["tool_registry_asset"].clone()).unwrap();
    let bytes = f
        .runtime
        .store
        .lock()
        .unwrap()
        .read_asset(&registry)
        .unwrap();
    let definitions: Value = serde_json::from_slice(&bytes).unwrap();
    assert!(
        definitions
            .as_array()
            .unwrap()
            .iter()
            .any(|definition| definition["function"]["name"] == "file.write"),
        "the direct batch keeps the normal tool registry"
    );
    assert!(
        !f.runtime.lock().sessions[&f.session].team_read_only,
        "the consumed direct batch keeps authority after deferred bad team inputs"
    );
}

#[tokio::test]
async fn malformed_team_message_defers_behind_direct_input() {
    let f = fixture(vec![text("direct wins")], RuntimeSettings::default()).await;
    let message = seed_leader_message(&f).await;
    let connection =
        rusqlite::Connection::open(f._temp.path().join("data/storage.sqlite3")).unwrap();
    connection
        .execute(
            "UPDATE inputs SET content='{}' WHERE id=?1",
            [message.to_string()],
        )
        .unwrap();
    drop(connection);
    let session = f.session;
    let user = f
        .runtime
        .db(move |store| {
            store.enqueue_input(session, Uuid::new_v4(), "direct before bad team message")
        })
        .await
        .unwrap();
    f.runtime.activate();
    done(&f).await;
    tokio::time::sleep(Duration::from_millis(150)).await;

    assert_eq!(f.mock.requests.lock().unwrap().len(), 1);
    let (inputs, runs) = f
        .runtime
        .db(move |store| Ok((store.list_inputs(session)?, store.list_runs(session)?)))
        .await
        .unwrap();
    assert_eq!(runs.len(), 2);
    assert_eq!(runs[0].status, "completed");
    assert_eq!(runs[0].requests, 1);
    assert_eq!(runs[1].status, "failed");
    assert_eq!(runs[1].requests, 0);
    assert!(
        inputs
            .iter()
            .find(|input| input.id == user.id)
            .unwrap()
            .consumed_by
            .is_some()
    );
    assert!(
        inputs
            .iter()
            .find(|input| input.id == message)
            .unwrap()
            .consumed_by
            .is_none()
    );
    let history = events(&f).await;
    let snapshot = history
        .iter()
        .find(|event| {
            event.kind == "request.snapshot"
                && event.payload["input_ids"]
                    .as_array()
                    .is_some_and(|ids| ids.contains(&json!(user.id)))
        })
        .unwrap();
    assert_eq!(snapshot.payload["input_ids"], json!([user.id]));
    assert!(
        history
            .iter()
            .all(|event| event.event_id != message || event.kind != "user.message")
    );
    assert!(
        !f.runtime.lock().sessions[&f.session].team_read_only,
        "the direct batch keeps authority after the malformed team input is deferred"
    );
}

#[tokio::test]
async fn completion_storage_failure_still_aborts_direct_batch() {
    let f = fixture(
        vec![text("storage failure must not execute")],
        RuntimeSettings::default(),
    )
    .await;
    let completion = seed_leader_completion(&f).await;
    let session = f.session;
    let user = f
        .runtime
        .db(move |store| {
            store.enqueue_input(session, Uuid::new_v4(), "direct before storage failure")
        })
        .await
        .unwrap();
    let connection =
        rusqlite::Connection::open(f._temp.path().join("data/storage.sqlite3")).unwrap();
    connection
        .execute("DROP TABLE team_completions", [])
        .unwrap();
    drop(connection);
    f.runtime.activate();
    f.runtime.drain(Duration::from_secs(8)).await;
    tokio::time::sleep(Duration::from_millis(150)).await;

    assert!(f.runtime.lock().sessions[&f.session].owner.is_none());
    assert!(f.runtime.poisoned.load(Ordering::SeqCst));
    assert_eq!(f.mock.requests.lock().unwrap().len(), 0);
    let connection =
        rusqlite::Connection::open(f._temp.path().join("data/storage.sqlite3")).unwrap();
    let runs: Vec<(String, i64)> = connection
        .prepare("SELECT status,requests FROM runs WHERE session_id=?1 ORDER BY rowid")
        .unwrap()
        .query_map([session.to_string()], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    let inputs: Vec<(String, Option<String>)> = connection
        .prepare("SELECT id,consumed_by FROM inputs WHERE session_id=?1 ORDER BY rowid")
        .unwrap()
        .query_map([session.to_string()], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(runs.len(), 1);
    assert_eq!(
        runs[0].0, "active",
        "storage poison prevents even run.finished from being written"
    );
    assert_eq!(runs[0].1, 0);
    assert!(inputs.iter().all(|(_, consumed_by)| consumed_by.is_none()));
    let journal = std::fs::read_to_string(
        f._temp
            .path()
            .join("data/sessions")
            .join(session.to_string())
            .join("events.jsonl"),
    )
    .unwrap();
    let history: Vec<Value> = journal
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert!(
        history
            .iter()
            .filter(|event| event["kind"] == "user.message" && event["event_id"] == json!(user.id))
            .count()
            <= 1,
        "an optional pre-failure append must never be duplicated"
    );
    assert!(
        history
            .iter()
            .all(|event| event["kind"] != "request.snapshot" && event["kind"] != "model.response")
    );
    assert!(
        inputs
            .iter()
            .find(|(id, _)| id == &completion.to_string())
            .unwrap()
            .1
            .is_none()
    );
}

#[tokio::test]
async fn new_input_after_snapshot_preempts_deferred_completion() {
    let f = fixture(
        vec![text("late direct completed")],
        RuntimeSettings::default(),
    )
    .await;
    let completion = seed_leader_completion(&f).await;
    let connection =
        rusqlite::Connection::open(f._temp.path().join("data/storage.sqlite3")).unwrap();
    connection
        .execute(
            "UPDATE inputs SET content='{}' WHERE id=?1",
            [completion.to_string()],
        )
        .unwrap();
    drop(connection);
    let session = f.session;
    let first = f
        .runtime
        .db(move |store| store.enqueue_input(session, Uuid::new_v4(), "first direct input"))
        .await
        .unwrap();
    let gate = Arc::new(InputBatchGate {
        entered: Notify::new(),
        release: Notify::new(),
    });
    *f.runtime.pending_input_fence_gate.lock().unwrap() = Some(gate.clone());
    f.runtime.activate();
    tokio::time::timeout(Duration::from_secs(5), gate.entered.notified())
        .await
        .unwrap();
    let late = f
        .runtime
        .db(move |store| store.enqueue_input(session, Uuid::new_v4(), "late direct input"))
        .await
        .unwrap();
    *f.runtime.pending_input_fence_gate.lock().unwrap() = None;
    gate.release.notify_one();
    done(&f).await;
    tokio::time::sleep(Duration::from_millis(150)).await;

    assert_eq!(f.mock.requests.lock().unwrap().len(), 1);
    let (inputs, runs) = f
        .runtime
        .db(move |store| Ok((store.list_inputs(session)?, store.list_runs(session)?)))
        .await
        .unwrap();
    assert_eq!(runs.len(), 3);
    assert_eq!(runs[0].status, "completed");
    assert_eq!(
        runs[0].requests, 0,
        "the late input preempts the first model call"
    );
    assert_eq!(runs[1].status, "completed");
    assert_eq!(runs[1].requests, 1);
    assert_eq!(runs[2].status, "failed");
    assert_eq!(runs[2].requests, 0);
    for id in [first.id, late.id] {
        assert!(
            inputs
                .iter()
                .find(|input| input.id == id)
                .unwrap()
                .consumed_by
                .is_some()
        );
    }
    assert!(
        inputs
            .iter()
            .find(|input| input.id == completion)
            .unwrap()
            .consumed_by
            .is_none()
    );
    let history = events(&f).await;
    for (id, excluded) in [(first.id, late.id), (late.id, first.id)] {
        let snapshot = history
            .iter()
            .find(|event| {
                event.kind == "request.snapshot"
                    && event.payload["input_ids"]
                        .as_array()
                        .is_some_and(|ids| ids.contains(&json!(id)))
            })
            .unwrap();
        assert_eq!(snapshot.payload["input_ids"], json!([id]));
        assert!(
            !snapshot.payload["input_ids"]
                .as_array()
                .is_some_and(|ids| ids.contains(&json!(excluded)))
        );
    }
    assert_eq!(
        history
            .iter()
            .filter(|event| event.kind == "model.response")
            .count(),
        1
    );
}

#[tokio::test]
async fn operation_identity_mismatch_aborts_even_with_direct_input() {
    let f = fixture(vec![text("must not execute")], RuntimeSettings::default()).await;
    let completion = seed_leader_completion(&f).await;
    let session = f.session;
    let user = f
        .runtime
        .db(move |store| store.enqueue_input(session, Uuid::new_v4(), "direct identity witness"))
        .await
        .unwrap();
    let connection =
        rusqlite::Connection::open(f._temp.path().join("data/storage.sqlite3")).unwrap();
    connection
        .execute(
            "UPDATE inputs SET operation_id=?1 WHERE id=?2",
            rusqlite::params![Uuid::new_v4().to_string(), completion.to_string()],
        )
        .unwrap();
    drop(connection);
    f.runtime.activate();
    done(&f).await;

    assert_eq!(f.mock.requests.lock().unwrap().len(), 0);
    let (inputs, runs) = f
        .runtime
        .db(move |store| Ok((store.list_inputs(session)?, store.list_runs(session)?)))
        .await
        .unwrap();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].status, "failed");
    assert_eq!(runs[0].requests, 0);
    assert!(inputs.iter().all(|input| input.consumed_by.is_none()));
    let history = events(&f).await;
    assert!(
        history
            .iter()
            .all(|event| event.kind != "request.snapshot" && event.kind != "model.response")
    );
    assert!(
        history
            .iter()
            .filter(|event| event.kind == "user.message" && event.event_id == user.id)
            .count()
            <= 1
    );
}

#[tokio::test]
async fn not_found_and_source_identity_mismatch_defer_without_consumption() {
    for variant in ["not_found", "source_identity_mismatch"] {
        let f = fixture(
            vec![text("direct variant done")],
            RuntimeSettings::default(),
        )
        .await;
        let bad = if variant == "not_found" {
            seed_leader_completion(&f).await
        } else {
            seed_leader_message(&f).await
        };
        let connection =
            rusqlite::Connection::open(f._temp.path().join("data/storage.sqlite3")).unwrap();
        if variant == "not_found" {
            connection
                .execute(
                    "DELETE FROM team_completions WHERE id=?1",
                    [bad.to_string()],
                )
                .unwrap();
        } else {
            connection
                .execute(
                    "UPDATE inputs SET created_at='2000-01-01T00:00:00Z' WHERE id=?1",
                    [bad.to_string()],
                )
                .unwrap();
        }
        drop(connection);
        let session = f.session;
        let user = f
            .runtime
            .db(move |store| store.enqueue_input(session, Uuid::new_v4(), "direct variant input"))
            .await
            .unwrap();
        f.runtime.activate();
        done(&f).await;
        tokio::time::sleep(Duration::from_millis(150)).await;

        assert_eq!(f.mock.requests.lock().unwrap().len(), 1, "{variant}");
        let (inputs, runs) = f
            .runtime
            .db(move |store| Ok((store.list_inputs(session)?, store.list_runs(session)?)))
            .await
            .unwrap();
        assert_eq!(runs.len(), 2, "{variant}");
        assert_eq!(runs[0].status, "completed", "{variant}");
        assert_eq!(runs[0].requests, 1, "{variant}");
        assert_eq!(runs[1].status, "failed", "{variant}");
        assert_eq!(runs[1].requests, 0, "{variant}");
        assert!(
            inputs
                .iter()
                .find(|input| input.id == user.id)
                .unwrap()
                .consumed_by
                .is_some(),
            "{variant}"
        );
        assert!(
            inputs
                .iter()
                .find(|input| input.id == bad)
                .unwrap()
                .consumed_by
                .is_none(),
            "{variant}"
        );
        let history = events(&f).await;
        let snapshot = history
            .iter()
            .find(|event| {
                event.kind == "request.snapshot"
                    && event.payload["input_ids"]
                        .as_array()
                        .is_some_and(|ids| ids.contains(&json!(user.id)))
            })
            .unwrap();
        assert_eq!(snapshot.payload["input_ids"], json!([user.id]), "{variant}");
        assert!(
            history
                .iter()
                .all(|event| event.event_id != bad || event.kind != "user.message"),
            "{variant}"
        );
    }
}

#[tokio::test]
async fn team_message_storage_failure_still_aborts_direct_batch() {
    let f = fixture(Vec::new(), RuntimeSettings::default()).await;
    let message = seed_leader_message(&f).await;
    let session = f.session;
    let _user = f
        .runtime
        .db(move |store| {
            store.enqueue_input(session, Uuid::new_v4(), "direct message storage witness")
        })
        .await
        .unwrap();
    let connection =
        rusqlite::Connection::open(f._temp.path().join("data/storage.sqlite3")).unwrap();
    connection.execute("DROP TABLE team_messages", []).unwrap();
    drop(connection);
    f.runtime.activate();
    f.runtime.drain(Duration::from_secs(8)).await;

    assert!(f.runtime.lock().sessions[&f.session].owner.is_none());
    assert!(f.runtime.poisoned.load(Ordering::SeqCst));
    assert_eq!(f.mock.requests.lock().unwrap().len(), 0);
    let connection =
        rusqlite::Connection::open(f._temp.path().join("data/storage.sqlite3")).unwrap();
    let runs: Vec<(String, i64)> = connection
        .prepare("SELECT status,requests FROM runs WHERE session_id=?1 ORDER BY rowid")
        .unwrap()
        .query_map([session.to_string()], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    let pending: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM inputs WHERE session_id=?1 AND consumed_by IS NULL",
            [session.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert!(
        runs.len() <= 1,
        "team message storage failure may poison before SQL run admission"
    );
    assert!(
        runs.iter()
            .all(|(status, requests)| status == "active" && *requests == 0)
    );
    assert_eq!(pending, 2);
    let journal = std::fs::read_to_string(
        f._temp
            .path()
            .join("data/sessions")
            .join(session.to_string())
            .join("events.jsonl"),
    )
    .unwrap();
    assert!(journal.lines().all(|line| {
        let event: Value = serde_json::from_str(line).unwrap();
        event["kind"] != "request.snapshot" && event["kind"] != "model.response"
    }));
    assert!(
        connection
            .query_row(
                "SELECT consumed_by FROM inputs WHERE id=?1",
                [message.to_string()],
                |row| row.get::<_, Option<String>>(0),
            )
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn late_team_input_after_snapshot_preempts_deferred_completion() {
    let f = fixture(Vec::new(), RuntimeSettings::default()).await;
    let completion = seed_leader_completion(&f).await;
    let connection =
        rusqlite::Connection::open(f._temp.path().join("data/storage.sqlite3")).unwrap();
    connection
        .execute(
            "UPDATE inputs SET content='{}' WHERE id=?1",
            [completion.to_string()],
        )
        .unwrap();
    drop(connection);
    let session = f.session;
    let first = f
        .runtime
        .db(move |store| store.enqueue_input(session, Uuid::new_v4(), "direct before late team"))
        .await
        .unwrap();
    let gate = Arc::new(InputBatchGate {
        entered: Notify::new(),
        release: Notify::new(),
    });
    *f.runtime.pending_input_fence_gate.lock().unwrap() = Some(gate.clone());
    f.runtime.activate();
    tokio::time::timeout(Duration::from_secs(5), gate.entered.notified())
        .await
        .unwrap();
    let late = seed_leader_completion(&f).await;
    *f.runtime.pending_input_fence_gate.lock().unwrap() = None;
    gate.release.notify_one();
    done(&f).await;
    tokio::time::sleep(Duration::from_millis(150)).await;

    assert_eq!(f.mock.requests.lock().unwrap().len(), 1);
    let (inputs, runs) = f
        .runtime
        .db(move |store| Ok((store.list_inputs(session)?, store.list_runs(session)?)))
        .await
        .unwrap();
    assert_eq!(runs.len(), 3);
    assert_eq!(runs[0].status, "completed");
    assert_eq!(
        runs[0].requests, 0,
        "the late team input preempts the direct model call"
    );
    assert_eq!(runs[1].status, "completed");
    assert_eq!(
        runs[1].requests, 1,
        "the late valid completion executes once in a pure read-only batch"
    );
    assert_eq!(runs[2].status, "failed");
    assert_eq!(
        runs[2].requests, 0,
        "the remaining bad input fails once without a hot loop"
    );
    assert!(
        inputs
            .iter()
            .find(|input| input.id == first.id)
            .unwrap()
            .consumed_by
            .is_some()
    );
    assert!(
        inputs
            .iter()
            .find(|input| input.id == completion)
            .unwrap()
            .consumed_by
            .is_none()
    );
    assert!(
        inputs
            .iter()
            .find(|input| input.id == late)
            .unwrap()
            .consumed_by
            .is_some()
    );
    let history = events(&f).await;
    let snapshot = history
        .iter()
        .find(|event| {
            event.kind == "request.snapshot"
                && event.payload["input_ids"]
                    .as_array()
                    .is_some_and(|ids| ids.contains(&json!(first.id)))
        })
        .unwrap();
    assert_eq!(snapshot.payload["input_ids"], json!([first.id]));
    let late_snapshot = history
        .iter()
        .find(|event| {
            event.kind == "request.snapshot"
                && event.payload["input_ids"]
                    .as_array()
                    .is_some_and(|ids| ids.contains(&json!(late)))
        })
        .unwrap();
    assert_eq!(late_snapshot.payload["input_ids"], json!([late]));
    assert_eq!(
        history
            .iter()
            .filter(|event| event.kind == "model.response")
            .count(),
        1
    );
}

#[tokio::test]
async fn pending_inputs_keep_direct_first_and_team_rowid_order() {
    let f = fixture(Vec::new(), RuntimeSettings::default()).await;
    let first_team = seed_leader_message(&f).await;
    let session = f.session;
    let first_user = f
        .runtime
        .db(move |store| store.enqueue_input(session, Uuid::new_v4(), "first direct"))
        .await
        .unwrap();
    let second_team = seed_leader_completion(&f).await;
    let second_user = f
        .runtime
        .db(move |store| store.enqueue_input(session, Uuid::new_v4(), "second direct"))
        .await
        .unwrap();
    let pending = f
        .runtime
        .db(move |store| store.pending_inputs(session))
        .await
        .unwrap();
    assert_eq!(
        pending.iter().map(|input| input.id).collect::<Vec<_>>(),
        vec![first_user.id, second_user.id, first_team, second_team]
    );
}

#[tokio::test]
async fn pure_team_defers_bad_inputs_and_executes_valid_once_read_only() {
    let f = fixture(vec![text("pure valid done")], RuntimeSettings::default()).await;
    let first_bad = seed_leader_completion(&f).await;
    let valid = seed_leader_completion(&f).await;
    let second_bad = seed_leader_completion(&f).await;
    let connection =
        rusqlite::Connection::open(f._temp.path().join("data/storage.sqlite3")).unwrap();
    for id in [first_bad, second_bad] {
        connection
            .execute(
                "UPDATE inputs SET content='{}' WHERE id=?1",
                [id.to_string()],
            )
            .unwrap();
    }
    drop(connection);
    f.runtime.activate();
    done(&f).await;
    tokio::time::sleep(Duration::from_millis(150)).await;

    assert_eq!(f.mock.requests.lock().unwrap().len(), 1);
    let (inputs, runs) = f
        .runtime
        .db(move |store| Ok((store.list_inputs(f.session)?, store.list_runs(f.session)?)))
        .await
        .unwrap();
    assert_eq!(runs.len(), 2);
    assert_eq!(runs[0].status, "completed");
    assert_eq!(runs[0].requests, 1);
    assert_eq!(runs[1].status, "failed");
    assert_eq!(
        runs[1].requests, 0,
        "one final bad-only failure, no hot loop"
    );
    for id in [first_bad, second_bad] {
        assert!(
            inputs
                .iter()
                .find(|input| input.id == id)
                .unwrap()
                .consumed_by
                .is_none()
        );
    }
    assert!(
        inputs
            .iter()
            .find(|input| input.id == valid)
            .unwrap()
            .consumed_by
            .is_some()
    );
    let history = events(&f).await;
    let snapshots: Vec<_> = history
        .iter()
        .filter(|event| event.kind == "request.snapshot")
        .collect();
    assert_eq!(snapshots.len(), 1);
    assert_eq!(snapshots[0].payload["input_ids"], json!([valid]));
    let registry: AssetRef =
        serde_json::from_value(snapshots[0].payload["tool_registry_asset"].clone()).unwrap();
    let bytes = f
        .runtime
        .store
        .lock()
        .unwrap()
        .read_asset(&registry)
        .unwrap();
    let definitions: Value = serde_json::from_slice(&bytes).unwrap();
    assert!(
        definitions
            .as_array()
            .unwrap()
            .iter()
            .all(|definition| definition["function"]["name"] != "file.write")
    );
    assert_eq!(
        history
            .iter()
            .filter(|event| event.kind == "model.response")
            .count(),
        1
    );
    assert!(
        history
            .iter()
            .all(|event| ![first_bad, second_bad].contains(&event.event_id)
                || event.kind != "user.message")
    );
    assert!(f.runtime.lock().sessions[&f.session].team_read_only);
}

#[tokio::test]
async fn pure_bad_only_returns_first_source_error_without_snapshot() {
    let f = fixture(Vec::new(), RuntimeSettings::default()).await;
    let first_bad = seed_leader_completion(&f).await;
    let second_bad = seed_leader_completion(&f).await;
    let connection =
        rusqlite::Connection::open(f._temp.path().join("data/storage.sqlite3")).unwrap();
    connection
        .execute(
            "UPDATE inputs SET content='{}' WHERE id=?1",
            [first_bad.to_string()],
        )
        .unwrap();
    connection
        .execute(
            "DELETE FROM team_completions WHERE id=?1",
            [second_bad.to_string()],
        )
        .unwrap();
    drop(connection);
    let session = f.session;
    f.runtime.hydrate(session).await.unwrap();
    f.runtime.ready.store(true, Ordering::SeqCst);
    let run = Uuid::new_v4();
    f.runtime.lock().sessions.get_mut(&session).unwrap().owner = Some(Owner {
        _workspace: f.runtime.workspace_gate.execute().unwrap(),
        run,
        generation: f.runtime.generation,
        step: None,
        frozen_model: None,
        cancel: CancellationToken::new(),
        steps: 0,
        requests: 0,
        tools: 0,
        paused: false,
        permits: HashMap::new(),
        waiting: None,
        question_waiting: None,
        attempted_inputs: HashSet::new(),
        team_dispatches: Default::default(),
        successful_work_tools: 0,
        auto_continue_started_in_run: false,
        auto_continue_candidate: false,
    });
    let error = f.runtime.turn(session, run).await.unwrap_err();
    assert_eq!(error.code, CONFLICT);
    assert_eq!(
        error.data.as_ref().and_then(|data| data["code"].as_str()),
        Some("team_completion_source_invalid"),
        "the first malformed completion wins over the later NOT_FOUND"
    );
    assert_eq!(f.mock.requests.lock().unwrap().len(), 0);
    let (inputs, runs) = f
        .runtime
        .db(move |store| Ok((store.list_inputs(session)?, store.list_runs(session)?)))
        .await
        .unwrap();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].requests, 0);
    assert!(inputs.iter().all(|input| input.consumed_by.is_none()));
    assert!(
        events(&f)
            .await
            .iter()
            .all(|event| event.kind != "request.snapshot" && event.kind != "model.response")
    );
}

#[tokio::test]
async fn direct_during_pure_model_does_not_cancel_or_duplicate_valid_notice() {
    let f = fixture(
        vec![text("pure model done"), text("direct after pure model")],
        RuntimeSettings::default(),
    )
    .await;
    let bad = seed_leader_completion(&f).await;
    let valid = seed_leader_completion(&f).await;
    let connection =
        rusqlite::Connection::open(f._temp.path().join("data/storage.sqlite3")).unwrap();
    connection
        .execute(
            "UPDATE inputs SET content='{}' WHERE id=?1",
            [bad.to_string()],
        )
        .unwrap();
    drop(connection);
    let gate = Arc::new(ModelAdmissionGate {
        entered: Notify::new(),
        release: Notify::new(),
    });
    *f.runtime.model_admission_gate.lock().unwrap() = Some(gate.clone());
    f.runtime.activate();
    tokio::time::timeout(Duration::from_secs(5), gate.entered.notified())
        .await
        .unwrap();
    let session = f.session;
    let direct = f
        .runtime
        .db(move |store| store.enqueue_input(session, Uuid::new_v4(), "direct during pure model"))
        .await
        .unwrap();
    *f.runtime.model_admission_gate.lock().unwrap() = None;
    gate.release.notify_one();
    done(&f).await;
    tokio::time::sleep(Duration::from_millis(150)).await;

    assert_eq!(f.mock.requests.lock().unwrap().len(), 2);
    let (inputs, runs) = f
        .runtime
        .db(move |store| Ok((store.list_inputs(session)?, store.list_runs(session)?)))
        .await
        .unwrap();
    assert_eq!(runs.len(), 3);
    assert_eq!(runs[0].status, "completed");
    assert_eq!(runs[0].requests, 1, "the admitted pure request completes");
    assert_eq!(runs[1].status, "completed");
    assert_eq!(runs[1].requests, 1, "the direct input executes separately");
    assert_eq!(runs[2].status, "failed");
    assert_eq!(runs[2].requests, 0);
    for id in [valid, direct.id] {
        assert!(
            inputs
                .iter()
                .find(|input| input.id == id)
                .unwrap()
                .consumed_by
                .is_some()
        );
    }
    assert!(
        inputs
            .iter()
            .find(|input| input.id == bad)
            .unwrap()
            .consumed_by
            .is_none()
    );
    let history = events(&f).await;
    for id in [valid, direct.id] {
        let snapshot = history
            .iter()
            .find(|event| {
                event.kind == "request.snapshot"
                    && event.payload["input_ids"]
                        .as_array()
                        .is_some_and(|ids| ids.contains(&json!(id)))
            })
            .unwrap();
        assert_eq!(snapshot.payload["input_ids"], json!([id]));
    }
    assert_eq!(
        history
            .iter()
            .filter(|event| event.kind == "model.response")
            .count(),
        2
    );
}

#[tokio::test]
async fn pure_team_message_executes_after_bad_completion_read_only() {
    let f = fixture(vec![text("pure message done")], RuntimeSettings::default()).await;
    let bad = seed_leader_completion(&f).await;
    let message = seed_leader_message(&f).await;
    let connection =
        rusqlite::Connection::open(f._temp.path().join("data/storage.sqlite3")).unwrap();
    connection
        .execute(
            "UPDATE inputs SET content='{}' WHERE id=?1",
            [bad.to_string()],
        )
        .unwrap();
    drop(connection);
    f.runtime.activate();
    done(&f).await;
    tokio::time::sleep(Duration::from_millis(150)).await;

    assert_eq!(f.mock.requests.lock().unwrap().len(), 1);
    let (inputs, runs) = f
        .runtime
        .db(move |store| Ok((store.list_inputs(f.session)?, store.list_runs(f.session)?)))
        .await
        .unwrap();
    assert_eq!(runs.len(), 2);
    assert_eq!(runs[0].status, "completed");
    assert_eq!(runs[0].requests, 1);
    assert_eq!(runs[1].status, "failed");
    assert_eq!(runs[1].requests, 0);
    assert!(
        inputs
            .iter()
            .find(|input| input.id == message)
            .unwrap()
            .consumed_by
            .is_some()
    );
    assert!(
        inputs
            .iter()
            .find(|input| input.id == bad)
            .unwrap()
            .consumed_by
            .is_none()
    );
    let history = events(&f).await;
    let snapshot = history
        .iter()
        .find(|event| event.kind == "request.snapshot")
        .unwrap();
    assert_eq!(snapshot.payload["input_ids"], json!([message]));
    let registry: AssetRef =
        serde_json::from_value(snapshot.payload["tool_registry_asset"].clone()).unwrap();
    let bytes = f
        .runtime
        .store
        .lock()
        .unwrap()
        .read_asset(&registry)
        .unwrap();
    let definitions: Value = serde_json::from_slice(&bytes).unwrap();
    assert!(
        definitions
            .as_array()
            .unwrap()
            .iter()
            .all(|definition| definition["function"]["name"] != "file.write")
    );
}

#[tokio::test]
async fn pure_bad_only_returns_first_not_found_from_team_message() {
    let f = fixture(Vec::new(), RuntimeSettings::default()).await;
    let first_bad = seed_leader_message(&f).await;
    let second_bad = seed_leader_completion(&f).await;
    let connection =
        rusqlite::Connection::open(f._temp.path().join("data/storage.sqlite3")).unwrap();
    connection
        .execute(
            "DELETE FROM team_messages WHERE id=?1",
            [first_bad.to_string()],
        )
        .unwrap();
    connection
        .execute(
            "UPDATE inputs SET content='{}' WHERE id=?1",
            [second_bad.to_string()],
        )
        .unwrap();
    drop(connection);
    let session = f.session;
    f.runtime.hydrate(session).await.unwrap();
    f.runtime.ready.store(true, Ordering::SeqCst);
    let run = Uuid::new_v4();
    f.runtime.lock().sessions.get_mut(&session).unwrap().owner = Some(Owner {
        _workspace: f.runtime.workspace_gate.execute().unwrap(),
        run,
        generation: f.runtime.generation,
        step: None,
        frozen_model: None,
        cancel: CancellationToken::new(),
        steps: 0,
        requests: 0,
        tools: 0,
        paused: false,
        permits: HashMap::new(),
        waiting: None,
        question_waiting: None,
        attempted_inputs: HashSet::new(),
        team_dispatches: Default::default(),
        successful_work_tools: 0,
        auto_continue_started_in_run: false,
        auto_continue_candidate: false,
    });
    let error = f.runtime.turn(session, run).await.unwrap_err();
    assert_eq!(error.code, crate::wire::NOT_FOUND);
    assert_eq!(error.message, "team message source not found");
    assert_eq!(f.mock.requests.lock().unwrap().len(), 0);
    let (inputs, runs) = f
        .runtime
        .db(move |store| Ok((store.list_inputs(session)?, store.list_runs(session)?)))
        .await
        .unwrap();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].requests, 0);
    assert!(inputs.iter().all(|input| input.consumed_by.is_none()));
    assert!(
        events(&f)
            .await
            .iter()
            .all(|event| event.kind != "request.snapshot" && event.kind != "model.response")
    );
}

#[tokio::test]
async fn pure_all_bad_finish_suppresses_hot_loop_until_new_valid_arrival() {
    let f = fixture(vec![text("new valid arrival")], RuntimeSettings::default()).await;
    let bad = seed_leader_completion(&f).await;
    let connection =
        rusqlite::Connection::open(f._temp.path().join("data/storage.sqlite3")).unwrap();
    connection
        .execute(
            "UPDATE inputs SET content='{}' WHERE id=?1",
            [bad.to_string()],
        )
        .unwrap();
    drop(connection);
    f.runtime.activate();
    done(&f).await;
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(f.mock.requests.lock().unwrap().len(), 0);

    let valid = seed_leader_completion(&f).await;
    f.runtime.notify_team_input(f.session).await.unwrap();
    done(&f).await;
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(f.mock.requests.lock().unwrap().len(), 1);
    let (inputs, runs) = f
        .runtime
        .db(move |store| Ok((store.list_inputs(f.session)?, store.list_runs(f.session)?)))
        .await
        .unwrap();
    assert_eq!(runs.len(), 3);
    assert_eq!(runs[0].status, "failed");
    assert_eq!(runs[0].requests, 0);
    assert_eq!(runs[1].status, "completed");
    assert_eq!(runs[1].requests, 1);
    assert_eq!(runs[2].status, "failed");
    assert_eq!(runs[2].requests, 0);
    assert!(
        inputs
            .iter()
            .find(|input| input.id == valid)
            .unwrap()
            .consumed_by
            .is_some()
    );
    assert!(
        inputs
            .iter()
            .find(|input| input.id == bad)
            .unwrap()
            .consumed_by
            .is_none()
    );
}

#[tokio::test]
async fn late_team_preempts_pure_valid_snapshot_without_replay() {
    let f = fixture(vec![text("late team done")], RuntimeSettings::default()).await;
    let bad = seed_leader_completion(&f).await;
    let first_valid = seed_leader_completion(&f).await;
    let connection =
        rusqlite::Connection::open(f._temp.path().join("data/storage.sqlite3")).unwrap();
    connection
        .execute(
            "UPDATE inputs SET content='{}' WHERE id=?1",
            [bad.to_string()],
        )
        .unwrap();
    drop(connection);
    let gate = Arc::new(InputBatchGate {
        entered: Notify::new(),
        release: Notify::new(),
    });
    *f.runtime.pending_input_fence_gate.lock().unwrap() = Some(gate.clone());
    f.runtime.activate();
    tokio::time::timeout(Duration::from_secs(5), gate.entered.notified())
        .await
        .unwrap();
    let late_valid = seed_leader_completion(&f).await;
    *f.runtime.pending_input_fence_gate.lock().unwrap() = None;
    gate.release.notify_one();
    done(&f).await;
    tokio::time::sleep(Duration::from_millis(150)).await;

    assert_eq!(f.mock.requests.lock().unwrap().len(), 1);
    let (inputs, runs) = f
        .runtime
        .db(move |store| Ok((store.list_inputs(f.session)?, store.list_runs(f.session)?)))
        .await
        .unwrap();
    assert_eq!(runs.len(), 3);
    assert_eq!(runs[0].status, "completed");
    assert_eq!(
        runs[0].requests, 0,
        "late team preempts the first valid model call"
    );
    assert_eq!(runs[1].status, "completed");
    assert_eq!(runs[1].requests, 1);
    assert_eq!(runs[2].status, "failed");
    assert_eq!(runs[2].requests, 0);
    for id in [first_valid, late_valid] {
        assert!(
            inputs
                .iter()
                .find(|input| input.id == id)
                .unwrap()
                .consumed_by
                .is_some()
        );
    }
    assert!(
        inputs
            .iter()
            .find(|input| input.id == bad)
            .unwrap()
            .consumed_by
            .is_none()
    );
    let history = events(&f).await;
    let first_snapshot = history
        .iter()
        .find(|event| {
            event.kind == "request.snapshot"
                && event.payload["input_ids"]
                    .as_array()
                    .is_some_and(|ids| ids.contains(&json!(first_valid)))
        })
        .unwrap();
    assert_eq!(first_snapshot.payload["input_ids"], json!([first_valid]));
    assert!(
        history.iter().all(|event| {
            event.kind != "model.response"
                || event.payload["snapshot_event_id"] != json!(first_snapshot.event_id)
        }),
        "the preempted valid snapshot has no model response and is not replayed"
    );
    let late_snapshot = history
        .iter()
        .find(|event| {
            event.kind == "request.snapshot"
                && event.payload["input_ids"]
                    .as_array()
                    .is_some_and(|ids| ids.contains(&json!(late_valid)))
        })
        .unwrap();
    assert_eq!(late_snapshot.payload["input_ids"], json!([late_valid]));
    assert_eq!(
        history
            .iter()
            .filter(|event| event.kind == "model.response")
            .count(),
        1
    );
}

#[tokio::test]
async fn direct_batch_break_defers_valid_team_until_next_pure_batch() {
    let f = fixture(
        vec![text("direct first"), text("valid team second")],
        RuntimeSettings::default(),
    )
    .await;
    let bad = seed_leader_completion(&f).await;
    let valid = seed_leader_completion(&f).await;
    let connection =
        rusqlite::Connection::open(f._temp.path().join("data/storage.sqlite3")).unwrap();
    connection
        .execute(
            "UPDATE inputs SET content='{}' WHERE id=?1",
            [bad.to_string()],
        )
        .unwrap();
    drop(connection);
    let session = f.session;
    let direct = f
        .runtime
        .db(move |store| store.enqueue_input(session, Uuid::new_v4(), "direct before pure valid"))
        .await
        .unwrap();
    f.runtime.activate();
    done(&f).await;
    tokio::time::sleep(Duration::from_millis(150)).await;

    assert_eq!(f.mock.requests.lock().unwrap().len(), 2);
    let (inputs, runs) = f
        .runtime
        .db(move |store| Ok((store.list_inputs(session)?, store.list_runs(session)?)))
        .await
        .unwrap();
    assert_eq!(runs.len(), 3);
    assert_eq!(runs[0].status, "completed");
    assert_eq!(runs[0].requests, 1);
    assert_eq!(runs[1].status, "completed");
    assert_eq!(runs[1].requests, 1);
    assert_eq!(runs[2].status, "failed");
    assert_eq!(runs[2].requests, 0);
    for id in [direct.id, valid] {
        assert!(
            inputs
                .iter()
                .find(|input| input.id == id)
                .unwrap()
                .consumed_by
                .is_some()
        );
    }
    assert!(
        inputs
            .iter()
            .find(|input| input.id == bad)
            .unwrap()
            .consumed_by
            .is_none()
    );
    let history = events(&f).await;
    for id in [direct.id, valid] {
        let snapshot = history
            .iter()
            .find(|event| {
                event.kind == "request.snapshot"
                    && event.payload["input_ids"]
                        .as_array()
                        .is_some_and(|ids| ids.contains(&json!(id)))
            })
            .unwrap();
        assert_eq!(snapshot.payload["input_ids"], json!([id]));
    }
    assert_eq!(
        history
            .iter()
            .filter(|event| event.kind == "model.response")
            .count(),
        2
    );
}

#[tokio::test]
async fn post_request_failure_retries_same_pending_input_without_new_arrival() {
    let f = fixture(
        vec![(500, json!({})), text("retried after provider failure")],
        RuntimeSettings {
            model_retry_limit: 0,
            ..RuntimeSettings::default()
        },
    )
    .await;
    *f.mock.delay.lock().unwrap() = Some(Duration::from_millis(250));
    let session = f.session;
    let input = f
        .runtime
        .db(move |store| store.enqueue_input(session, Uuid::new_v4(), "retry after request"))
        .await
        .unwrap();
    f.runtime.hydrate(session).await.unwrap();
    f.runtime.ready.store(true, Ordering::SeqCst);
    f.runtime.kick(session);
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if f.mock.requests.lock().unwrap().len() == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    // Re-expose the exact already-attempted input while the first Provider
    // request is in flight. No new input ID appears, so only requests>0 may
    // authorize the existing post-request failure retry.
    let connection =
        rusqlite::Connection::open(f._temp.path().join("data/storage.sqlite3")).unwrap();
    connection
        .execute(
            "UPDATE inputs SET consumed_by=NULL WHERE id=?1",
            [input.id.to_string()],
        )
        .unwrap();
    drop(connection);
    done(&f).await;

    assert_eq!(f.mock.requests.lock().unwrap().len(), 2);
    let (runs, inputs) = f
        .runtime
        .db(move |store| Ok((store.list_runs(session)?, store.list_inputs(session)?)))
        .await
        .unwrap();
    assert_eq!(runs.len(), 2);
    assert_eq!(runs[0].status, "failed");
    assert_eq!(runs[0].requests, 1);
    assert_eq!(runs[1].status, "completed");
    assert_eq!(runs[1].requests, 1);
    assert!(inputs[0].consumed_by.is_some());
}

#[path = "skills.rs"]
mod skills_tests;

#[test]
fn transcript_keeps_reasoning_tail_and_tool_titles_when_clipping() {
    let text = "测".repeat(36_000);
    let args = json!({"description":"检查测试输出","scripts":[{"args":[text]}]}).to_string();
    let original = json!({"role":"assistant", "content":format!("reply start {text}"),
        "reasoning_content":format!("thinking start {text} latest thought"),
        "tool_calls":[{"id":"one","function":{"name":"command_execute","arguments":args}}]});
    let (preview, truncated) = presentation_message(&original, false);
    assert!(truncated);
    let reasoning = preview["reasoning_content"].as_str().unwrap();
    assert!(reasoning.ends_with("latest thought"));
    assert!(!reasoning.contains("thinking start"));
    assert!(reasoning.len() <= crate::runtime::TRANSCRIPT_DISPLAY_BYTES);
    assert_eq!(
        preview["tool_calls"][0]["display_description"],
        "检查测试输出"
    );
    assert!(
        original["tool_calls"][0]
            .get("display_description")
            .is_none()
    );
    let clipped_args = preview["tool_calls"][0]["function"]["arguments"]
        .as_str()
        .unwrap();
    assert!(clipped_args.len() <= crate::runtime::TRANSCRIPT_TOOL_ARGS_BYTES);
    assert!(serde_json::from_str::<Value>(clipped_args).is_err());
    assert!(
        preview["content"]
            .as_str()
            .unwrap()
            .starts_with("reply start")
    );
    assert!(
        original["reasoning_content"]
            .as_str()
            .unwrap()
            .starts_with("thinking start")
    );
}

#[tokio::test]
async fn l2_summary_disables_reasoning_while_the_main_request_keeps_the_frozen_effort() {
    let summary_json = json!({
        "goal": "bounded continuation",
        "constraints": ["keep the frozen step"],
        "completed": [{"action":"seeded history","result_ref":"event:seed","unknown":false}],
        "open": ["finish the task"],
        "risks": ["none"],
        "next": ["answer with done"]
    });
    let (f, ()) = fixture_profile_seeded_with_output(
        vec![
            text(&serde_json::to_string(&summary_json).unwrap()),
            text("done"),
        ],
        RuntimeSettings {
            context_budget_tokens: Some(
                128 * 1024
                    + 24000
                    + H06_TOOL_SCHEMA_BUDGET_DELTA
                    + H10_TOOL_SCHEMA_BUDGET_DELTA
                    + R01_TOOL_SCHEMA_BUDGET_DELTA
                    + DESCRIPTION_TOOL_SCHEMA_BUDGET_DELTA
                    + job_notice_main_schema_budget_delta(),
            ),
            compaction: crate::compaction::CompactionSettings {
                enabled: true,
                l1_keep_recent_messages: 2,
                ..Default::default()
            },
            ..RuntimeSettings::default()
        },
        Profile::DeepSeek,
        128 * 1024,
        Some(true),
        |_| (),
    )
    .await;
    f.runtime.hydrate(f.session).await.unwrap();
    f.runtime.bind_session_model(f.session).await.unwrap();
    for _ in 0..4 {
        let message = json!({"role":"user","content":"old".repeat(12000)});
        f.runtime
            .append(
                f.session,
                "user.message",
                json!({"message":message,"input_id":Uuid::new_v4(),
                    "operation_id":Uuid::new_v4(),"step_id":Uuid::new_v4(),
                    "injected_at":now()}),
            )
            .await
            .unwrap();
    }
    f.runtime.activate();
    f.runtime
        .submit(f.session, Uuid::new_v4(), "newest small".into())
        .await
        .unwrap();
    done(&f).await;
    let requests = f.mock.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 2, "one summary + one main request");
    let summary = &requests[0];
    assert_eq!(summary["thinking"], json!({"type":"disabled"}));
    assert!(summary.get("reasoning_effort").is_none());
    let main = &requests[1];
    assert_eq!(main["thinking"], json!({"type":"enabled"}));
    assert_eq!(main["reasoning_effort"], "max");
}

// WDC-005: a failed request build keeps the stable user-level reason but must
// carry the provider's real static code so diagnostics stay actionable.
#[tokio::test]
async fn request_build_failure_records_safe_provider_code_on_run_outcome() {
    let (f, ()) = fixture_profile_seeded_with_output(
        vec![text("prior answer without reasoning content")],
        RuntimeSettings::default(),
        Profile::DeepSeek,
        128,
        Some(true),
        |_| (),
    )
    .await;
    f.runtime.activate();
    f.runtime
        .submit(f.session, Uuid::new_v4(), "first turn".into())
        .await
        .unwrap();
    done(&f).await;
    assert_eq!(
        events(&f)
            .await
            .iter()
            .filter(|event| event.kind == "run.finished" && event.payload["status"] == "completed")
            .count(),
        1
    );

    // The second-turn history now has an assistant message without
    // reasoning_content while thinking and tools are enabled. Building the
    // request fails before any provider call.
    let secret = "sk-wdc005-must-not-leak-and-no-request-body";
    f.runtime
        .submit(f.session, Uuid::new_v4(), format!("second turn {secret}"))
        .await
        .unwrap();
    done(&f).await;

    // With Wave S4/R1 continuation_reset, incompatible DeepSeek missing-reasoning
    // history resets cleanly without failing the run or leaking user secrets.
    let history = events(&f).await;
    let resets: Vec<_> = history
        .iter()
        .filter(|event| {
            event.kind == "request.snapshot" && event.payload["continuation_reset"] == true
        })
        .collect();
    assert!(
        !resets.is_empty(),
        "expected clean continuation_reset snapshot"
    );
    let finished = &resets[0].payload;
    assert!(!finished.to_string().contains(secret));
}

// A build failure outside the continuation/image special cases still yields a
// safe static provider code under the unchanged invalid_model_request fallback.
#[tokio::test]
async fn unknown_request_build_failure_keeps_stable_fallback_and_safe_code() {
    let f = fixture(Vec::new(), RuntimeSettings::default()).await;
    let (_, step) = admission_owner(&f).await;
    let error = RuntimeService::build_body_with_config(
        &step.model.config,
        &[json!({"role":"user","content":42})],
        &[],
    )
    .unwrap_err();
    assert_eq!(error.message, "context is not a legal provider request");
    let data = error
        .data
        .as_ref()
        .expect("build failure carries structured data");
    assert_eq!(data["reason"], "invalid_model_request");
    assert_eq!(data["provider_code"], "message_content_type");
    assert_eq!(data["provider_kind"], "unsupported");
    assert_eq!(data["phase"], "request_build");
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum NotifyRaceSite {
    ApprovalRegistration,
    ApprovalWait,
    WaitControl,
    Drain,
    PostPrepareMain,
}

fn install_notify_race_gate(
    runtime: &RuntimeService,
    site: NotifyRaceSite,
) -> Arc<ModelAdmissionGate> {
    let gate = Arc::new(ModelAdmissionGate {
        entered: tokio::sync::Notify::new(),
        release: tokio::sync::Notify::new(),
    });
    runtime
        .notify_race_gates
        .lock()
        .unwrap()
        .insert(site, gate.clone());
    gate
}

pub(super) async fn pause_notify_race(runtime: &RuntimeService, site: NotifyRaceSite) {
    let gate = runtime.notify_race_gates.lock().unwrap().remove(&site);
    if let Some(gate) = gate {
        gate.entered.notify_one();
        gate.release.notified().await;
    }
}

#[tokio::test]
async fn stop_between_approval_persistence_and_registration_closes_the_request() {
    let f = fixture(
        vec![calls(&[(
            "write-file",
            "file.write",
            json!({"path":"stopped.txt","content":"blocked","create_new":true}),
        )])],
        RuntimeSettings::default(),
    )
    .await;
    let gate = install_notify_race_gate(&f.runtime, NotifyRaceSite::ApprovalRegistration);
    set_fixture_read_only(&f).await;
    submit(&f).await;
    tokio::time::timeout(Duration::from_secs(5), gate.entered.notified())
        .await
        .expect("approval request persisted");
    f.runtime
        .stop(f.session, StopMode::Immediate)
        .await
        .unwrap();
    gate.release.notify_one();
    done(&f).await;
    let session = f.session;
    let pending = f
        .runtime
        .db(move |s| s.pending_approval_ids(session))
        .await
        .unwrap();
    assert!(pending.is_empty());
    let history = events(&f).await;
    let decided: Vec<_> = history
        .iter()
        .filter(|e| e.kind == "approval.decided")
        .collect();
    assert_eq!(decided.len(), 1);
    assert_eq!(decided[0].payload["approved"], false);
    assert!(!history.iter().any(|e| e.kind == "tool.started"));
    assert!(!f.workspace.join("stopped.txt").exists());
}

#[tokio::test]
async fn approval_wait_honors_a_timely_decision_even_if_polled_after_expiry() {
    let f = fixture(vec![], RuntimeSettings::default()).await;
    let (run, _) = admission_owner(&f).await;
    let id = Uuid::new_v4();
    let deadline = Instant::now() + Duration::from_secs(60);
    let session = f.session;
    let cancel = f.runtime.token(session, run).unwrap();
    {
        let mut c = f.runtime.lock();
        c.sessions
            .get_mut(&session)
            .unwrap()
            .owner
            .as_mut()
            .unwrap()
            .waiting = Some(Waiting::new(id, run, deadline));
    }
    let gate = install_notify_race_gate(&f.runtime, NotifyRaceSite::ApprovalWait);
    let runtime = f.runtime.clone();
    let waiter = tokio::spawn(async move {
        runtime
            .wait_approval_decision(session, id, deadline, &cancel)
            .await
    });
    gate.entered.notified().await;
    {
        let mut c = f.runtime.lock();
        let owner = c
            .sessions
            .get_mut(&session)
            .unwrap()
            .owner
            .as_mut()
            .unwrap();
        owner.waiting.as_mut().unwrap().decision = Some(true);
    }
    f.runtime.changed.notify_waiters();
    // Both the original notification and the deadline are ready at the next poll.
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(61)).await;
    gate.release.notify_one();
    assert!(waiter.await.unwrap());
}

#[tokio::test]
async fn approval_wait_does_not_lose_notify_before_select() {
    let f = fixture(
        vec![
            calls(&[(
                "write-file",
                "file.write",
                json!({"path":"approved.txt","content":"ok","create_new":true}),
            )]),
            text("written"),
        ],
        RuntimeSettings {
            approval_timeout_seconds: 3,
            ..RuntimeSettings::default()
        },
    )
    .await;
    let gate = install_notify_race_gate(&f.runtime, NotifyRaceSite::ApprovalWait);
    set_fixture_read_only(&f).await;
    submit(&f).await;
    tokio::time::timeout(Duration::from_secs(5), gate.entered.notified())
        .await
        .expect("approval wait reached select boundary");
    let approval_id = f
        .runtime
        .lock()
        .sessions
        .get(&f.session)
        .and_then(|s| s.owner.as_ref())
        .and_then(|o| o.waiting.as_ref())
        .map(|w| w.id)
        .expect("pending approval installed");
    // Deliver decision + notify_waiters() while human_approval is paused AFTER
    // checking w.decision == None and BEFORE polling tokio::select!.
    let decided = f
        .runtime
        .approve(f.session, approval_id, true, "race test allow".into())
        .await
        .unwrap();
    assert_eq!(decided["effective"], true);
    gate.release.notify_one();

    let started = Instant::now();
    done(&f).await;
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "approval wait must wake immediately rather than timing out"
    );
    assert_eq!(
        std::fs::read_to_string(f.workspace.join("approved.txt")).unwrap(),
        "ok"
    );
}

#[tokio::test]
async fn wait_control_does_not_lose_notify_before_select() {
    let f = fixture(Vec::new(), RuntimeSettings::default()).await;
    let (run, step) = admission_owner(&f).await;
    f.runtime
        .lock()
        .sessions
        .get_mut(&f.session)
        .unwrap()
        .control_pending = true;
    let gate = install_notify_race_gate(&f.runtime, NotifyRaceSite::WaitControl);
    let runtime = f.runtime.clone();
    let session = f.session;
    let step_id = step.id;
    let waiter = tokio::spawn(async move { runtime.wait_control(session, run, step_id).await });
    tokio::time::timeout(Duration::from_secs(5), gate.entered.notified())
        .await
        .expect("wait_control reached select boundary");
    // Clear control_pending and fire notify_waiters() before select! polls.
    f.runtime
        .lock()
        .sessions
        .get_mut(&f.session)
        .unwrap()
        .control_pending = false;
    f.runtime.changed.notify_waiters();
    gate.release.notify_one();

    let result = tokio::time::timeout(Duration::from_secs(2), waiter)
        .await
        .expect("wait_control must wake immediately without hitting 30s timeout")
        .unwrap();
    result.unwrap();
}

#[tokio::test]
async fn drain_does_not_lose_notify_before_await() {
    let f = fixture(Vec::new(), RuntimeSettings::default()).await;
    f.runtime.leaders.store(1, Ordering::SeqCst);
    let gate = install_notify_race_gate(&f.runtime, NotifyRaceSite::Drain);
    let runtime = f.runtime.clone();
    let drainer = tokio::spawn(async move { runtime.drain(Duration::from_secs(5)).await });
    tokio::time::timeout(Duration::from_secs(5), gate.entered.notified())
        .await
        .expect("drain reached notified.await boundary");
    // Drop the last leader and fire notify_waiters() before notified.await polls.
    f.runtime.leaders.store(0, Ordering::SeqCst);
    f.runtime.changed.notify_waiters();
    gate.release.notify_one();

    let started = Instant::now();
    tokio::time::timeout(Duration::from_secs(2), drainer)
        .await
        .expect("drain must wake immediately rather than waiting full timeout")
        .unwrap();
    assert!(started.elapsed() < Duration::from_secs(2));
}

#[tokio::test]
async fn member_send_allowed_rejects_budget_exhausted_session() {
    let f = fixture(Vec::new(), RuntimeSettings::default()).await;
    f.runtime.hydrate(f.session).await.unwrap();
    assert!(f.runtime.member_send_allowed(f.session));
    f.runtime
        .lock()
        .sessions
        .get_mut(&f.session)
        .unwrap()
        .controls
        .budget_exhausted = true;
    assert!(!f.runtime.member_send_allowed(f.session));
}

#[tokio::test]
async fn disabled_compaction_with_queued_compact_and_skill_switch_recovers_without_abort() {
    let f = fixture(
        Vec::new(),
        RuntimeSettings {
            compaction: crate::compaction::CompactionSettings {
                enabled: false,
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .await;
    let (run, mut step) = admission_owner(&f).await;
    assert_eq!(
        f.runtime.queue_compact(f.session).await.unwrap()["already_queued"],
        false
    );
    // Concurrent skill selection changes before prepare_main_request runs.
    f.runtime.select_skill(f.session, None).await.unwrap();
    let mut manual_started = false;
    let Err(err) = f
        .runtime
        .prepare_main_request(f.session, run, &step, &[], &mut manual_started, &mut None)
        .await
    else {
        panic!("skill precheck must reject even when compaction is disabled");
    };
    assert!(skills::selection_changed(&err));
    assert!(!manual_started);
    // The queued /compact must NOT have been consumed by the rejected precheck.
    assert_eq!(
        f.runtime.queue_compact(f.session).await.unwrap()["already_queued"],
        true
    );

    // Full snapshot_main must re-freeze skills, consume /compact once, record
    // compaction_disabled once, and return a valid main snapshot instead of aborting.
    let (_snapshot_id, _body) = f
        .runtime
        .snapshot_main(f.session, run, &mut step, Vec::new(), None, None)
        .await
        .expect("snapshot_main must recover cleanly after skill re-freeze");
    let history = events(&f).await;
    let disabled_notes: Vec<_> = history
        .iter()
        .filter(|e| {
            e.kind == "audit.note"
                && e.payload["action"] == "manual_compact_failed"
                && e.payload["reason"] == "compaction_disabled"
        })
        .collect();
    assert_eq!(disabled_notes.len(), 1);
    assert_eq!(
        history
            .iter()
            .filter(|e| e.kind == "request.snapshot" && e.payload["purpose"] == "main")
            .count(),
        1
    );
}

#[tokio::test]
async fn manual_compact_without_l2_request_recovers_on_concurrent_skill_switch() {
    // When compaction is enabled (with l2_enabled=false) and /compact is queued,
    // prepare_main_request_plan consumes manual_compact, records
    // manual_compact_failed (l2_disabled), and returns Ok(None) without sending
    // any L2 request (owner.requests == requests_before). A racing skill switch
    // right between prepare_main_request_plan and snapshot_with must still retry
    // and succeed once without re-queuing manual_compact or duplicating the note.
    let f = fixture(
        Vec::new(),
        RuntimeSettings {
            compaction: crate::compaction::CompactionSettings {
                enabled: true,
                l2_enabled: false,
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .await;
    let (run, mut step) = admission_owner(&f).await;
    assert_eq!(
        f.runtime.queue_compact(f.session).await.unwrap()["already_queued"],
        false
    );
    let gate = install_notify_race_gate(&f.runtime, NotifyRaceSite::PostPrepareMain);
    let runtime = f.runtime.clone();
    let session = f.session;
    let task = tokio::spawn(async move {
        runtime
            .snapshot_main(session, run, &mut step, Vec::new(), None, None)
            .await
    });
    tokio::time::timeout(Duration::from_secs(5), gate.entered.notified())
        .await
        .expect("snapshot_main reached PostPrepareMain after consuming manual_compact");
    assert!(
        !f.runtime
            .lock()
            .sessions
            .get(&f.session)
            .unwrap()
            .manual_compact
            .eq(&ManualCompact::Queued),
        "manual_compact must already be consumed before the racing skill switch"
    );
    f.runtime.select_skill(f.session, None).await.unwrap();
    gate.release.notify_one();

    let (_snapshot_id, _body) = tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("snapshot_main must complete after skill re-freeze")
        .unwrap()
        .expect("snapshot_main must recover when no L2 request was sent");
    let history = events(&f).await;
    assert_eq!(
        history
            .iter()
            .filter(|e| e.kind == "request.snapshot" && e.payload["purpose"] == "main")
            .count(),
        1
    );
    let failed_notes: Vec<_> = history
        .iter()
        .filter(|e| {
            e.kind == "audit.note"
                && e.payload["action"] == "manual_compact_failed"
                && e.payload["reason"] == "l2_disabled"
        })
        .collect();
    assert_eq!(
        failed_notes.len(),
        1,
        "Ok(None) retry must not restore manual_compact or duplicate manual_compact_failed"
    );
    assert!(f.mock.requests.lock().unwrap().is_empty());
}

#[test]
fn bounded_transcript_row_preserves_global_turn_index() {
    let row = json!({
        "event_id": Uuid::new_v4(),
        "seq": "1",
        "type": "user.message",
        "created_at": "2026-12-11T01:36:00+00:00",
        "turn_index": 7,
        "injection": {"origin": "operator_verification"},
        "message": {"role": "user", "content": "x".repeat(1024)},
        "display_content": "x".repeat(1024),
    });
    let bounded = super::bounded_transcript_row(&row, 4096, false).unwrap();
    assert_eq!(bounded["turn_index"], 7);
    assert_eq!(bounded["injection"]["origin"], "operator_verification");
    assert_eq!(bounded["row_truncated"], true);
}
