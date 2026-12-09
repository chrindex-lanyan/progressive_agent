use super::*;
use crate::providers::chat::Profile;
use axum::{
    Json, Router,
    body::Bytes,
    extract::{FromRequest, Request, State},
    response::IntoResponse,
    routing::post,
};
use std::collections::VecDeque;

#[derive(Clone)]
struct Mock {
    replies: Arc<Mutex<VecDeque<Vec<u8>>>>,
    requests: Arc<Mutex<Vec<Value>>>,
    retry_bodies: Arc<std::sync::OnceLock<Mutex<Vec<Bytes>>>>,
    delay: Arc<Mutex<Option<Duration>>>,
    response_gate: Arc<Mutex<Option<Arc<Notify>>>>,
    fail_request: Arc<std::sync::atomic::AtomicUsize>,
}

async fn mock_responses(State(mock): State<Mock>, request: Request) -> axum::response::Response {
    // Capture original bytes only in the retry test, then use the usual JSON extractor.
    let request = if let Some(capture) = mock.retry_bodies.get() {
        let (parts, body) = request.into_parts();
        let bytes = axum::body::to_bytes(body, 2 * 1024 * 1024).await.unwrap();
        capture.lock().unwrap().push(bytes.clone());
        Request::from_parts(parts, bytes.into())
    } else {
        request
    };
    let Json(body) = match Json::<Value>::from_request(request, &mock).await {
        Ok(body) => body,
        Err(error) => return error.into_response(),
    };
    let number = {
        let mut requests = mock.requests.lock().unwrap();
        requests.push(body);
        requests.len()
    };
    if mock
        .fail_request
        .compare_exchange(number, 0, Ordering::SeqCst, Ordering::SeqCst)
        .is_ok()
    {
        return axum::http::StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    let gate = mock.response_gate.lock().unwrap().clone();
    if let Some(gate) = gate {
        gate.notified().await;
    }
    let delay = *mock.delay.lock().unwrap();
    if let Some(delay) = delay {
        tokio::time::sleep(delay).await;
    }
    let mut frame = mock
        .replies
        .lock()
        .unwrap()
        .pop_front()
        .unwrap_or_else(|| text_reply("scripted fallback"));
    if frame == b"__progress_update_from_result__" {
        let requests = mock.requests.lock().unwrap();
        let output = requests.last().unwrap()["input"]
            .as_array()
            .unwrap()
            .iter()
            .rev()
            .find(|item| item["type"] == "function_call_output")
            .unwrap();
        let outcome: Value = serde_json::from_str(output["output"].as_str().unwrap()).unwrap();
        assert_eq!(outcome["status"], "completed");
        let view = &outcome["result"];
        frame = continuation_named_tool_reply(
            "model_progress_update",
            "progress_update",
            json!({
                "expected_revision":view["revision"], "source_cutoff":view["source_cutoff"],
                "source_digest":view["source_digest"], "enabled":true,
                "document":crate::progress::Document { pending:vec!["MODEL_CHECKPOINT".into()], ..Default::default() },
            }),
        );
    }
    (
        [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
        frame,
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

async fn fixture(replies: Vec<Vec<u8>>, settings: RuntimeSettings) -> Fixture {
    fixture_with_effort(replies, settings, None).await
}

async fn fixture_with_effort(
    replies: Vec<Vec<u8>>,
    settings: RuntimeSettings,
    effort: Option<&str>,
) -> Fixture {
    fixture_with_images(replies, settings, effort, false).await
}

async fn fixture_with_images(
    replies: Vec<Vec<u8>>,
    settings: RuntimeSettings,
    effort: Option<&str>,
    vision_enabled: bool,
) -> Fixture {
    fixture_with_modes(replies, settings, effort, vision_enabled, None, false).await
}

async fn fixture_with_modes(
    replies: Vec<Vec<u8>>,
    settings: RuntimeSettings,
    effort: Option<&str>,
    vision_enabled: bool,
    thinking: Option<bool>,
    responses_unencrypted_reasoning_replay: bool,
) -> Fixture {
    let mock = Mock {
        replies: Arc::new(Mutex::new(replies.into())),
        requests: Arc::new(Mutex::new(Vec::new())),
        retry_bodies: Default::default(),
        delay: Arc::new(Mutex::new(None)),
        response_gate: Arc::new(Mutex::new(None)),
        fail_request: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let app = Router::new()
        .route("/responses", post(mock_responses))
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
            .create_session(Uuid::new_v4(), "responses vertical")
            .unwrap()
            .id;
        let tools = ToolHost::new(&workspace, crate::tools::ToolSettings::default()).unwrap();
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
        profile: Profile::OpenAiResponses,
        vision_enabled,
        base_url: format!("http://{address}"),
        model: "responses-wire".into(),
        thinking,
        reasoning_effort: effort.map(str::to_owned),
        responses_unencrypted_reasoning_replay,
        max_output_tokens: 64,
        connect_timeout_ms: 1000,
        idle_timeout_ms: 2000,
        total_timeout_ms: 5000,
        ..ProviderConfig::default()
    };
    let client =
        Arc::new(ChatClient::new(config.clone(), "loopback-responses-only".into()).unwrap());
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

fn usage() -> Value {
    json!({
        "input_tokens": 12,
        "input_tokens_details": { "cached_tokens": 4 },
        "output_tokens": 3,
        "output_tokens_details": { "reasoning_tokens": 1 },
        "total_tokens": 15,
    })
}

fn sse(events: &[Value]) -> Vec<u8> {
    let mut text = String::new();
    for event in events {
        text.push_str(&format!("data: {event}\n\n"));
    }
    text.into_bytes()
}

fn text_reply(text: &str) -> Vec<u8> {
    sse(&[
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
            "usage": usage()
        } }),
    ])
}

fn tool_reply(call_id: &str, name: &str, arguments: &str) -> Vec<u8> {
    let middle = arguments.len() / 2;
    let (first, second) = arguments.split_at(middle);
    sse(&[
        json!({ "type": "response.created", "response": { "id": "resp_tool", "status": "in_progress" } }),
        json!({ "type": "response.output_item.added", "output_index": 0,
            "item": { "type": "function_call", "id": "fc_1", "call_id": call_id,
                "name": name, "arguments": "" } }),
        json!({ "type": "response.function_call_arguments.delta", "item_id": "fc_1",
            "output_index": 0, "delta": first }),
        json!({ "type": "response.function_call_arguments.delta", "item_id": "fc_1",
            "output_index": 0, "delta": second }),
        json!({ "type": "response.function_call_arguments.done", "item_id": "fc_1",
            "output_index": 0, "arguments": arguments }),
        json!({ "type": "response.output_item.done", "output_index": 0,
            "item": { "type": "function_call", "id": "fc_1", "call_id": call_id,
                "name": name, "arguments": arguments, "status": "completed" } }),
        json!({ "type": "response.completed", "response": {
            "id": "resp_tool", "status": "completed",
            "output": [{ "type": "function_call", "id": "fc_1", "call_id": call_id,
                "name": name, "arguments": arguments }],
            "usage": usage()
        } }),
    ])
}

async fn submit(f: &Fixture, text: &str) {
    f.runtime.activate();
    f.runtime
        .submit(f.session, Uuid::new_v4(), text.to_owned())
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

fn history(f: &Fixture) -> Vec<JournalEvent> {
    let store = f.runtime.store.lock().unwrap();
    all_events(&store, f.session).unwrap()
}

async fn wait_requests(f: &Fixture, count: usize) {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if f.mock.requests.lock().unwrap().len() >= count {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("provider request was not admitted");
}

fn model_responses(events: &[JournalEvent]) -> Vec<&JournalEvent> {
    events
        .iter()
        .filter(|event| event.kind == "model.response")
        .collect()
}

#[tokio::test]
async fn live_model_switch_waiting_for_approval_preserves_old_request_and_uses_new_model() {
    let f = fixture_with_modes(
        vec![
            tool_reply(
                "live_approval",
                "file_write",
                r#"{"path":"pending.txt","content":"not approved","create_new":true,"description":"Prepare a local test file"}"#,
            ),
            text_reply("Finished without writing"),
        ],
        RuntimeSettings::default(),
        None,
        false,
        Some(false),
        false,
    )
    .await;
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
    let mut catalog = f.runtime.registry().catalog().clone();
    let provider = catalog.providers.get_mut("legacy").unwrap();
    let mut replacement = provider.models["default"].clone();
    replacement.wire_model = "responses-live-next".into();
    provider.models.insert("next".into(), replacement);
    f.runtime.install_catalog(
        Arc::new(
            ProviderRegistry::with_test_lookup(catalog, Arc::new(|_| Some("fake".into()))).unwrap(),
        ),
        CatalogSource::Config,
    );

    let mut events = f.runtime.events.subscribe();
    submit(&f, "Prepare a file, but wait for approval").await;
    let (run, approval) = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let waiting = {
                let coordinator = f.runtime.lock();
                coordinator.sessions[&f.session]
                    .owner
                    .as_ref()
                    .and_then(|owner| {
                        owner
                            .waiting
                            .as_ref()
                            .map(|waiting| (owner.run, waiting.id))
                    })
            };
            if let Some(waiting) = waiting {
                break waiting;
            }
            events.recv().await.unwrap();
        }
    })
    .await
    .expect("the old model did not reach manual approval");
    let before = history(&f);
    assert_eq!(model_responses(&before).len(), 1);
    assert!(!before.iter().any(|event| event.kind == "tool.result"));
    let original = before
        .iter()
        .find(|event| event.kind == "request.snapshot" && event.payload["purpose"] == "main")
        .unwrap();
    assert_eq!(
        original.payload["provider_config"]["model"],
        "responses-wire"
    );

    let saved = f
        .runtime
        .select_model(
            f.session,
            Uuid::new_v4(),
            ModelSelection {
                provider_id: "legacy".into(),
                model_id: "next".into(),
            },
        )
        .await
        .unwrap();
    assert_eq!(saved["metadata"]["selection"]["model_id"], "next");
    assert_eq!(f.mock.requests.lock().unwrap().len(), 1);
    {
        let coordinator = f.runtime.lock();
        let owner = coordinator.sessions[&f.session].owner.as_ref().unwrap();
        assert_eq!(owner.run, run);
        assert_eq!(owner.waiting.as_ref().unwrap().id, approval);
        assert!(!owner.cancel.is_cancelled());
    }
    assert!(!f.workspace.join("pending.txt").exists());
    f.runtime
        .approve(f.session, approval, false, "Do not write".into())
        .await
        .unwrap();
    done(&f).await;

    let requests = f.mock.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0]["model"], "responses-wire");
    assert_eq!(requests[1]["model"], "responses-live-next");
    assert!(requests[1]["input"].as_array().unwrap().iter().any(|item| {
        item["type"] == "function_call_output"
            && item["call_id"] == "live_approval"
            && item["output"].as_str().unwrap().contains("approval_denied")
    }));
    assert!(!f.workspace.join("pending.txt").exists());
    let after = history(&f);
    let main: Vec<_> = after
        .iter()
        .filter(|event| event.kind == "request.snapshot" && event.payload["purpose"] == "main")
        .collect();
    assert_eq!(main.len(), 2);
    assert_eq!(main[0].event_id, original.event_id);
    assert_eq!(main[0].payload, original.payload);
    assert_eq!(main[1].payload["run_id"], json!(run));
    assert_eq!(main[1].payload["selection"]["model_id"], "next");
    assert_eq!(
        f.runtime.replay(f.session).await.unwrap()["replayable"],
        true
    );
}

#[tokio::test]
async fn responses_unsupported_continuation_blocks_tool_dispatch_without_retry_and_replays() {
    let call = json!({"type":"function_call","id":"fc_guard","call_id":"call_guard",
        "name":"file_read","arguments":"{\"description\":\"Check test input\",\"path\":\"source.txt\"}"});
    let reply = sse(&[
        json!({"type":"response.output_item.done","output_index":0,"item":call}),
        json!({"type":"response.completed","response":{"id":"resp_guard","status":"completed",
            "output":[call,{"type":"reasoning","id":"rs_guard","summary":[],
                "encrypted_content":"UNSUPPORTED_OPAQUE_SENTINEL"}],"usage":usage()}}),
    ]);
    let f = fixture(
        vec![reply],
        RuntimeSettings {
            context_budget_tokens: Some(1_048_576),
            ..RuntimeSettings::default()
        },
    )
    .await;
    std::fs::write(f.workspace.join("source.txt"), "tool must not read this").unwrap();
    submit(&f, "read the file").await;
    done(&f).await;
    assert_eq!(f.mock.requests.lock().unwrap().len(), 1);
    let events = history(&f);
    assert!(model_responses(&events).is_empty());
    assert!(!events.iter().any(|e| matches!(
        e.kind.as_str(),
        "tool.started" | "tool.result" | "approval.requested"
    )));
    let failure = events
        .iter()
        .find(|e| e.kind == "model.failed")
        .expect("provider failure must be recorded");
    assert_eq!(
        failure.payload["code"],
        "response_continuation_not_supported"
    );
    assert_eq!(failure.payload["retryable"], false);
    assert!(
        !serde_json::to_string(&failure.payload)
            .unwrap()
            .contains("UNSUPPORTED_OPAQUE_SENTINEL")
    );
    let replay = f.runtime.replay(f.session).await.unwrap();
    assert_eq!(replay["replayable"], true);
    assert_eq!(replay["network_called"], false);
    assert_eq!(replay["requests"].as_array().unwrap().len(), 1);
    assert!(
        replay["requests"]
            .as_array()
            .unwrap()
            .iter()
            .all(|r| r["matches"] == true)
    );
    let bundle = crate::bundle::build_export(
        &f.runtime.store.lock().unwrap(),
        f.session,
        Default::default(),
        &CancellationToken::new(),
    )
    .unwrap();
    assert_eq!(
        crate::bundle::verify_bundle(&bundle.bytes).unwrap()["verified"],
        true
    );
    assert_eq!(f.mock.requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn responses_text_turn_persists_usage_and_replays() {
    let f = fixture(
        vec![text_reply("Hello from Responses")],
        RuntimeSettings {
            context_budget_tokens: Some(1_048_576),
            ..RuntimeSettings::default()
        },
    )
    .await;
    submit(&f, "Please answer with one sentence").await;
    done(&f).await;

    let requests = f.mock.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 1);
    let body = &requests[0];
    assert_eq!(body["model"], "responses-wire");
    assert_eq!(body["stream"], true);
    assert_eq!(body["store"], false);
    assert_eq!(body["max_output_tokens"], 64);
    assert!(body.get("messages").is_none());
    assert!(body.get("stream_options").is_none());
    assert!(
        !body["instructions"]
            .as_str()
            .unwrap()
            .contains("Frozen step clock")
    );
    assert_eq!(body["input"][0]["type"], "message");
    assert_eq!(body["input"][0]["role"], "user");
    assert_eq!(body["input"][0]["content"][0]["type"], "input_text");
    assert!(
        body["input"][0]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("Please answer with one sentence")
    );

    let events = history(&f);
    let responses = model_responses(&events);
    assert_eq!(responses.len(), 1);
    assert_eq!(
        responses[0].payload["message"]["content"],
        "Hello from Responses"
    );
    assert_eq!(responses[0].payload["finish_reason"], "stop");
    assert_eq!(responses[0].payload["usage"]["prompt_tokens"], 12);
    assert_eq!(responses[0].payload["usage"]["completion_tokens"], 3);
    assert_eq!(responses[0].payload["usage"]["total_tokens"], 15);
    assert_eq!(
        responses[0].payload["usage"]["prompt_tokens_details"]["cached_tokens"],
        4
    );
    assert!(
        responses[0].payload["usage"].get("input_tokens").is_none(),
        "additive provider aliases must not be persisted"
    );
    assert!(
        events
            .iter()
            .any(|event| event.kind == "run.finished" && event.payload["status"] == "completed")
    );

    let replay = f.runtime.replay(f.session).await.unwrap();
    assert_eq!(replay["replayable"], true);
    assert_eq!(replay["network_called"], false);
    let replay_requests = replay["requests"].as_array().unwrap();
    assert_eq!(replay_requests.len(), 1);
    assert_eq!(replay_requests[0]["matches"], true);
    assert_eq!(replay_requests[0]["projection_version"], 2);
}

#[tokio::test]
async fn responses_text_l2_projects_only_assistant_text_and_replays_v4() {
    let summary = json!({
        "goal": "retain the prior goal", "constraints": [], "completed": [],
        "open": [], "risks": [], "next": [],
    });
    let f = fixture(
        vec![
            text_reply("first reply"),
            text_reply(&summary.to_string()),
            text_reply("reply after compaction"),
        ],
        RuntimeSettings {
            compaction: crate::compaction::CompactionSettings {
                enabled: true,
                l1_keep_recent_messages: 2,
                ..Default::default()
            },
            ..RuntimeSettings::default()
        },
    )
    .await;
    const OLD: &str = "TEXT_RESPONSES_OLDER_CONTEXT";
    const NEW: &str = "TEXT_RESPONSES_RECENT_CONTEXT";
    submit(&f, &OLD.repeat(200)).await;
    done(&f).await;
    assert_eq!(
        f.runtime.request_compact(f.session).await.unwrap()["queued"],
        true,
    );
    submit(&f, NEW).await;
    done(&f).await;

    let requests = f.mock.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 3);
    assert!(requests[1]["tools"].is_null() || requests[1]["tools"] == json!([]));
    assert!(requests[1].to_string().contains(OLD));
    let main = &requests[2];
    assert_eq!(main["instructions"], requests[0]["instructions"]);
    assert_eq!(main["tools"], requests[0]["tools"]);
    assert!(!main.to_string().contains(OLD));
    assert!(main.to_string().contains(NEW));
    let input = main["input"].as_array().unwrap();
    let summaries: Vec<_> = input
        .iter()
        .filter(|item| {
            item["content"][0]["text"]
                .as_str()
                .is_some_and(|text| text.starts_with(crate::compaction::L2_SUMMARY_PREFIX))
        })
        .collect();
    assert_eq!(summaries.len(), 1);
    let summary = summaries[0];
    assert_eq!(summary["role"], "assistant");
    assert_eq!(summary["type"], "message");
    assert_eq!(summary["content"][0]["type"], "output_text");
    assert!(
        summary["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("retain the prior goal")
    );
    assert!(
        !main
            .to_string()
            .contains(crate::compaction::L2_SYNTHETIC_REASONING)
    );
    assert!(main.get("include").is_none());
    assert!(input.iter().all(|item| item["type"] != "reasoning"));
    let events = history(&f);
    assert!(events.iter().any(|event| event.kind == "context.summary"));
    assert!(events.iter().any(|event| event.kind == "model.response"
        && event.payload["message"]["content"] == "reply after compaction"));
    let replay = f.runtime.replay(f.session).await.unwrap();
    assert_eq!(replay["replayable"], true);
    assert_eq!(replay["network_called"], false);
    let replay_requests = replay["requests"].as_array().unwrap();
    assert_eq!(replay_requests.len(), 3);
    assert_eq!(replay_requests[2]["projection_version"], 4);
    assert!(
        replay_requests
            .iter()
            .all(|request| request["matches"] == true)
    );
}

#[test]
fn responses_text_l2_does_not_allow_reasoning_in_ordinary_history() {
    let config = ProviderConfig {
        profile: Profile::OpenAiResponses,
        ..ProviderConfig::default()
    };
    for value in [
        "arbitrary reasoning from history",
        crate::compaction::L2_SYNTHETIC_REASONING,
    ] {
        let messages = [
            json!({"role": "system", "content": "stable instructions"}),
            json!({
                "role": "assistant",
                "content": format!("{}\nnot a generated summary", crate::compaction::L2_SUMMARY_PREFIX),
                "reasoning_content": value,
            }),
        ];
        let error = crate::providers::chat::build_request(&config, &messages, &[]).unwrap_err();
        assert_eq!(error.code(), "unknown_message_field");
    }
}

#[tokio::test]
async fn responses_tool_turn_carries_function_call_output_and_replays() {
    verify_responses_tool_turn(None).await;
}

#[tokio::test]
async fn responses_tool_turn_keeps_thinking_off_through_http_and_replay() {
    verify_responses_tool_turn(Some(false)).await;
}

async fn verify_responses_tool_turn(thinking: Option<bool>) {
    let source = "vertical source content\n";
    let call_id = "call_vertical_1";
    let arguments = "{\"description\":\"Check test input\",\"path\":\"source.txt\"}";
    let f = fixture_with_modes(
        vec![
            text_reply("first turn"),
            tool_reply(call_id, "file_read", arguments),
            text_reply("tool turn done"),
        ],
        RuntimeSettings {
            context_budget_tokens: Some(1_048_576),
            ..RuntimeSettings::default()
        },
        None,
        false,
        thinking,
        false,
    )
    .await;
    std::fs::write(f.workspace.join("source.txt"), source).unwrap();

    submit(&f, "first request").await;
    done(&f).await;
    submit(&f, "now use the tool").await;
    done(&f).await;

    let requests = f.mock.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 3, "one request per model call");
    for request in &requests {
        let expected = (thinking == Some(false)).then(|| json!({"effort":"none"}));
        assert_eq!(request.get("reasoning"), expected.as_ref());
        assert!(request.get("include").is_none());
    }
    let first = &requests[0];
    assert_eq!(first["input"].as_array().unwrap().len(), 1);
    // The tool-response request sees no function call yet.
    assert!(
        !requests[1]["input"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["type"] == "function_call")
    );
    let third = &requests[2];
    assert_eq!(third["model"], "responses-wire");
    let input = third["input"].as_array().unwrap();
    let call = input
        .iter()
        .find(|item| item["type"] == "function_call")
        .expect("function_call must be replayed in the next request");
    assert_eq!(call["call_id"], call_id);
    assert_eq!(call["name"], "file_read");
    assert_eq!(call["arguments"], arguments);
    let output = input
        .iter()
        .find(|item| item["type"] == "function_call_output")
        .expect("function_call_output must follow the call");
    assert_eq!(output["call_id"], call_id);
    assert!(
        output["output"]
            .as_str()
            .unwrap()
            .contains("vertical source content"),
        "tool output: {}",
        output["output"]
    );
    assert!(third.get("messages").is_none());
    assert!(third.get("previous_response_id").is_none());

    let events = history(&f);
    let responses = model_responses(&events);
    assert_eq!(responses.len(), 3);
    assert_eq!(responses[0].payload["message"]["content"], "first turn");
    assert_eq!(responses[1].payload["finish_reason"], "tool_calls");
    assert_eq!(
        responses[1].payload["message"]["tool_calls"][0]["id"],
        call_id
    );
    assert_eq!(responses[2].payload["message"]["content"], "tool turn done");
    assert_eq!(responses[2].payload["finish_reason"], "stop");
    for response in &responses {
        assert_eq!(response.payload["usage"]["prompt_tokens"], 12);
        assert_eq!(response.payload["usage"]["completion_tokens"], 3);
        assert_eq!(response.payload["usage"]["total_tokens"], 15);
    }
    let tool_results: Vec<_> = events
        .iter()
        .filter(|event| event.kind == "tool.result")
        .collect();
    assert_eq!(tool_results.len(), 1);
    assert_eq!(tool_results[0].payload["status"], "completed");
    assert_eq!(tool_results[0].payload["provider_tool_id"], call_id);

    let replay = f.runtime.replay(f.session).await.unwrap();
    assert_eq!(replay["replayable"], true);
    let replay_requests = replay["requests"].as_array().unwrap();
    assert_eq!(replay_requests.len(), 3);
    assert!(replay_requests.iter().all(|entry| entry["matches"] == true));
}

#[tokio::test]
async fn responses_cancellation_settles_without_provider_response() {
    let f = fixture(
        vec![text_reply("unreachable")],
        RuntimeSettings {
            context_budget_tokens: Some(1_048_576),
            ..RuntimeSettings::default()
        },
    )
    .await;
    *f.mock.delay.lock().unwrap() = Some(Duration::from_secs(5));
    submit(&f, "cancel this request").await;
    wait_requests(&f, 1).await;
    f.runtime
        .stop(f.session, StopMode::Immediate)
        .await
        .unwrap();
    done(&f).await;

    let events = history(&f);
    assert!(model_responses(&events).is_empty());
    assert!(
        events
            .iter()
            .any(|event| event.kind == "model.failed" && event.payload["kind"] == "cancelled"),
        "cancellation must be audited as a non-retryable provider failure"
    );
    assert!(
        events
            .iter()
            .any(|event| { event.kind == "run.finished" && event.payload["status"] == "stopped" })
    );
}

fn reasoning_output(suffix: &str, encrypted: &str) -> Value {
    json!({"type":"reasoning","id":format!("rs_{suffix}"),"summary":[],"encrypted_content":encrypted,"status":"completed"})
}

fn continuation_reply(suffix: &str, tool: bool, encrypted: &str) -> Vec<u8> {
    let visible = if tool {
        json!({"type":"function_call","id":format!("fc_{suffix}"),"call_id":format!("call_{suffix}"),
            "name":"file_read","arguments":"{\"description\":\"Check test input\",\"path\":\"source.txt\"}","status":"completed"})
    } else {
        json!({"type":"message","id":format!("msg_{suffix}"),"role":"assistant","status":"completed",
            "phase":"final_answer","content":[{"type":"output_text","text":format!("answer {suffix}"),"annotations":[]}]})
    };
    let output = vec![reasoning_output(suffix, encrypted), visible];
    let mut events:Vec<Value>=output.iter().enumerate().map(|(index,item)|
        json!({"type":"response.output_item.done","output_index":index,"item":item})).collect();
    events.push(json!({"type":"response.completed","response":{"id":format!("resp_{suffix}"),"status":"completed","output":output,"usage":usage()}}));
    sse(&events)
}

async fn reopen_continuation_fixture(f: &mut Fixture) {
    f.runtime.shutdown();
    done(f).await;
    assert_eq!(f.runtime.leaders.load(Ordering::SeqCst), 0);
    let store = f.runtime.store.clone();
    let data = f._temp.path().join("data");
    let scratch = f._temp.path().join("continuation-reopen-scratch");
    let workspace = f.workspace.clone();
    tokio::task::spawn_blocking(move || {
        let replacement = Storage::open(&scratch, &workspace).unwrap();
        let mut guard = store.lock().unwrap();
        drop(std::mem::replace(&mut *guard, replacement));
        *guard = Storage::open(&data, &workspace).unwrap();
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
    assert_ne!(runtime.generation, f.runtime.generation);
    runtime.recover().await.unwrap();
    runtime.recover().await.unwrap();
    f.runtime = runtime;
}

#[tokio::test]
async fn image_input_responses_encrypted_tools_retry_reopen_preserve_original() {
    let mut f = fixture_with_images(
        vec![
            continuation_reply("image_one", true, "IMAGE_ENCRYPTED_ONE"),
            continuation_reply("image_two", false, "IMAGE_ENCRYPTED_TWO"),
            continuation_reply("image_three", false, "IMAGE_ENCRYPTED_THREE"),
        ],
        RuntimeSettings {
            context_budget_tokens: Some(1_048_576),
            ..Default::default()
        },
        Some("medium"),
        true,
    )
    .await;
    let bytes = crate::images::tests::png_bytes(2, 3, false);
    std::fs::write(f.workspace.join("original.png"), &bytes).unwrap();
    std::fs::write(f.workspace.join("source.txt"), "tool source").unwrap();
    f.mock.fail_request.store(2, Ordering::SeqCst);
    f.runtime.activate();
    f.runtime
        .submit_with_images(
            f.session,
            Uuid::new_v4(),
            "describe original".into(),
            vec![crate::images::ImageSource {
                path: "original.png".into(),
            }],
        )
        .await
        .unwrap();
    done(&f).await;
    let requests = f.mock.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[1], requests[2]);
    let image = requests[0]["input"][0]["content"][1].clone();
    assert_eq!(image["type"], "input_image");
    assert_eq!(requests[1]["input"][0]["content"][1], image);
    assert!(requests[1].to_string().contains("IMAGE_ENCRYPTED_ONE"));
    std::fs::remove_file(f.workspace.join("original.png")).unwrap();
    reopen_continuation_fixture(&mut f).await;
    submit(&f, "continue after restart").await;
    done(&f).await;
    assert_eq!(f.mock.requests.lock().unwrap().len(), 4);
    assert_eq!(
        f.mock.requests.lock().unwrap()[3]["input"][0]["content"][1],
        image
    );
    super::tests::image_tests::assert_image_evidence(&f.runtime, f.session, &bytes).await;
}

fn configuration_effort(f: &Fixture, effort: &str) {
    let mut catalog = f.runtime.registry().catalog().clone();
    let model = catalog
        .providers
        .get_mut("legacy")
        .unwrap()
        .models
        .get_mut("default")
        .unwrap();
    model.responses_configuration_updates = true;
    model.thinking = true;
    model.thinking_levels = vec!["low".into(), "high".into()];
    model.default_thinking_level = Some(effort.into());
    model.thinking_level_map = ["low", "high"]
        .into_iter()
        .map(|level| {
            (
                level.into(),
                crate::providers::catalog::ThinkingLevelMapping {
                    thinking: None,
                    reasoning_effort: Some(level.into()),
                    ..Default::default()
                },
            )
        })
        .collect();
    f.runtime.install_catalog(
        Arc::new(
            ProviderRegistry::with_test_lookup(catalog, Arc::new(|_| Some("fake".into()))).unwrap(),
        ),
        CatalogSource::Config,
    );
}

#[tokio::test]
async fn responses_configuration_effort_retry_reopen_revert_and_export() {
    let mut f = fixture_with_effort(
        vec![
            continuation_reply("effort_anchor", false, "OPAQUE_ANCHOR"),
            continuation_reply("effort_read", true, "OPAQUE_READ"),
            continuation_reply("effort_result", false, "OPAQUE_RESULT"),
            continuation_reply("effort_reopen", false, "OPAQUE_REOPEN"),
            continuation_reply("effort_revert", false, "OPAQUE_REVERT"),
        ],
        RuntimeSettings {
            context_budget_tokens: Some(1_048_576),
            ..Default::default()
        },
        Some("low"),
    )
    .await;
    configuration_effort(&f, "low");
    save_continuation_progress(&f, true, "EFFORT_PROGRESS").await;
    std::fs::write(f.workspace.join("source.txt"), "effort source").unwrap();
    submit(&f, "establish low effort").await;
    done(&f).await;
    configuration_effort(&f, "high");
    std::fs::write(
        f.workspace.join("AGENTS.md"),
        "Instructions alongside higher effort.\n",
    )
    .unwrap();
    save_continuation_progress(&f, true, "EFFORT_PROGRESS_CHANGED").await;
    f.mock.fail_request.store(2, Ordering::SeqCst);
    submit(&f, "read with high effort").await;
    done(&f).await;
    assert_eq!(f.mock.requests.lock().unwrap().len(), 4);
    reopen_continuation_fixture(&mut f).await;
    assert_eq!(f.mock.requests.lock().unwrap().len(), 4);
    configuration_effort(&f, "high");
    submit(&f, "keep high effort after restart").await;
    done(&f).await;
    configuration_effort(&f, "low");
    submit(&f, "restore low effort").await;
    done(&f).await;
    let requests = f.mock.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 6);
    assert_eq!(requests[1], requests[2]);
    for (index, request) in requests.iter().enumerate() {
        assert_eq!(request["reasoning"]["effort"], "low");
        assert_eq!(request["instructions"], requests[0]["instructions"]);
        assert_eq!(request["tools"], requests[0]["tools"]);
        assert_eq!(
            request["input"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|item| item["type"] == "configuration_update")
                .count(),
            if index == 0 {
                0
            } else if index == 5 {
                2
            } else {
                1
            }
        );
    }
    for pair in requests.windows(2) {
        let before = pair[0]["input"].as_array().unwrap();
        assert_eq!(
            &pair[1]["input"].as_array().unwrap()[..before.len()],
            before.as_slice()
        );
    }
    assert_eq!(
        f.runtime.replay(f.session).await.unwrap()["replayable"],
        true
    );
    let store = f.runtime.store.lock().unwrap();
    let events = all_events(&store, f.session).unwrap();
    assert_eq!(model_responses(&events).len(), 5);
    assert!(events.iter().any(|event| event.kind == "request.snapshot"
        && event.payload["provider_config"]["reasoning_effort"] == "high"));
    assert_eq!(
        events
            .iter()
            .filter(|event| event.kind == "tool.started")
            .count(),
        1
    );
    let bundle = crate::bundle::build_export(
        &store,
        f.session,
        Default::default(),
        &CancellationToken::new(),
    )
    .unwrap();
    assert_eq!(
        crate::bundle::verify_bundle(&bundle.bytes).unwrap()["verified"],
        true
    );
    let final_index = events
        .iter()
        .rposition(|event| event.kind == "model.response")
        .unwrap();
    let original = message_from(&store, &events[final_index]).unwrap();
    for variant in 0..6 {
        let mut changed = events.clone();
        changed[final_index]
            .payload
            .as_object_mut()
            .unwrap()
            .remove("message_asset");
        changed[final_index].payload["message"] = original.clone();
        let carrier = &mut changed[final_index].payload["message"]["provider_continuation"];
        match variant {
            0 => carrier["request_reasoning_effort"] = json!("high"),
            1 => carrier["reasoning_effort"] = json!("high"),
            2 => carrier["configuration_update"]["index"] = json!(0),
            3 => carrier["configuration_update"]["item"]["reasoning"]["effort"] = json!("high"),
            4 => {
                carrier
                    .as_object_mut()
                    .unwrap()
                    .remove("configuration_update");
            }
            _ => {
                carrier["contract"] = json!("open_ai_responses/reasoning-v4");
                carrier
                    .as_object_mut()
                    .unwrap()
                    .remove("request_reasoning_effort");
                carrier
                    .as_object_mut()
                    .unwrap()
                    .remove("configuration_update");
                changed[final_index].payload["metadata"]["profile_version"] = json!(3);
            }
        }
        assert!(
            replay_events(f.session, &changed, &|reference| store
                .read_asset(reference))
            .is_err(),
            "variant {variant}"
        );
    }
    assert_eq!(f.mock.requests.lock().unwrap().len(), 6);
}

#[tokio::test]
async fn responses_configuration_not_sent_reopens_with_one_update_after_explicit_resume() {
    let mut f = fixture_with_effort(
        vec![
            continuation_reply("effort_stop_anchor", false, "OPAQUE_ANCHOR"),
            continuation_reply("effort_stop_resumed", false, "OPAQUE_RESUMED"),
        ],
        RuntimeSettings {
            context_budget_tokens: Some(1_048_576),
            ..Default::default()
        },
        Some("low"),
    )
    .await;
    configuration_effort(&f, "low");
    submit(&f, "anchor low effort").await;
    done(&f).await;
    configuration_effort(&f, "high");
    let gate = Arc::new(ModelAdmissionGate {
        entered: Notify::new(),
        release: Notify::new(),
    });
    *f.runtime.model_admission_gate.lock().unwrap() = Some(gate.clone());
    submit(&f, "stop before high effort").await;
    tokio::time::timeout(Duration::from_secs(5), gate.entered.notified())
        .await
        .unwrap();
    f.runtime
        .stop(f.session, StopMode::Immediate)
        .await
        .unwrap();
    gate.release.notify_one();
    done(&f).await;
    assert_eq!(f.mock.requests.lock().unwrap().len(), 1);
    assert!(
        history(&f)
            .iter()
            .any(|event| event.kind == "audit.note" && event.payload["action"] == "model_not_sent")
    );
    assert_eq!(
        f.runtime.replay(f.session).await.unwrap()["replayable"],
        true
    );
    reopen_continuation_fixture(&mut f).await;
    configuration_effort(&f, "high");
    submit(&f, "queue high effort after restart").await;
    done(&f).await;
    assert_eq!(f.mock.requests.lock().unwrap().len(), 1);
    f.runtime.resume(f.session, false).await.unwrap();
    done(&f).await;
    let requests = f.mock.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[1]["reasoning"]["effort"], "low");
    assert_eq!(
        requests[1]["input"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|item| item["type"] == "configuration_update")
            .count(),
        1
    );
    assert_eq!(
        f.runtime.replay(f.session).await.unwrap()["replayable"],
        true
    );
    let store = f.runtime.store.lock().unwrap();
    let bundle = crate::bundle::build_export(
        &store,
        f.session,
        Default::default(),
        &CancellationToken::new(),
    )
    .unwrap();
    assert_eq!(
        crate::bundle::verify_bundle(&bundle.bytes).unwrap()["verified"],
        true
    );
}

#[tokio::test]
async fn responses_configuration_tool_only_boundary_blocks_until_new_user_input() {
    let f = fixture_with_effort(
        vec![
            continuation_reply("effort_tool_boundary", true, "OPAQUE_TOOL"),
            continuation_reply("effort_user_boundary", false, "OPAQUE_USER"),
        ],
        RuntimeSettings {
            context_budget_tokens: Some(1_048_576),
            ..Default::default()
        },
        Some("low"),
    )
    .await;
    configuration_effort(&f, "low");
    std::fs::write(f.workspace.join("source.txt"), "boundary source").unwrap();
    let gate = Arc::new(Notify::new());
    *f.mock.response_gate.lock().unwrap() = Some(gate.clone());
    submit(&f, "read before changing effort").await;
    wait_requests(&f, 1).await;
    configuration_effort(&f, "high");
    gate.notify_one();
    done(&f).await;
    assert_eq!(f.mock.requests.lock().unwrap().len(), 1);
    let events = history(&f);
    assert_eq!(model_responses(&events).len(), 1);
    assert_eq!(
        events
            .iter()
            .filter(|event| event.kind == "tool.started")
            .count(),
        1
    );
    assert!(events.iter().any(|event| event.kind == "audit.note"
        && event.payload["action"] == "provider_continuation_blocked"
        && event.payload["code"] == "continuation_configuration_requires_user_boundary"));
    *f.mock.response_gate.lock().unwrap() = None;
    submit(&f, "continue with the new effort at a user boundary").await;
    done(&f).await;
    let requests = f.mock.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[1]["reasoning"]["effort"], "low");
    assert_eq!(
        requests[1]["input"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|item| item["type"] == "configuration_update")
            .count(),
        1
    );
    assert_eq!(
        f.runtime.replay(f.session).await.unwrap()["replayable"],
        true
    );
}

fn dynamic_tools(f: &Fixture, exposed: bool) {
    let mut catalog = f.runtime.registry().catalog().clone();
    let model = catalog
        .providers
        .get_mut("legacy")
        .unwrap()
        .models
        .get_mut("default")
        .unwrap();
    model.responses_dynamic_tools = true;
    model.tools = exposed;
    f.runtime.install_catalog(
        Arc::new(
            ProviderRegistry::with_test_lookup(catalog, Arc::new(|_| Some("fake".into()))).unwrap(),
        ),
        CatalogSource::Config,
    );
}

#[tokio::test]
async fn team_mode_dynamic_responses_notices_match_tools_and_replay_after_reopen() {
    let mut f = fixture_with_effort(
        vec![
            continuation_reply("team_off", false, "TEAM_ANCHOR"),
            continuation_reply("team_on", false, "TEAM_ON"),
            continuation_reply("team_off_again", false, "TEAM_OFF"),
        ],
        RuntimeSettings {
            context_budget_tokens: Some(1_048_576),
            ..Default::default()
        },
        Some("medium"),
    )
    .await;
    dynamic_tools(&f, true);
    submit(&f, "anchor with teams off").await;
    done(&f).await;

    let on = f
        .runtime
        .set_session_team_mode(f.session, true)
        .await
        .unwrap();
    assert_eq!(on["notice_queued"], true);
    let repeated = f
        .runtime
        .set_session_team_mode(f.session, true)
        .await
        .unwrap();
    assert_eq!(repeated["changed"], false);
    assert_eq!(repeated["notice_queued"], false);
    assert_eq!(
        f.mock.requests.lock().unwrap().len(),
        1,
        "the switch is not model input"
    );
    submit(&f, "use the new registry").await;
    done(&f).await;

    reopen_continuation_fixture(&mut f).await;
    dynamic_tools(&f, true);
    assert!(
        f.runtime
            .store
            .lock()
            .unwrap()
            .team_mode(f.session)
            .unwrap()
    );
    let off = f
        .runtime
        .set_session_team_mode(f.session, false)
        .await
        .unwrap();
    assert_eq!(off["notice_queued"], true);
    submit(&f, "continue without the team tool").await;
    done(&f).await;

    let events = history(&f);
    let notices: Vec<_> = events
        .iter()
        .filter(|event| event.kind == crate::team::MODE_EVENT)
        .collect();
    assert_eq!(notices.len(), 2);
    assert_eq!(
        notices[0].payload["added_tools"],
        json!(["team.member.create"])
    );
    assert_eq!(
        notices[1].payload["removed_tools"],
        json!(["team.member.create"])
    );
    assert!(
        notices
            .iter()
            .all(|event| is_effective_history(event, &bound_history(&events)))
    );
    let requests = f.mock.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 3, "{events:?}");
    let added = requests[1]["input"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| {
            item["type"] == "additional_tools"
                && item["tools"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|tool| tool["name"] == "team_member_create")
        })
        .unwrap();
    assert_eq!(added["tools"].as_array().unwrap().len(), 1);
    assert!(
        requests[1]["input"]
            .to_string()
            .contains("Main tools added: team.member.create")
    );
    let eligible = requests[2]["tool_choice"]["tools"].as_array().unwrap();
    assert!(
        !eligible
            .iter()
            .any(|tool| tool["name"] == "team_member_create")
    );
    assert!(
        requests[2]["input"]
            .to_string()
            .contains("Main tools removed: team.member.create")
    );
    let old_input = requests[1]["input"].as_array().unwrap();
    assert_eq!(
        &requests[2]["input"].as_array().unwrap()[..old_input.len()],
        old_input.as_slice()
    );
    assert_eq!(
        f.runtime.replay(f.session).await.unwrap()["replayable"],
        true
    );

    let store = f.runtime.store.lock().unwrap();
    let bundle = crate::bundle::build_export(
        &store,
        f.session,
        Default::default(),
        &CancellationToken::new(),
    )
    .unwrap();
    assert_eq!(
        crate::bundle::verify_bundle(&bundle.bytes).unwrap()["verified"],
        true
    );
}

#[tokio::test]
async fn team_mode_dynamic_keeps_legacy_help_across_toolless_anchor() {
    let f = fixture_with_effort(
        vec![
            continuation_reply("legacy_help", false, "LEGACY_TEAM_HELP"),
            continuation_reply("dynamic_help", false, "DYNAMIC_TEAM_HELP"),
            continuation_reply("without_tools", false, "TEAM_TOOLLESS"),
            continuation_reply("with_tools_again", false, "TEAM_TOOLS_AGAIN"),
        ],
        RuntimeSettings {
            context_budget_tokens: Some(1_048_576),
            ..Default::default()
        },
        Some("medium"),
    )
    .await;
    // Isolate the team entry: optional web.read has its own protected registry policy.
    let _without_web_read = super::web_read_tools::legacy_fixture::Guard::enter(f.session);
    assert_eq!(
        f.runtime
            .set_session_team_mode(f.session, true)
            .await
            .unwrap()["notice_queued"],
        true
    );
    submit(&f, "establish legacy help with a team entry").await;
    done(&f).await;

    dynamic_tools(&f, true);
    let not_anchored = f
        .runtime
        .set_session_team_mode(f.session, false)
        .await
        .unwrap_err();
    assert_eq!(
        not_anchored.data.unwrap()["code"],
        "team_tools_protected_continuation"
    );
    assert!(
        f.runtime
            .store
            .lock()
            .unwrap()
            .team_mode(f.session)
            .unwrap()
    );
    submit(
        &f,
        "establish the dynamic anchor without altering the legacy tool set",
    )
    .await;
    done(&f).await;
    assert_eq!(f.mock.requests.lock().unwrap().len(), 2);
    dynamic_tools(&f, false);
    submit(&f, "continue with tool definitions disabled").await;
    done(&f).await;
    dynamic_tools(&f, true);
    assert_eq!(
        f.runtime
            .set_session_team_mode(f.session, false)
            .await
            .unwrap()["notice_queued"],
        true
    );
    submit(
        &f,
        "restore the prior help definition, but do not allow the team tool",
    )
    .await;
    done(&f).await;

    let requests = f.mock.requests.lock().unwrap().clone();
    let audit: Vec<_> = history(&f)
        .into_iter()
        .filter(|event| event.kind == "audit.note")
        .map(|event| event.payload)
        .collect();
    assert_eq!(requests.len(), 4, "{audit:?}");
    let help = requests[0]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == "help")
        .unwrap();
    assert!(
        help["parameters"]["properties"]["names"]["items"]["enum"]
            .as_array()
            .unwrap()
            .iter()
            .any(|name| name == "team_member_create")
    );
    assert!(
        !help["parameters"]["properties"]["names"]["items"]["enum"]
            .as_array()
            .unwrap()
            .contains(&json!("subagent_run"))
    );
    assert_eq!(requests[2]["tool_choice"], "none");
    let restored = requests[3]["tool_choice"]["tools"].as_array().unwrap();
    assert!(
        !restored
            .iter()
            .any(|tool| tool["name"] == "team_member_create" || tool["name"] == "team_task_create")
    );
    assert!(!restored.iter().any(|tool| tool["name"] == "subagent_run"));
    for name in ["blackboard_get", "blackboard_put"] {
        assert!(restored.iter().any(|tool| tool["name"] == name), "{name}");
    }
    assert_eq!(
        f.runtime.replay(f.session).await.unwrap()["replayable"],
        true
    );
}

#[tokio::test]
async fn live_thinking_change_refuses_strict_inflight_before_carrier_is_stored() {
    let f = fixture_with_effort(
        vec![continuation_reply("late_carrier", false, "LATE_CARRIER")],
        RuntimeSettings::default(),
        Some("low"),
    )
    .await;
    // Even opt-in effort updates cannot be used for an arbitrary next tool step.
    configuration_effort(&f, "low");
    let gate = Arc::new(Notify::new());
    *f.mock.response_gate.lock().unwrap() = Some(gate.clone());
    submit(&f, "Hold the old reasoning response").await;
    wait_requests(&f, 1).await;
    assert!(model_responses(&history(&f)).is_empty());

    let session = f.session;
    let operation = Uuid::new_v4();
    let before = f
        .runtime
        .db(move |store| store.session_metadata(session))
        .await
        .unwrap();
    let error = f
        .runtime
        .set_thinking_level(session, operation, before.revision, Some("high".into()))
        .await
        .unwrap_err();
    assert_eq!(error.data.unwrap()["code"], "live_model_protected");
    let (after, recorded) = f
        .runtime
        .db(move |store| {
            Ok((
                store.session_metadata(session)?,
                store.session_action_status(operation)?,
            ))
        })
        .await
        .unwrap();
    assert_eq!(after, before);
    assert!(recorded.is_none());
    assert!(model_responses(&history(&f)).is_empty());
    gate.notify_one();
    done(&f).await;
    let events = history(&f);
    assert_eq!(model_responses(&events).len(), 1);
    let requests = f.mock.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0]["reasoning"]["effort"], "low");
    assert_eq!(
        f.runtime.replay(f.session).await.unwrap()["replayable"],
        true
    );
}

#[tokio::test]
async fn live_team_disable_revokes_frozen_creation_without_rewriting_dynamic_prefix() {
    let f = fixture_with_effort(
        vec![
            continuation_named_tool_reply(
                "live_team",
                "team_member_create",
                json!({"name":"too-late"}),
            ),
            continuation_reply("after_disable", false, "AFTER_DISABLE"),
        ],
        RuntimeSettings {
            context_budget_tokens: Some(1_048_576),
            ..Default::default()
        },
        Some("medium"),
    )
    .await;
    dynamic_tools(&f, true);
    let session = f.session;
    let initial_members = f
        .runtime
        .db(move |store| {
            store.create_member(session, "existing", None, "existing member")?;
            Ok(store
                .members(session)?
                .into_iter()
                .map(|member| member.id)
                .collect::<Vec<_>>())
        })
        .await
        .unwrap();
    f.runtime
        .set_session_team_mode(session, true)
        .await
        .unwrap();

    let gate = Arc::new(Notify::new());
    *f.mock.response_gate.lock().unwrap() = Some(gate.clone());
    submit(&f, "Try to create a new child").await;
    wait_requests(&f, 1).await;
    assert!(model_responses(&history(&f)).is_empty());
    let disabled = f
        .runtime
        .set_session_team_mode(session, false)
        .await
        .unwrap();
    assert_eq!(disabled["enabled"], false);
    assert_eq!(disabled["changed"], true);
    assert_eq!(disabled["notice_queued"], false);
    assert!(model_responses(&history(&f)).is_empty());
    *f.mock.response_gate.lock().unwrap() = None;
    gate.notify_one();
    done(&f).await;

    let events = history(&f);
    let snapshots: Vec<_> = events
        .iter()
        .filter(|event| event.kind == "request.snapshot" && event.payload["purpose"] == "main")
        .collect();
    assert_eq!(snapshots.len(), 2);
    assert_eq!(
        snapshots[0].payload["run_id"],
        snapshots[1].payload["run_id"]
    );
    assert_eq!(
        snapshots[0].payload["tool_name_mapping"]["team_member_create"],
        "team.member.create"
    );
    assert!(
        snapshots[1].payload["tool_name_mapping"]
            .get("team_member_create")
            .is_none()
    );
    let result = events
        .iter()
        .find(|event| {
            event.kind == "tool.result" && event.payload["provider_tool_id"] == "call_live_team"
        })
        .unwrap();
    assert_eq!(result.payload["status"], "denied");
    assert_eq!(result.payload["effect"], "none");
    assert!(!events.iter().any(|event| event.kind == "tool.started"));
    let requests = f.mock.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[1]["tool_choice"]["type"], "allowed_tools");
    assert!(
        !requests[1]["tool_choice"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|tool| tool["name"] == "team_member_create")
    );
    assert!(requests[1]["input"].as_array().unwrap().iter().any(|item| {
        item["type"] == "function_call_output"
            && item["call_id"] == "call_live_team"
            && item["output"]
                .as_str()
                .unwrap()
                .contains("team_creation_disabled")
    }));
    assert!(
        !requests[1]["input"]
            .to_string()
            .contains("Main tools removed: team.member.create")
    );
    let members = f
        .runtime
        .db(move |store| {
            Ok(store
                .members(session)?
                .into_iter()
                .map(|member| member.id)
                .collect::<Vec<_>>())
        })
        .await
        .unwrap();
    assert_eq!(members, initial_members);
    assert_eq!(model_responses(&events).len(), 2);
    assert_eq!(f.runtime.replay(session).await.unwrap()["replayable"], true);
}

#[tokio::test]
async fn team_mode_fixed_protected_prefix_refuses_before_and_after_response() {
    let f = fixture_with_effort(
        vec![
            continuation_reply("team_fixed_anchor", false, "TEAM_FIXED_ANCHOR"),
            continuation_reply("team_fixed_next", false, "TEAM_FIXED_NEXT"),
        ],
        RuntimeSettings {
            context_budget_tokens: Some(1_048_576),
            ..Default::default()
        },
        Some("medium"),
    )
    .await;
    let gate = Arc::new(Notify::new());
    *f.mock.response_gate.lock().unwrap() = Some(gate.clone());
    submit(&f, "establish fixed tools").await;
    wait_requests(&f, 1).await;
    assert!(model_responses(&history(&f)).is_empty());
    let inflight = f
        .runtime
        .set_session_team_mode(f.session, true)
        .await
        .unwrap_err();
    assert_eq!(inflight.code, crate::wire::CONFLICT);
    assert_eq!(
        inflight.data.unwrap()["code"],
        "team_tools_protected_continuation"
    );
    gate.notify_one();
    done(&f).await;
    *f.mock.response_gate.lock().unwrap() = None;
    let fixed = f
        .runtime
        .set_session_team_mode(f.session, true)
        .await
        .unwrap_err();
    assert_eq!(fixed.code, crate::wire::CONFLICT);
    assert_eq!(
        fixed.data.unwrap()["code"],
        "team_tools_protected_continuation"
    );
    assert!(
        !f.runtime
            .store
            .lock()
            .unwrap()
            .team_mode(f.session)
            .unwrap()
    );
    assert!(
        !history(&f)
            .iter()
            .any(|event| event.kind == crate::team::MODE_EVENT)
    );
    submit(&f, "continue with original tools").await;
    done(&f).await;
    let requests = f.mock.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0]["tools"], requests[1]["tools"]);
    assert_eq!(
        f.runtime.replay(f.session).await.unwrap()["replayable"],
        true
    );
}

#[tokio::test]
async fn team_mode_toolless_model_records_state_without_a_model_notice() {
    let f = fixture_with_effort(vec![], RuntimeSettings::default(), Some("medium")).await;
    dynamic_tools(&f, false);
    let reply = f
        .runtime
        .set_session_team_mode(f.session, true)
        .await
        .unwrap();
    assert_eq!(reply["changed"], true);
    assert_eq!(reply["notice_queued"], false);
    let events = history(&f);
    let state = events
        .iter()
        .find(|event| event.kind == crate::team::MODE_EVENT)
        .unwrap();
    assert_eq!(state.payload["enabled"], true);
    assert!(!is_effective_history(state, &bound_history(&events)));
    assert!(f.mock.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn responses_dynamic_tools_retry_reopen_disable_reenable_and_export() {
    let mut f = fixture_with_effort(
        vec![
            continuation_reply("dynamic_anchor", false, "OPAQUE_ANCHOR"),
            continuation_reply("dynamic_read", true, "OPAQUE_READ"),
            continuation_reply("dynamic_result", false, "OPAQUE_RESULT"),
            continuation_reply("dynamic_disabled", false, "OPAQUE_DISABLED"),
            continuation_reply("dynamic_again", true, "OPAQUE_AGAIN"),
            continuation_reply("dynamic_done", false, "OPAQUE_DONE"),
        ],
        RuntimeSettings {
            context_budget_tokens: Some(1_048_576),
            ..Default::default()
        },
        Some("medium"),
    )
    .await;
    dynamic_tools(&f, false);
    save_continuation_progress(&f, true, "DYNAMIC_PROGRESS_ANCHOR").await;
    std::fs::write(f.workspace.join("source.txt"), "dynamic tool source").unwrap();
    submit(&f, "establish a prefix with no tools").await;
    done(&f).await;
    assert_eq!(f.mock.requests.lock().unwrap().len(), 1);
    dynamic_tools(&f, true);
    save_continuation_progress(&f, true, "DYNAMIC_PROGRESS_CHANGED").await;
    std::fs::write(
        f.workspace.join("AGENTS.md"),
        "Instructions alongside added tools.\n",
    )
    .unwrap();
    f.mock.fail_request.store(2, Ordering::SeqCst);
    submit(&f, "read after exposing tools").await;
    done(&f).await;
    assert_eq!(f.mock.requests.lock().unwrap().len(), 4);
    reopen_continuation_fixture(&mut f).await;
    assert_eq!(f.mock.requests.lock().unwrap().len(), 4);
    dynamic_tools(&f, false);
    submit(&f, "continue without tools").await;
    done(&f).await;
    assert_eq!(f.mock.requests.lock().unwrap().len(), 5);
    dynamic_tools(&f, true);
    submit(&f, "read again after enabling known definitions").await;
    done(&f).await;
    let requests = f.mock.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 7);
    assert_eq!(requests[1], requests[2]);
    for (index, request) in requests.iter().enumerate() {
        assert!(request.get("tools").is_none());
        assert_eq!(request["parallel_tool_calls"], true);
        assert_eq!(request["instructions"], requests[0]["instructions"]);
        assert_eq!(
            request["tool_choice"],
            if index == 0 || index == 4 {
                "none"
            } else {
                "auto"
            }
        );
        assert_eq!(
            request["input"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|item| item["type"] == "additional_tools")
                .count(),
            usize::from(index > 0)
        );
    }
    for pair in requests.windows(2) {
        let before = pair[0]["input"].as_array().unwrap();
        assert_eq!(
            &pair[1]["input"].as_array().unwrap()[..before.len()],
            before.as_slice()
        );
    }
    let added = requests[1]["input"].as_array().unwrap();
    assert_eq!(added[added.len() - 2]["type"], "additional_tools");
    assert_eq!(added.last().unwrap()["role"], "developer");
    assert_eq!(added.last().unwrap()["type"], "message");
    let replay = f.runtime.replay(f.session).await.unwrap();
    assert_eq!(replay["replayable"], true);
    assert_eq!(replay["network_called"], false);
    let store = f.runtime.store.lock().unwrap();
    let events = all_events(&store, f.session).unwrap();
    assert_eq!(model_responses(&events).len(), 6);
    assert_eq!(
        events
            .iter()
            .filter(|event| event.kind == "tool.started")
            .count(),
        2
    );
    let bundle = crate::bundle::build_export(
        &store,
        f.session,
        Default::default(),
        &CancellationToken::new(),
    )
    .unwrap();
    assert_eq!(
        crate::bundle::verify_bundle(&bundle.bytes).unwrap()["verified"],
        true
    );
    let final_index = events
        .iter()
        .rposition(|event| event.kind == "model.response")
        .unwrap();
    let original = message_from(&store, &events[final_index]).unwrap();
    for variant in 0..4 {
        let mut changed = events.clone();
        changed[final_index]
            .payload
            .as_object_mut()
            .unwrap()
            .remove("message_asset");
        changed[final_index].payload["message"] = original.clone();
        let carrier = &mut changed[final_index].payload["message"]["provider_continuation"];
        match variant {
            0 => carrier["request_tool_choice"] = json!("none"),
            1 => {
                carrier.as_object_mut().unwrap().remove("request_tools");
            }
            2 => {
                carrier["request_tools"] = requests[1]["input"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|item| item["type"] == "additional_tools")
                    .unwrap()["tools"]
                    .clone()
            }
            _ => {
                carrier["contract"] = json!("open_ai_responses/reasoning-v4");
                carrier.as_object_mut().unwrap().remove("request_tools");
                carrier
                    .as_object_mut()
                    .unwrap()
                    .remove("request_tool_choice");
                changed[final_index].payload["metadata"]["profile_version"] = json!(3);
            }
        }
        assert!(
            replay_events(f.session, &changed, &|reference| store
                .read_asset(reference))
            .is_err(),
            "variant {variant}"
        );
    }
    assert_eq!(f.mock.requests.lock().unwrap().len(), 7);
}

#[tokio::test]
async fn responses_dynamic_tools_disabled_calls_never_dispatch() {
    let f = fixture_with_effort(
        vec![
            continuation_reply("tools_allowed", false, "OPAQUE_ALLOWED"),
            continuation_reply("tools_forbidden", true, "OPAQUE_FORBIDDEN"),
        ],
        RuntimeSettings {
            context_budget_tokens: Some(1_048_576),
            ..Default::default()
        },
        Some("medium"),
    )
    .await;
    dynamic_tools(&f, true);
    submit(&f, "establish known tools").await;
    done(&f).await;
    dynamic_tools(&f, false);
    submit(&f, "tools are now disabled").await;
    done(&f).await;
    let requests = f.mock.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[1]["tools"], requests[0]["tools"]);
    assert_eq!(requests[1]["tool_choice"], "none");
    let events = history(&f);
    assert_eq!(model_responses(&events).len(), 1);
    assert!(events.iter().any(|event| event.kind == "model.failed"
        && event.payload["code"] == "model_tool_calls_forbidden"));
    assert!(events.iter().all(|event| !matches!(
        event.kind.as_str(),
        "tool.intent" | "tool.started" | "tool.result"
    )));
    assert_eq!(
        f.runtime.replay(f.session).await.unwrap()["replayable"],
        true
    );
}

#[tokio::test]
async fn responses_dynamic_tools_not_sent_reopens_without_duplicate_addition() {
    let mut f = fixture_with_effort(
        vec![
            continuation_reply("dynamic_stop_anchor", false, "OPAQUE_ANCHOR"),
            continuation_reply("dynamic_stop_resumed", false, "OPAQUE_RESUMED"),
        ],
        RuntimeSettings {
            context_budget_tokens: Some(1_048_576),
            ..Default::default()
        },
        Some("medium"),
    )
    .await;
    dynamic_tools(&f, false);
    submit(&f, "anchor with no tools").await;
    done(&f).await;
    dynamic_tools(&f, true);
    let gate = Arc::new(ModelAdmissionGate {
        entered: Notify::new(),
        release: Notify::new(),
    });
    *f.runtime.model_admission_gate.lock().unwrap() = Some(gate.clone());
    submit(&f, "stop before adding tools").await;
    tokio::time::timeout(Duration::from_secs(5), gate.entered.notified())
        .await
        .unwrap();
    f.runtime
        .stop(f.session, StopMode::Immediate)
        .await
        .unwrap();
    gate.release.notify_one();
    done(&f).await;
    assert_eq!(f.mock.requests.lock().unwrap().len(), 1);
    assert!(
        history(&f)
            .iter()
            .any(|event| event.kind == "audit.note" && event.payload["action"] == "model_not_sent")
    );
    assert_eq!(
        f.runtime.replay(f.session).await.unwrap()["replayable"],
        true
    );
    reopen_continuation_fixture(&mut f).await;
    dynamic_tools(&f, true);
    submit(&f, "resume adding tools").await;
    done(&f).await;
    assert_eq!(f.mock.requests.lock().unwrap().len(), 1);
    f.runtime.resume(f.session, false).await.unwrap();
    done(&f).await;
    let requests = f.mock.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        requests[1]["input"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|item| item["type"] == "additional_tools")
            .count(),
        1
    );
    assert_eq!(
        f.runtime.replay(f.session).await.unwrap()["replayable"],
        true
    );
    let store = f.runtime.store.lock().unwrap();
    let bundle = crate::bundle::build_export(
        &store,
        f.session,
        Default::default(),
        &CancellationToken::new(),
    )
    .unwrap();
    assert_eq!(
        crate::bundle::verify_bundle(&bundle.bytes).unwrap()["verified"],
        true
    );
}

#[tokio::test]
async fn responses_reasoning_tool_retry_storage_reopen_new_user_replay_and_export() {
    let reasoning = reasoning_output("one", "OPAQUE_ONE");
    let mut early_reasoning = reasoning.clone();
    early_reasoning
        .as_object_mut()
        .unwrap()
        .remove("encrypted_content");
    let call = json!({"type":"function_call","call_id":"call_one","name":"file_read",
        "arguments":r#"{"description":"Check test input","path":"source.txt"}"#,"status":"completed"});
    let first_reply = sse(&[
        json!({"type":"response.output_item.added","output_index":0,
            "item":{"type":"reasoning","id":"rs_one","summary":[]}}),
        json!({"type":"response.content_part.added","output_index":0,"item_id":"rs_one","content_index":0,
            "part":{"type":"reasoning_text","text":""}}),
        json!({"type":"response.content_part.done","output_index":0,"item_id":"rs_one","content_index":0,
            "part":{"type":"reasoning_text","text":"PRIVATE_CONTENT_PART"}}),
        json!({"type":"response.output_item.done","output_index":0,"item":early_reasoning}),
        json!({"type":"response.output_item.added","output_index":1,
            "item":{"type":"function_call","call_id":"call_one","name":"file_read","arguments":""}}),
        json!({"type":"response.function_call_arguments.delta","output_index":1,"item_id":"fc_stream_only","delta":call["arguments"]}),
        json!({"type":"response.output_item.done","output_index":1,"item":call}),
        json!({"type":"response.completed","response":{"status":"completed","output":[reasoning,call],"usage":usage()}}),
    ]);
    let mut f = fixture_with_effort(
        vec![
            first_reply,
            continuation_reply("two", false, "OPAQUE_TWO"),
            continuation_reply("three", false, "OPAQUE_THREE"),
        ],
        RuntimeSettings {
            context_budget_tokens: Some(1_048_576),
            ..RuntimeSettings::default()
        },
        Some("medium"),
    )
    .await;
    f.mock.fail_request.store(2, Ordering::SeqCst);
    let mut notifications = f.runtime.events.subscribe();
    std::fs::write(f.workspace.join("source.txt"), "source content").unwrap();
    submit(&f, "read source").await;
    done(&f).await;
    assert_eq!(f.mock.requests.lock().unwrap().len(), 3);
    let initial = history(&f);
    assert_eq!(model_responses(&initial).len(), 2);
    assert_eq!(
        initial.iter().filter(|e| e.kind == "tool.started").count(),
        1
    );
    let requests = f.mock.requests.lock().unwrap().clone();
    assert_eq!(requests[1], requests[2]);
    assert_eq!(
        requests[1]["input"][1],
        reasoning_output("one", "OPAQUE_ONE")
    );
    assert_eq!(requests[1]["input"][2], call);
    assert!(requests[1]["input"][2].get("id").is_none());
    assert_eq!(requests[1]["input"][3]["type"], "function_call_output");
    assert_eq!(requests[1]["input"][3]["call_id"], "call_one");
    let results: Vec<_> = initial.iter().filter(|e| e.kind == "tool.result").collect();
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].payload["provider_tool_id"], "call_one");
    assert!(!requests[1].to_string().contains("PRIVATE_CONTENT_PART"));
    assert!(!requests[1].to_string().contains("fc_stream_only"));
    assert!(
        !requests[0]["instructions"]
            .as_str()
            .unwrap()
            .contains("Frozen step clock")
    );
    let transcript = f.runtime.transcript(f.session, 0, 128).await.unwrap();
    assert!(!transcript.to_string().contains("OPAQUE_"));
    assert!(!transcript.to_string().contains("provider_continuation"));
    assert!(!transcript.to_string().contains("PRIVATE_CONTENT_PART"));
    reopen_continuation_fixture(&mut f).await;
    assert_eq!(f.mock.requests.lock().unwrap().len(), 3);
    submit(&f, "continue after restart").await;
    done(&f).await;
    let requests = f.mock.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 4);
    assert_eq!(requests[3]["instructions"], requests[0]["instructions"]);
    assert_eq!(
        &requests[3]["input"].as_array().unwrap()[..4],
        requests[1]["input"].as_array().unwrap().as_slice()
    );
    assert_eq!(
        requests[3]["input"][4],
        reasoning_output("two", "OPAQUE_TWO")
    );
    assert_eq!(requests[3]["input"][5]["phase"], "final_answer");
    assert_eq!(requests[3]["input"][6]["role"], "user");
    let replay = f.runtime.replay(f.session).await.unwrap();
    assert_eq!(replay["replayable"], true);
    assert_eq!(replay["network_called"], false);
    assert_eq!(replay["requests"].as_array().unwrap().len(), 3);
    let store = f.runtime.store.lock().unwrap();
    let bundle = crate::bundle::build_export(
        &store,
        f.session,
        Default::default(),
        &CancellationToken::new(),
    )
    .unwrap();
    assert_eq!(
        crate::bundle::verify_bundle(&bundle.bytes).unwrap()["verified"],
        true
    );
    let events = all_events(&store, f.session).unwrap();
    let first = events
        .iter()
        .position(|e| e.kind == "model.response")
        .unwrap();
    let original_first = message_from(&store, &events[first]).unwrap();
    assert_eq!(original_first["tool_calls"][0]["id"], "call_one");
    assert_eq!(original_first["provider_continuation"]["output"][1], call);
    for (field, value) in [("id", json!("fc_forged")), ("call_id", Value::Null)] {
        let mut changed = events.clone();
        changed[first]
            .payload
            .as_object_mut()
            .unwrap()
            .remove("message_asset");
        changed[first].payload["message"] = original_first.clone();
        changed[first].payload["message"]["provider_continuation"]["output"][1][field] = value;
        assert!(
            replay_events(f.session, &changed, &|r| store.read_asset(r)).is_err(),
            "{field}"
        );
    }
    let last = events
        .iter()
        .rposition(|e| e.kind == "model.response")
        .unwrap();
    let original_last = message_from(&store, &events[last]).unwrap();
    assert!(events[last].payload.get("message").is_none());
    for field in ["request_sha256", "input_count", "output"] {
        let mut changed = events.clone();
        changed[last]
            .payload
            .as_object_mut()
            .unwrap()
            .remove("message_asset");
        changed[last].payload["message"] = original_last.clone();
        changed[last].payload["message"]["provider_continuation"]
            .as_object_mut()
            .unwrap()
            .remove(field);
        assert!(
            replay_events(f.session, &changed, &|r| store.read_asset(r)).is_err(),
            "{field}"
        );
    }
    let mut missing = events.clone();
    missing[last]
        .payload
        .as_object_mut()
        .unwrap()
        .remove("message_asset");
    missing[last].payload["message"] = original_last;
    missing[last].payload["message"]
        .as_object_mut()
        .unwrap()
        .remove("provider_continuation");
    assert!(replay_events(f.session, &missing, &|r| store.read_asset(r)).is_err());
    assert_eq!(f.mock.requests.lock().unwrap().len(), 4);
    while let Ok(notification) = notifications.try_recv() {
        assert!(!notification.to_string().contains("OPAQUE_"));
    }
}

#[tokio::test]
async fn responses_instruction_changes_retry_reopen_revert_and_export() {
    let mut f = fixture_with_effort(
        vec![
            continuation_reply("instructions_one", false, "OPAQUE_KEEP"),
            continuation_reply("instructions_two", true, "OPAQUE_CHANGED"),
            continuation_reply("instructions_three", false, "OPAQUE_RESULT"),
            continuation_reply("instructions_four", false, "OPAQUE_REVERT"),
            continuation_reply("instructions_five", false, "OPAQUE_PROMPT"),
            continuation_reply("instructions_six", false, "OPAQUE_RESET"),
        ],
        RuntimeSettings {
            context_budget_tokens: Some(1_048_576),
            ..RuntimeSettings::default()
        },
        Some("medium"),
    )
    .await;
    std::fs::write(f.workspace.join("source.txt"), "instruction source result").unwrap();
    submit(&f, "first").await;
    done(&f).await;
    assert_eq!(model_responses(&history(&f)).len(), 1);
    std::fs::write(
        f.workspace.join("AGENTS.md"),
        "A changed project instruction.\n",
    )
    .unwrap();
    f.mock.fail_request.store(2, Ordering::SeqCst);
    submit(&f, "read with the changed project instruction").await;
    done(&f).await;
    let changed = f.mock.requests.lock().unwrap().clone();
    assert_eq!(
        changed.len(),
        4,
        "instruction update and tool result must be sent, including one retry"
    );
    assert_eq!(changed[1], changed[2]);
    assert!(
        changed[1]["input"].as_array().unwrap().last().unwrap()["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("A changed project instruction.")
    );
    assert_eq!(
        changed[1]["input"].as_array().unwrap().last().unwrap()["role"],
        "developer"
    );
    assert_eq!(
        changed[3]["input"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|item| item["role"] == "developer")
            .count(),
        1
    );
    reopen_continuation_fixture(&mut f).await;
    assert_eq!(f.mock.requests.lock().unwrap().len(), 4);
    std::fs::remove_file(f.workspace.join("AGENTS.md")).unwrap();
    submit(&f, "continue with the original instructions").await;
    done(&f).await;
    let requests = f.mock.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 5);
    for pair in requests.windows(2) {
        assert_eq!(pair[0]["instructions"], pair[1]["instructions"]);
        let before = pair[0]["input"].as_array().unwrap();
        assert_eq!(
            &pair[1]["input"].as_array().unwrap()[..before.len()],
            before.as_slice()
        );
    }
    let last = requests[4]["input"].as_array().unwrap().last().unwrap();
    assert_eq!(last["role"], "developer");
    assert!(
        !last["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("A changed project instruction.")
    );
    assert_eq!(
        requests[4]["input"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|item| item["role"] == "developer")
            .count(),
        2
    );
    f.runtime
        .set_prompt_with_mode(
            f.session,
            Uuid::new_v4(),
            Some("SESSION_INSTRUCTION_SUFFIX".into()),
            prompts::PromptMode::Append,
        )
        .await
        .unwrap();
    submit(&f, "use the new session prompt").await;
    done(&f).await;
    f.runtime
        .set_prompt(f.session, Uuid::new_v4(), None)
        .await
        .unwrap();
    submit(&f, "restore inherited prompt").await;
    done(&f).await;
    let requests = f.mock.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 7);
    for index in 5..7 {
        let before = requests[index - 1]["input"].as_array().unwrap();
        let after = requests[index]["input"].as_array().unwrap();
        assert_eq!(&after[..before.len()], before.as_slice());
        assert_eq!(requests[index]["instructions"], requests[0]["instructions"]);
        let selected = after.last().unwrap();
        assert_eq!(selected["role"], "developer");
        assert_eq!(
            selected["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("SESSION_INSTRUCTION_SUFFIX"),
            index == 5
        );
    }
    assert_eq!(
        f.runtime.replay(f.session).await.unwrap()["replayable"],
        true
    );
    let store = f.runtime.store.lock().unwrap();
    let bundle = crate::bundle::build_export(
        &store,
        f.session,
        Default::default(),
        &CancellationToken::new(),
    )
    .unwrap();
    assert_eq!(
        crate::bundle::verify_bundle(&bundle.bytes).unwrap()["verified"],
        true
    );
    assert_eq!(
        model_responses(&all_events(&store, f.session).unwrap()).len(),
        6
    );
    let events = all_events(&store, f.session).unwrap();
    let final_index = events
        .iter()
        .rposition(|e| e.kind == "model.response")
        .unwrap();
    let original = message_from(&store, &events[final_index]).unwrap();
    for variant in 0..6 {
        let mut changed = events.clone();
        changed[final_index]
            .payload
            .as_object_mut()
            .unwrap()
            .remove("message_asset");
        changed[final_index].payload["message"] = original.clone();
        let carrier = &mut changed[final_index].payload["message"]["provider_continuation"];
        match variant {
            0 => carrier["request_instructions"] = json!("forged root instructions"),
            1 => {
                carrier
                    .as_object_mut()
                    .unwrap()
                    .remove("request_instructions");
            }
            2 => carrier["instruction_update"]["index"] = json!(0),
            3 => {
                carrier["instruction_update"]["item"]["content"][0]["text"] = json!("forged update")
            }
            4 => {
                carrier
                    .as_object_mut()
                    .unwrap()
                    .remove("instruction_update");
            }
            _ => {
                carrier["contract"] = json!("open_ai_responses/reasoning-v1");
                carrier
                    .as_object_mut()
                    .unwrap()
                    .remove("request_instructions");
                carrier
                    .as_object_mut()
                    .unwrap()
                    .remove("instruction_update");
            }
        }
        assert!(
            replay_events(f.session, &changed, &|r| store.read_asset(r)).is_err(),
            "variant {variant}"
        );
    }
}

#[tokio::test]
async fn responses_instruction_not_sent_reopens_without_duplicate_update() {
    let mut f = fixture_with_effort(
        vec![
            continuation_reply("instruction_stop_anchor", false, "OPAQUE_ANCHOR"),
            continuation_reply("instruction_stop_resumed", false, "OPAQUE_RESUMED"),
        ],
        RuntimeSettings {
            context_budget_tokens: Some(1_048_576),
            ..Default::default()
        },
        Some("medium"),
    )
    .await;
    submit(&f, "establish the original prefix").await;
    done(&f).await;
    std::fs::write(
        f.workspace.join("AGENTS.md"),
        "Instruction after stopped admission.\n",
    )
    .unwrap();
    let gate = Arc::new(ModelAdmissionGate {
        entered: Notify::new(),
        release: Notify::new(),
    });
    *f.runtime.model_admission_gate.lock().unwrap() = Some(gate.clone());
    submit(&f, "stop before sending changed instructions").await;
    tokio::time::timeout(Duration::from_secs(5), gate.entered.notified())
        .await
        .unwrap();
    f.runtime
        .stop(f.session, StopMode::Immediate)
        .await
        .unwrap();
    gate.release.notify_one();
    done(&f).await;
    assert_eq!(f.mock.requests.lock().unwrap().len(), 1);
    assert!(
        history(&f)
            .iter()
            .any(|e| e.kind == "audit.note" && e.payload["action"] == "model_not_sent")
    );
    assert_eq!(
        f.runtime.replay(f.session).await.unwrap()["replayable"],
        true
    );
    reopen_continuation_fixture(&mut f).await;
    assert_eq!(f.mock.requests.lock().unwrap().len(), 1);
    submit(&f, "resume with the current instructions").await;
    done(&f).await;
    assert_eq!(f.mock.requests.lock().unwrap().len(), 1);
    assert!(f.runtime.lock().sessions[&f.session].controls.user_stopped);
    f.runtime.resume(f.session, false).await.unwrap();
    done(&f).await;
    let requests = f.mock.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[1]["instructions"], requests[0]["instructions"]);
    assert_eq!(
        requests[1]["input"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|i| i["role"] == "developer")
            .count(),
        1
    );
    let store = f.runtime.store.lock().unwrap();
    let events = all_events(&store, f.session).unwrap();
    assert_eq!(model_responses(&events).len(), 2);
    assert_eq!(
        replay_events(f.session, &events, &|r| store.read_asset(r)).unwrap()["replayable"],
        true
    );
    let bundle = crate::bundle::build_export(
        &store,
        f.session,
        Default::default(),
        &CancellationToken::new(),
    )
    .unwrap();
    assert_eq!(
        crate::bundle::verify_bundle(&bundle.bytes).unwrap()["verified"],
        true
    );
}

#[tokio::test]
async fn responses_reasoning_budget_blocks_l1_l2_without_mutating_asset_state() {
    let mut settings = RuntimeSettings {
        context_budget_tokens: Some(1_048_576),
        ..RuntimeSettings::default()
    };
    settings.compaction.enabled = true;
    let f = fixture_with_effort(
        vec![continuation_reply(
            "large",
            false,
            &"OPAQUE_LARGE_".repeat(7000),
        )],
        settings,
        Some("medium"),
    )
    .await;
    submit(&f, "first").await;
    done(&f).await;
    let before = history(&f);
    let response = model_responses(&before)[0].clone();
    assert!(response.payload.get("message_asset").is_some());
    let original = message_from(&f.runtime.store.lock().unwrap(), &response).unwrap();
    let mut settings = f.runtime.live_settings();
    settings.context_budget_tokens = Some(32_768);
    f.runtime.install_runtime_settings(settings);
    submit(&f, "continue within a smaller budget").await;
    done(&f).await;
    assert_eq!(f.mock.requests.lock().unwrap().len(), 1);
    let after = history(&f);
    assert!(
        after
            .iter()
            .any(|e| e.kind == "audit.note" && e.payload["action"] == "context_blocked")
    );
    assert!(
        !after
            .iter()
            .any(|e| e.kind == "request.snapshot" && e.payload["purpose"] == "context_summary")
    );
    assert_eq!(model_responses(&after).len(), 1);
    assert_eq!(
        message_from(&f.runtime.store.lock().unwrap(), model_responses(&after)[0]).unwrap(),
        original
    );
    assert_eq!(
        f.runtime.replay(f.session).await.unwrap()["replayable"],
        true
    );
    let bundle = crate::bundle::build_export(
        &f.runtime.store.lock().unwrap(),
        f.session,
        Default::default(),
        &CancellationToken::new(),
    )
    .unwrap();
    assert_eq!(
        crate::bundle::verify_bundle(&bundle.bytes).unwrap()["verified"],
        true
    );
}

#[tokio::test]
async fn responses_reasoning_missing_encryption_refuses_completed_tool_call() {
    let call = json!({"type":"function_call","id":"fc_bad","call_id":"call_bad","name":"file_read",
        "arguments":"{\"description\":\"Check test input\",\"path\":\"source.txt\"}","status":"completed"});
    let reasoning = json!({"type":"reasoning","id":"rs_missing","summary":[],"encrypted_content":null,"status":"completed"});
    let reply = sse(&[
        json!({"type":"response.output_item.added","output_index":0,"item":reasoning}),
        json!({"type":"response.content_part.done","output_index":0,"item_id":"rs_missing","content_index":0,
            "part":{"type":"reasoning_text","text":"PRIVATE_CONTENT_PART"}}),
        json!({"type":"response.output_item.done","output_index":0,"item":reasoning}),
        json!({"type":"response.output_item.done","output_index":1,"item":call}),
        json!({"type":"response.completed","response":{"status":"completed","output":[reasoning,call]}}),
    ]);
    let f = fixture_with_effort(
        vec![reply],
        RuntimeSettings {
            context_budget_tokens: Some(1_048_576),
            ..RuntimeSettings::default()
        },
        Some("medium"),
    )
    .await;
    submit(&f, "read").await;
    done(&f).await;
    let events = history(&f);
    assert_eq!(f.mock.requests.lock().unwrap().len(), 1);
    assert!(!events.iter().any(|e| matches!(
        e.kind.as_str(),
        "model.response" | "tool.started" | "tool.result" | "approval.requested"
    )));
    let failure = events.iter().find(|e| e.kind == "model.failed").unwrap();
    assert_eq!(
        failure.payload["code"],
        "continuation_encrypted_content_missing"
    );
    assert_eq!(failure.payload["retryable"], false);
}

#[tokio::test]
async fn responses_unencrypted_reasoning_replays_with_single_journal_warning() {
    const PRIVATE_SENTINEL: &str = "PRIVATE_SENTINEL";
    const WARNING: &str = "missing_encrypted_content";
    let call_id = "call_compat";
    let source = "vertical compat source content";
    let output = [
        json!({"type":"reasoning","id":"rs_omitted","status":"completed","summary":[],
            "content":[{"type":"reasoning_text","text":PRIVATE_SENTINEL}]}),
        json!({"type":"reasoning","id":"rs_null","status":"completed","summary":[],
            "encrypted_content":null}),
        json!({"type":"function_call","id":"fc_compat","call_id":call_id,"name":"file_read",
            "arguments":r#"{"description":"Check test input","path":"source.txt"}"#,"status":"completed"}),
    ];
    let first = sse(&[json!({"type":"response.completed","response":{
        "status":"completed","output":output,"usage":usage()
    }})]);
    let f = fixture_with_modes(
        vec![
            first,
            continuation_reply("compat_done", false, "OPAQUE_DONE"),
        ],
        RuntimeSettings {
            context_budget_tokens: Some(1_048_576),
            ..RuntimeSettings::default()
        },
        Some("medium"),
        false,
        None,
        true,
    )
    .await;
    std::fs::write(f.workspace.join("source.txt"), source).unwrap();
    submit(&f, "read source").await;
    done(&f).await;

    let requests = f.mock.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 2);
    let prefix = requests[0]["input"].as_array().unwrap();
    let input = requests[1]["input"].as_array().unwrap();
    assert_eq!(input.len(), prefix.len() + output.len() + 1);
    assert_eq!(&input[..prefix.len()], prefix.as_slice());
    assert_eq!(&input[prefix.len()..input.len() - 1], output.as_slice());
    let result = input.last().unwrap();
    assert_eq!(result["type"], "function_call_output");
    assert_eq!(result["call_id"], call_id);
    assert!(result["output"].as_str().unwrap().contains(source));

    let events = history(&f);
    let responses = model_responses(&events);
    assert_eq!(responses.len(), 2);
    assert_eq!(responses[0].payload["finish_reason"], "tool_calls");
    assert_eq!(
        responses[0].payload["metadata"]["responses_reasoning_compat"],
        WARNING
    );
    assert_eq!(responses[1].payload["finish_reason"], "stop");
    assert!(
        responses[1].payload["metadata"]
            .get("responses_reasoning_compat")
            .is_none()
    );
    assert_eq!(
        events
            .iter()
            .map(|e| e.payload.to_string().matches(WARNING).count())
            .sum::<usize>(),
        1,
        "compatibility warning must not be duplicated in another journal event"
    );
    assert!(
        events
            .iter()
            .all(|e| !e.payload["metadata"].to_string().contains(PRIVATE_SENTINEL))
    );
    let results: Vec<_> = events.iter().filter(|e| e.kind == "tool.result").collect();
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].payload["status"], "completed");
    assert_eq!(results[0].payload["provider_tool_id"], call_id);
    assert!(
        events
            .iter()
            .any(|e| e.kind == "run.finished" && e.payload["status"] == "completed")
    );
    {
        let store = f.runtime.store.lock().unwrap();
        let first = message_from(&store, responses[0]).unwrap();
        assert_eq!(first["provider_continuation"]["output"], json!(output));
        crate::projection::validate_observed_response_compat_warning(
            &|reference| store.read_asset(reference),
            responses[0],
        )
        .unwrap();
        let last = message_from(&store, responses[1]).unwrap();
        assert_eq!(last["content"], "answer compat_done");
    }

    let replay = f.runtime.replay(f.session).await.unwrap();
    assert_eq!(replay["replayable"], true);
    assert_eq!(replay["network_called"], false);
    let requests = replay["requests"].as_array().unwrap();
    assert_eq!(requests.len(), 2);
    assert!(requests.iter().all(|entry| entry["matches"] == true));
}

#[tokio::test]
async fn responses_text_v1_replay_keeps_unused_final_asset_compatibility() {
    let f = fixture(
        vec![text_reply(&"visible ".repeat(10_000))],
        RuntimeSettings {
            context_budget_tokens: Some(1_048_576),
            ..RuntimeSettings::default()
        },
    )
    .await;
    submit(&f, "large final answer").await;
    done(&f).await;
    let events = history(&f);
    let response = model_responses(&events)[0];
    let reference: AssetRef =
        serde_json::from_value(response.payload["message_asset"].clone()).unwrap();
    let store = f.runtime.store.lock().unwrap();
    let replay = replay_events(f.session, &events, &|asset| {
        if asset.sha256 == reference.sha256 {
            Err(problem("simulated unavailable legacy final response"))
        } else {
            store.read_asset(asset)
        }
    })
    .unwrap();
    assert_eq!(replay["replayable"], true);
    assert_eq!(replay["requests"].as_array().unwrap().len(), 1);
}

async fn save_continuation_progress(f: &Fixture, enabled: bool, text: &str) {
    let current = f.runtime.progress(f.session).await.unwrap();
    f.runtime
        .save_progress(
            f.session,
            Uuid::new_v4(),
            crate::progress::Update {
                expected_revision: current["revision"].as_u64().unwrap(),
                source_cutoff: current["source_cutoff"].as_str().unwrap().into(),
                source_digest: current["source_digest"].as_str().unwrap().into(),
                enabled,
                document: crate::progress::Document {
                    pending: vec![text.into()],
                    ..Default::default()
                },
            },
        )
        .await
        .unwrap();
}

fn progress_inputs(body: &Value) -> Vec<&Value> {
    body["input"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|item| {
            item["content"][0]["text"]
                .as_str()
                .is_some_and(|text| text.starts_with(crate::progress::CONTINUATION_PREFIX))
        })
        .collect()
}

#[tokio::test]
async fn responses_progress_versions_disable_reenable_retry_reopen_and_export() {
    let mut f = fixture_with_effort(
        vec![
            continuation_reply("p1", true, "OPAQUE_P1"),
            continuation_reply("p2", false, "OPAQUE_P2"),
            continuation_reply("p3", false, "OPAQUE_P3"),
            continuation_reply("p4", false, "OPAQUE_P4"),
            continuation_reply("p5", false, "OPAQUE_P5"),
        ],
        RuntimeSettings {
            context_budget_tokens: Some(1_048_576),
            ..Default::default()
        },
        Some("medium"),
    )
    .await;
    std::fs::write(f.workspace.join("source.txt"), "progress source").unwrap();
    f.mock.fail_request.store(2, Ordering::SeqCst);
    let mut notifications = f.runtime.events.subscribe();
    save_continuation_progress(&f, true, "ORIGINAL_PROGRESS").await;
    submit(&f, "read with progress").await;
    done(&f).await;
    let requests = f.mock.requests.lock().unwrap().clone();
    assert_eq!(
        requests.len(),
        3,
        "one tool step, final response, one retry"
    );
    assert_eq!(requests[1], requests[2]);
    assert_eq!(progress_inputs(&requests[0]).len(), 1);
    assert_eq!(progress_inputs(&requests[1]).len(), 2);
    let first = requests[0]["input"].as_array().unwrap();
    assert_eq!(
        &requests[1]["input"].as_array().unwrap()[..first.len()],
        first.as_slice()
    );
    save_continuation_progress(&f, true, "REVISED_PROGRESS").await;
    reopen_continuation_fixture(&mut f).await;
    submit(&f, "resume with revised progress").await;
    done(&f).await;
    save_continuation_progress(&f, false, "DISABLED_DOCUMENT_MUST_NOT_BE_SENT").await;
    submit(&f, "continue with progress disabled").await;
    done(&f).await;
    save_continuation_progress(&f, true, "REENABLED_PROGRESS").await;
    submit(&f, "continue with progress enabled").await;
    done(&f).await;
    let requests = f.mock.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 6);
    for (previous, next) in [(0, 1), (2, 3), (3, 4), (4, 5)] {
        let prefix = requests[previous]["input"].as_array().unwrap();
        assert_eq!(
            &requests[next]["input"].as_array().unwrap()[..prefix.len()],
            prefix.as_slice()
        );
    }
    assert!(
        progress_inputs(&requests[3])
            .last()
            .unwrap()
            .to_string()
            .contains("REVISED_PROGRESS")
    );
    let disabled = progress_inputs(&requests[4]).last().unwrap()["content"][0]["text"]
        .as_str()
        .unwrap();
    let marker: Value = serde_json::from_str(
        disabled
            .strip_prefix(crate::progress::CONTINUATION_PREFIX)
            .unwrap(),
    )
    .unwrap();
    assert_eq!(marker["enabled"], false);
    assert_eq!(marker["revision"], 3);
    assert!(marker.get("record").is_none());
    assert!(
        !requests[4]
            .to_string()
            .contains("DISABLED_DOCUMENT_MUST_NOT_BE_SENT")
    );
    assert!(
        progress_inputs(&requests[5])
            .last()
            .unwrap()
            .to_string()
            .contains("REENABLED_PROGRESS")
    );
    assert_eq!(
        f.runtime.replay(f.session).await.unwrap()["replayable"],
        true
    );
    let transcript = f.runtime.transcript(f.session, 0, 128).await.unwrap();
    assert!(!transcript.to_string().contains("OPAQUE_P"));
    while let Ok(event) = notifications.try_recv() {
        assert!(!event.to_string().contains("OPAQUE_P"));
    }
    let store = f.runtime.store.lock().unwrap();
    let events = all_events(&store, f.session).unwrap();
    assert_eq!(
        events.iter().filter(|e| e.kind == "tool.started").count(),
        1
    );
    assert_eq!(model_responses(&events).len(), 5);
    let bundle = crate::bundle::build_export(
        &store,
        f.session,
        Default::default(),
        &CancellationToken::new(),
    )
    .unwrap();
    assert_eq!(
        crate::bundle::verify_bundle(&bundle.bytes).unwrap()["verified"],
        true
    );
    let final_index = events
        .iter()
        .rposition(|e| e.kind == "model.response")
        .unwrap();
    let original = message_from(&store, &events[final_index]).unwrap();
    assert_eq!(
        original["provider_continuation"]["contract"],
        "open_ai_responses/reasoning-v4"
    );
    for case in 0..3 {
        let mut changed = events.clone();
        changed[final_index]
            .payload
            .as_object_mut()
            .unwrap()
            .remove("message_asset");
        changed[final_index].payload["message"] = original.clone();
        let carrier = &mut changed[final_index].payload["message"]["provider_continuation"];
        match case {
            0 => carrier["progress"]["index"] = json!(0),
            1 => carrier["progress"]["item"]["content"][0]["text"] = json!("forged progress"),
            _ => {
                carrier["contract"] = json!("open_ai_responses/reasoning-v1");
                carrier.as_object_mut().unwrap().remove("progress");
            }
        }
        assert!(
            replay_events(f.session, &changed, &|r| store.read_asset(r)).is_err(),
            "case {case}"
        );
    }
    let snapshot = events
        .iter()
        .rev()
        .find(|e| e.kind == "request.snapshot")
        .unwrap();
    let frozen_ref: AssetRef =
        serde_json::from_value(snapshot.payload["progress_summary_asset"].clone()).unwrap();
    assert!(
        replay_events(f.session, &events, &|r| {
            if r.sha256 == frozen_ref.sha256 {
                return Err(problem("missing frozen progress"));
            }
            store.read_asset(r)
        })
        .is_err()
    );
    let mut forged: crate::progress::Frozen =
        serde_json::from_slice(&store.read_asset(&frozen_ref).unwrap()).unwrap();
    assert_eq!(forged.version, 2);
    forged.selected_seq = "0".into();
    let bytes = crate::progress::encode(&forged).unwrap();
    let mut forged_ref = frozen_ref.clone();
    forged_ref.bytes = bytes.len() as u64;
    forged_ref.sha256 = crate::progress::hash(&bytes);
    let mut changed = events.clone();
    let index = changed
        .iter()
        .position(|e| e.event_id == snapshot.event_id)
        .unwrap();
    changed[index].payload["progress_summary_asset"] = json!(forged_ref);
    assert!(
        replay_events(f.session, &changed, &|r| {
            if r.sha256 == forged_ref.sha256 {
                return Ok(bytes.clone());
            }
            store.read_asset(r)
        })
        .is_err()
    );
}

fn continuation_named_tool_reply(suffix: &str, name: &str, mut arguments: Value) -> Vec<u8> {
    if let Some(fields) = arguments.as_object_mut() {
        fields
            .entry("description")
            .or_insert(json!("Check test input"));
    }
    sse(&[
        json!({"type":"response.completed","response":{"id":format!("resp_{suffix}"),"status":"completed",
        "output":[reasoning_output(suffix,"OPAQUE_REMINDER"),
        {"type":"function_call","id":format!("fc_{suffix}"),"call_id":format!("call_{suffix}"),
        "name":name,"arguments":arguments.to_string(),"status":"completed"}],"usage":usage()}}),
    ])
}

#[tokio::test]
async fn responses_progress_preserves_periodic_and_self_stop_reminder_order() {
    let f = fixture_with_effort(
        vec![
            continuation_reply("initial", false, "OPAQUE_INITIAL"),
            continuation_named_tool_reply(
                "finish_plan",
                "task_plan_set",
                json!({"expected_revision":1,
            "items":[{"title":"continue work","status":"done"}]}),
            ),
            continuation_reply("continued", false, "OPAQUE_CONTINUED"),
        ],
        RuntimeSettings {
            max_steps: 3,
            context_budget_tokens: Some(1_048_576),
            ..Default::default()
        },
        Some("medium"),
    )
    .await;
    let session = f.session;
    f.runtime
        .db(move |s| {
            s.set_plan(
                session,
                None,
                &[crate::plan::PlanItemInput {
                    id: None,
                    title: "continue work".into(),
                    detail: String::new(),
                    status: Some("pending".into()),
                    depends_on: Vec::new(),
                    revision: None,
                    blocked_reason: None,
                    waiting_for: None,
                    unblock_condition: None,
                }],
            )?;
            let old = (chrono::Utc::now() - chrono::Duration::seconds(601))
                .to_rfc3339_opts(chrono::SecondsFormat::Micros, true);
            s.set_plan_last_reminded_for_test(session, Some(&old))?;
            Ok(())
        })
        .await
        .unwrap();
    save_continuation_progress(&f, true, "Continue pending work using evidence").await;
    submit(&f, "start").await;
    done(&f).await;
    let requests = f.mock.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 3);
    for index in 0..2 {
        let prefix = requests[index]["input"].as_array().unwrap();
        assert_eq!(
            &requests[index + 1]["input"].as_array().unwrap()[..prefix.len()],
            prefix.as_slice()
        );
    }
    let events = history(&f);
    assert!(events.iter().any(|e| e.kind == "request.snapshot"
        && e.payload["reminder"]["rule_id"] == "tasknode.self_stop"));
    assert!(events.iter().any(|e| e.kind == "injection.delivered"));
    let store = f.runtime.store.lock().unwrap();
    let runs = store.list_runs(f.session).unwrap();
    assert_eq!(runs.len(), 2);
    assert!(runs.iter().all(|run| run.status == "completed"));
    assert_eq!(store.plan(f.session).unwrap().items[0].status, "done");
    assert_eq!(
        replay_events(f.session, &events, &|r| store.read_asset(r)).unwrap()["replayable"],
        true
    );
    let bundle = crate::bundle::build_export(
        &store,
        f.session,
        Default::default(),
        &CancellationToken::new(),
    )
    .unwrap();
    assert_eq!(
        crate::bundle::verify_bundle(&bundle.bytes).unwrap()["verified"],
        true
    );
}

#[tokio::test]
async fn responses_progress_model_update_adds_first_selection_after_tool_result() {
    let f = fixture_with_effort(
        vec![
            continuation_named_tool_reply("model_progress_get", "progress_get", json!({})),
            b"__progress_update_from_result__".to_vec(),
            continuation_reply("model_progress_done", false, "OPAQUE_MODEL_PROGRESS"),
        ],
        RuntimeSettings {
            context_budget_tokens: Some(1_048_576),
            ..Default::default()
        },
        Some("medium"),
    )
    .await;
    submit(&f, "record a checkpoint using the current sources").await;
    done(&f).await;
    let requests = f.mock.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 3);
    assert!(progress_inputs(&requests[0]).is_empty());
    assert!(progress_inputs(&requests[1]).is_empty());
    assert_eq!(progress_inputs(&requests[2]).len(), 1);
    assert!(
        progress_inputs(&requests[2])[0]
            .to_string()
            .contains("MODEL_CHECKPOINT")
    );
    for index in 0..2 {
        let prefix = requests[index]["input"].as_array().unwrap();
        assert_eq!(
            &requests[index + 1]["input"].as_array().unwrap()[..prefix.len()],
            prefix.as_slice()
        );
    }
    let view = f.runtime.progress(f.session).await.unwrap();
    assert_eq!(view["revision"], 1);
    assert_eq!(view["summary"]["generated_by"]["kind"], "model");
    let store = f.runtime.store.lock().unwrap();
    let events = all_events(&store, f.session).unwrap();
    let responses = model_responses(&events);
    assert_eq!(responses.len(), 3);
    assert!(
        message_from(&store, responses[0]).unwrap()["provider_continuation"]
            .get("progress")
            .is_none()
    );
    assert!(
        message_from(&store, responses[2]).unwrap()["provider_continuation"]
            .get("progress")
            .is_some()
    );
    assert_eq!(
        message_from(&store, responses[0]).unwrap()["provider_continuation"]["contract"],
        "open_ai_responses/reasoning-v4"
    );
    assert_eq!(
        message_from(&store, responses[2]).unwrap()["provider_continuation"]["contract"],
        "open_ai_responses/reasoning-v4"
    );
    assert_eq!(
        events
            .iter()
            .filter(|e| e.kind == "tool.result" && e.payload["status"] == "completed")
            .count(),
        2
    );
    assert_eq!(
        replay_events(f.session, &events, &|r| store.read_asset(r)).unwrap()["replayable"],
        true
    );
    let bundle = crate::bundle::build_export(
        &store,
        f.session,
        Default::default(),
        &CancellationToken::new(),
    )
    .unwrap();
    assert_eq!(
        crate::bundle::verify_bundle(&bundle.bytes).unwrap()["verified"],
        true
    );
}

fn continuation_failed_reads(tag: &str, count: usize) -> Vec<u8> {
    let mut output = vec![reasoning_output(tag, "OPAQUE_FAILURE")];
    output.extend((0..count).map(|index| json!({"type":"function_call","id":format!("fc_{tag}_{index}"),
        "call_id":format!("call_{tag}_{index}"),"name":"file_read","arguments":"{\"description\":\"Check test input\",\"path\":\"missing-file\"}","status":"completed"})));
    sse(&[
        json!({"type":"response.completed","response":{"id":format!("resp_{tag}"),"status":"completed",
        "output":output,"usage":usage()}}),
    ])
}

#[tokio::test]
async fn responses_failure_reminder_retry_reopen_rate_limit_reset_and_progress() {
    let mut settings = RuntimeSettings {
        context_budget_tokens: Some(1_048_576),
        ..Default::default()
    };
    settings.compaction.enabled = true;
    let mut f = fixture_with_effort(
        vec![
            continuation_failed_reads("failure_initial", 5),
            continuation_reply("failure_first_done", false, "OPAQUE_FIRST_DONE"),
            continuation_failed_reads("failure_more", 4),
            continuation_failed_reads("failure_fifth", 1),
            continuation_reply("failure_second_done", false, "OPAQUE_SECOND_DONE"),
            continuation_named_tool_reply(
                "failure_success",
                "file_read",
                json!({"path":"source.txt"}),
            ),
            continuation_reply("failure_reset", false, "OPAQUE_RESET"),
            continuation_failed_reads("failure_fresh", 5),
            continuation_reply("failure_final", false, "OPAQUE_FINAL"),
        ],
        settings,
        Some("medium"),
    )
    .await;
    std::fs::write(f.workspace.join("source.txt"), "successful read").unwrap();
    save_continuation_progress(&f, true, "Check failures against evidence").await;
    f.mock.fail_request.store(2, Ordering::SeqCst);
    submit(&f, "initial failures").await;
    done(&f).await;
    assert_eq!(f.mock.requests.lock().unwrap().len(), 3);
    assert_eq!(
        crate::failure_reminder::state(&history(&f)).unwrap(),
        (5, 5)
    );
    reopen_continuation_fixture(&mut f).await;
    assert_eq!(f.mock.requests.lock().unwrap().len(), 3);
    assert_eq!(
        f.runtime.lock().sessions[&f.session].help_reminded_failures,
        5
    );
    std::fs::write(
        f.workspace.join("AGENTS.md"),
        "Use the updated failure investigation policy.\n",
    )
    .unwrap();
    for input in [
        "reach the next failure threshold",
        "reset through a successful call",
        "begin a fresh failure streak",
    ] {
        submit(&f, input).await;
        done(&f).await;
    }
    let requests = f.mock.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 10);
    assert_eq!(requests[1], requests[2]);
    for (index, body) in requests.iter().enumerate() {
        assert_eq!(body["instructions"], requests[0]["instructions"]);
        assert!(
            !body["instructions"]
                .as_str()
                .unwrap()
                .contains("Consecutive tool-layer failures:")
        );
        if index > 0 {
            let prefix = requests[index - 1]["input"].as_array().unwrap();
            assert_eq!(
                &body["input"].as_array().unwrap()[..prefix.len()],
                prefix.as_slice()
            );
        }
    }
    let events = history(&f);
    let reminders: Vec<_> = events
        .iter()
        .filter(|e| {
            e.kind == "request.snapshot" && e.payload.get("tool_failure_reminder").is_some()
        })
        .collect();
    assert_eq!(reminders.len(), 3);
    assert_eq!(
        reminders
            .iter()
            .map(
                |e| e.payload["tool_failure_reminder"]["consecutive_failures"]
                    .as_u64()
                    .unwrap()
            )
            .collect::<Vec<_>>(),
        vec![5, 10, 5]
    );
    assert!(
        reminders
            .iter()
            .all(|e| e.payload["tool_failure_reminder"]["version"] == 2
                && e.payload["tool_failure_reminder"]["system_offset"] == 0)
    );
    assert_eq!(crate::failure_reminder::state(&events).unwrap(), (5, 5));
    assert!(!f.runtime.lock().sessions[&f.session].force_manual);
    assert_eq!(
        f.runtime.replay(f.session).await.unwrap()["replayable"],
        true
    );
    assert!(
        !f.runtime
            .transcript(f.session, 0, 128)
            .await
            .unwrap()
            .to_string()
            .contains("OPAQUE_")
    );
    let store = f.runtime.store.lock().unwrap();
    let bundle = crate::bundle::build_export(
        &store,
        f.session,
        Default::default(),
        &CancellationToken::new(),
    )
    .unwrap();
    assert_eq!(
        crate::bundle::verify_bundle(&bundle.bytes).unwrap()["verified"],
        true
    );
    let last = events
        .iter()
        .rposition(|e| e.kind == "model.response")
        .unwrap();
    let original = message_from(&store, &events[last]).unwrap();
    assert_eq!(
        original["provider_continuation"]["contract"],
        "open_ai_responses/reasoning-v4"
    );
    assert!(original["provider_continuation"].get("progress").is_some());
    for case in 0..3 {
        let mut changed = events.clone();
        changed[last]
            .payload
            .as_object_mut()
            .unwrap()
            .remove("message_asset");
        changed[last].payload["message"] = original.clone();
        let carrier = &mut changed[last].payload["message"]["provider_continuation"];
        match case {
            0 => carrier["failure_reminder"]["index"] = json!(0),
            1 => {
                carrier["failure_reminder"]["item"]["content"][0]["text"] = json!("forged reminder")
            }
            _ => {
                carrier["contract"] = json!("open_ai_responses/reasoning-v2");
                carrier.as_object_mut().unwrap().remove("failure_reminder");
            }
        }
        assert!(
            replay_events(f.session, &changed, &|r| store.read_asset(r)).is_err(),
            "case {case}"
        );
    }
    for (field, value) in [
        ("version", json!(1)),
        ("threshold", json!(0)),
        ("consecutive_failures", json!(6)),
        ("system_offset", json!(1)),
        ("injected_at", json!("invalid")),
    ] {
        let mut forged = reminders[0].clone();
        forged.payload["tool_failure_reminder"][field] = value;
        assert!(
            project_snapshot(&|r| store.read_asset(r), &forged, &events).is_err(),
            "{field}"
        );
    }
}

#[tokio::test]
async fn responses_failure_reminder_not_sent_retains_allowance_after_reopen() {
    let mut f = fixture_with_effort(
        vec![continuation_failed_reads("not_sent", 5)],
        RuntimeSettings {
            context_budget_tokens: Some(1_048_576),
            ..Default::default()
        },
        Some("medium"),
    )
    .await;
    let gate = Arc::new(ModelAdmissionGate {
        entered: Notify::new(),
        release: Notify::new(),
    });
    *f.runtime.model_admission_gate.lock().unwrap() = Some(gate.clone());
    submit(&f, "stop before the reminder request").await;
    tokio::time::timeout(Duration::from_secs(5), gate.entered.notified())
        .await
        .unwrap();
    gate.release.notify_one();
    tokio::time::timeout(Duration::from_secs(5), gate.entered.notified())
        .await
        .unwrap();
    f.runtime
        .stop(f.session, StopMode::Immediate)
        .await
        .unwrap();
    gate.release.notify_one();
    done(&f).await;
    assert_eq!(f.mock.requests.lock().unwrap().len(), 1);
    let events = history(&f);
    assert!(events.iter().any(
        |e| e.kind == "request.snapshot" && e.payload["tool_failure_reminder"]["version"] == 2
    ));
    assert!(
        events
            .iter()
            .any(|e| e.kind == "audit.note" && e.payload["action"] == "model_not_sent")
    );
    assert_eq!(crate::failure_reminder::state(&events).unwrap(), (5, 0));
    let prepared: Vec<_> = events
        .iter()
        .filter(|e| e.kind != "model.request.started")
        .cloned()
        .collect();
    assert_eq!(crate::failure_reminder::state(&prepared).unwrap(), (5, 0));
    reopen_continuation_fixture(&mut f).await;
    assert_eq!(f.runtime.lock().sessions[&f.session].failures, 5);
    assert_eq!(
        f.runtime.lock().sessions[&f.session].help_reminded_failures,
        0
    );
    assert_eq!(
        f.runtime.replay(f.session).await.unwrap()["replayable"],
        true
    );
    let store = f.runtime.store.lock().unwrap();
    let bundle = crate::bundle::build_export(
        &store,
        f.session,
        Default::default(),
        &CancellationToken::new(),
    )
    .unwrap();
    assert_eq!(
        crate::bundle::verify_bundle(&bundle.bytes).unwrap()["verified"],
        true
    );
    assert_eq!(f.mock.requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn responses_failure_progress_periodic_and_self_stop_reminders_compose() {
    let f = fixture_with_effort(vec![
        continuation_failed_reads("combined_failures", 5),
        continuation_reply("combined_initial_done", false, "OPAQUE_COMBINED"),
        continuation_named_tool_reply("combined_plan", "task_plan_set", json!({"expected_revision":1,"items":[{"title":"complete after failures","status":"done"}]})),
        continuation_reply("combined_finished", false, "OPAQUE_COMBINED_FINAL"),
    ], RuntimeSettings { max_steps:4, context_budget_tokens:Some(1_048_576), ..Default::default() }, Some("medium")).await;
    let session = f.session;
    f.runtime
        .db(move |s| {
            s.set_plan(
                session,
                None,
                &[crate::plan::PlanItemInput {
                    id: None,
                    title: "complete after failures".into(),
                    detail: String::new(),
                    status: Some("pending".into()),
                    depends_on: Vec::new(),
                    revision: None,
                    blocked_reason: None,
                    waiting_for: None,
                    unblock_condition: None,
                }],
            )?;
            let old = (chrono::Utc::now() - chrono::Duration::seconds(601))
                .to_rfc3339_opts(chrono::SecondsFormat::Micros, true);
            s.set_plan_last_reminded_for_test(session, Some(&old))?;
            Ok(())
        })
        .await
        .unwrap();
    save_continuation_progress(&f, true, "Review current failures and finish the plan").await;
    submit(&f, "start the combined case").await;
    done(&f).await;
    let requests = f.mock.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 4);
    for index in 1..requests.len() {
        assert_eq!(requests[index]["instructions"], requests[0]["instructions"]);
        let prefix = requests[index - 1]["input"].as_array().unwrap();
        assert_eq!(
            &requests[index]["input"].as_array().unwrap()[..prefix.len()],
            prefix.as_slice()
        );
    }
    let events = history(&f);
    assert!(events.iter().any(|e| e.kind == "request.snapshot"
        && e.payload["reminder"]["rule_id"] == "tasknode.self_stop"));
    assert_eq!(
        events
            .iter()
            .filter(|e| e.kind == "request.snapshot"
                && e.payload.get("tool_failure_reminder").is_some())
            .count(),
        1
    );
    assert_eq!(crate::failure_reminder::state(&events).unwrap(), (0, 0));
    let store = f.runtime.store.lock().unwrap();
    assert_eq!(store.plan(f.session).unwrap().items[0].status, "done");
    assert_eq!(store.list_runs(f.session).unwrap().len(), 2);
    assert!(
        store
            .list_runs(f.session)
            .unwrap()
            .iter()
            .all(|run| run.status == "completed")
    );
    assert_eq!(
        replay_events(f.session, &events, &|r| store.read_asset(r)).unwrap()["replayable"],
        true
    );
    let bundle = crate::bundle::build_export(
        &store,
        f.session,
        Default::default(),
        &CancellationToken::new(),
    )
    .unwrap();
    assert_eq!(
        crate::bundle::verify_bundle(&bundle.bytes).unwrap()["verified"],
        true
    );
}

#[tokio::test]
async fn responses_protected_legacy_chain_continues_without_web_read_discovery() {
    let mut f = fixture_with_effort(
        vec![
            continuation_reply("legacy_web_read", false, "OPAQUE_LEGACY_WEB_READ"),
            continuation_reply("continued_web_read", false, "OPAQUE_CONTINUED_WEB_READ"),
        ],
        RuntimeSettings {
            context_budget_tokens: Some(1_048_576),
            ..Default::default()
        },
        Some("medium"),
    )
    .await;

    let old_prefix = super::turn::legacy_prefix_fixture::Guard::before_system_clock(f.session);
    let legacy = super::web_read_tools::legacy_fixture::Guard::enter(f.session);
    submit(&f, "before web read rollout").await;
    done(&f).await;
    assert_eq!(f.mock.requests.lock().unwrap().len(), 1);
    let before = history(&f);
    let snapshot = before
        .iter()
        .find(|event| event.kind == "request.snapshot")
        .unwrap();
    assert_eq!(snapshot.payload["purpose"], "main");
    assert!(
        snapshot.payload["tool_name_mapping"]
            .get("web_read")
            .is_none()
    );
    assert_eq!(model_responses(&before).len(), 1);
    drop(old_prefix);
    drop(legacy);
    assert!(!super::web_read_tools::legacy_fixture::active(f.session));

    reopen_continuation_fixture(&mut f).await;
    assert_eq!(f.mock.requests.lock().unwrap().len(), 1);
    submit(&f, "continue after web read rollout").await;
    done(&f).await;
    let requests = f.mock.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0]["tools"], requests[1]["tools"]);
    let tools = requests[1]["tools"].as_array().unwrap();
    let help = tools.iter().find(|tool| tool["name"] == "help").unwrap();
    assert!(help.to_string().contains("file_read"));
    assert!(!requests[1]["tools"].to_string().contains("web_read"));
    assert!(!requests[1]["tools"].to_string().contains("get_system_time"));
    assert_eq!(requests[0]["instructions"], requests[1]["instructions"]);
    assert!(
        !requests[1]["instructions"]
            .as_str()
            .unwrap()
            .contains(crate::prompts::RESPONSE_LANGUAGE_GUIDANCE)
    );
    assert_eq!(
        requests[1]["input"][1],
        reasoning_output("legacy_web_read", "OPAQUE_LEGACY_WEB_READ")
    );
    assert_eq!(model_responses(&history(&f)).len(), 2);
    let replay = f.runtime.replay(f.session).await.unwrap();
    assert_eq!(replay["replayable"], true);
    assert_eq!(replay["network_called"], false);
    assert_eq!(f.mock.requests.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn responses_unsent_legacy_snapshot_does_not_freeze_response_language() {
    let f = fixture_with_effort(
        vec![continuation_reply("language", false, "OPAQUE_LANGUAGE")],
        RuntimeSettings {
            context_budget_tokens: Some(1_048_576),
            ..Default::default()
        },
        Some("medium"),
    )
    .await;
    let old_prefix = super::turn::legacy_prefix_fixture::Guard::enter(f.session);
    let gate = Arc::new(ModelAdmissionGate {
        entered: Notify::new(),
        release: Notify::new(),
    });
    *f.runtime.model_admission_gate.lock().unwrap() = Some(gate.clone());
    submit(&f, "stop the old request before sending").await;
    tokio::time::timeout(Duration::from_secs(5), gate.entered.notified())
        .await
        .unwrap();
    f.runtime
        .stop(f.session, StopMode::Immediate)
        .await
        .unwrap();
    *f.runtime.model_admission_gate.lock().unwrap() = None;
    gate.release.notify_one();
    done(&f).await;
    drop(old_prefix);
    assert!(f.mock.requests.lock().unwrap().is_empty());
    let before = history(&f);
    assert!(model_responses(&before).is_empty());
    let snapshot = before
        .iter()
        .find(|e| e.kind == "request.snapshot")
        .unwrap();
    assert!(
        snapshot.payload["tool_name_mapping"]
            .as_object()
            .is_some_and(|map| !map.is_empty())
    );
    let asset = serde_json::from_value(snapshot.payload["system_asset"].clone()).unwrap();
    let old_system = f
        .runtime
        .db(move |store| store.read_asset(&asset))
        .await
        .unwrap();
    assert!(
        !String::from_utf8(old_system)
            .unwrap()
            .contains(crate::prompts::RESPONSE_LANGUAGE_GUIDANCE)
    );

    f.runtime.resume(f.session, false).await.unwrap();
    done(&f).await;
    {
        let requests = f.mock.requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert!(
            requests[0]["instructions"]
                .as_str()
                .unwrap()
                .contains(crate::prompts::RESPONSE_LANGUAGE_GUIDANCE)
        );
    }
    let after = history(&f);
    assert_eq!(model_responses(&after).len(), 1);
    let resumed = after
        .iter()
        .rev()
        .find(|e| e.kind == "request.snapshot")
        .unwrap();
    assert_ne!(snapshot.event_id, resumed.event_id);
    // The old snapshot still freezes tool schemas, even without a response.
    assert_eq!(
        snapshot.payload["tools_asset"],
        resumed.payload["tools_asset"]
    );
    assert_eq!(
        f.runtime.replay(f.session).await.unwrap()["replayable"],
        true
    );
}

#[tokio::test]
async fn root_image_responses_encrypted_loopback_reopens_with_the_same_private_projection() {
    use base64::Engine as _;
    let mut f = fixture_with_images(
        Vec::new(),
        RuntimeSettings {
            context_budget_tokens: Some(1_048_576),
            ..Default::default()
        },
        Some("medium"),
        true,
    )
    .await;
    let root = f._temp.path().join("root-image");
    std::fs::create_dir(&root).unwrap();
    let (access, grant) = super::tests::root_image_tests::attach(&f.runtime, f.session, &root);
    let original = crate::images::tests::jpeg_bytes();
    let (normalized, _) = crate::images::normalize_private(&original).unwrap();
    std::fs::write(root.join("image.jpg"), &original).unwrap();
    let args = json!({"root_id":grant.source.root_id,"path":"image.jpg"});

    f.mock.replies.lock().unwrap().extend([
        continuation_named_tool_reply("root_image_one", "root_image_read", args),
        continuation_reply("root_image_two", false, "ROOT_IMAGE_TWO"),
    ]);
    f.runtime.activate();
    f.runtime
        .submit(f.session, Uuid::new_v4(), "inspect root image".into())
        .await
        .unwrap();
    done(&f).await;
    let encoded = base64::engine::general_purpose::STANDARD.encode(&normalized);
    assert_eq!(f.mock.requests.lock().unwrap().len(), 2);
    assert!(
        f.mock.requests.lock().unwrap()[1]
            .to_string()
            .contains(&encoded)
    );
    super::tests::root_image_tests::assert_private_evidence(&f.runtime, f.session, &normalized);
    assert_eq!(
        f.runtime.replay(f.session).await.unwrap()["replayable"],
        true
    );
    let count = super::root_image_tools::private_reads(f.session);
    access
        .revoke_root(grant.created_by, grant.grant_id)
        .unwrap();
    assert!(f.runtime.replay(f.session).await.is_err());
    assert_eq!(super::root_image_tools::private_reads(f.session), count);
    std::fs::remove_file(root.join("image.jpg")).unwrap();
    reopen_continuation_fixture(&mut f).await;
    assert!(f.runtime.replay(f.session).await.is_err());
    assert_eq!(super::root_image_tools::private_reads(f.session), count);
    super::tests::root_image_tests::attach(&f.runtime, f.session, &root);
    assert_eq!(
        f.runtime.replay(f.session).await.unwrap()["replayable"],
        true
    );

    f.mock.replies.lock().unwrap().push_back(continuation_reply(
        "root_image_regrant",
        false,
        "ROOT_IMAGE_REGRANT",
    ));
    f.runtime.activate();
    f.runtime
        .submit(
            f.session,
            Uuid::new_v4(),
            "continue from private copy".into(),
        )
        .await
        .unwrap();
    done(&f).await;
    assert_eq!(f.mock.requests.lock().unwrap().len(), 3);
    assert!(
        f.mock.requests.lock().unwrap()[2]
            .to_string()
            .contains(&encoded)
    );
    let resumed = history(&f);
    let store = f.runtime.store.lock().unwrap();
    let last = model_responses(&resumed).last().copied().unwrap();
    assert!(
        message_from(&store, last).unwrap()["content"]
            .as_str()
            .unwrap()
            .contains("answer root_image_regrant")
    );
}

#[tokio::test]
async fn root_image_responses_old_protected_prefix_does_not_acquire_a_new_tool() {
    let mut f = fixture_with_images(
        vec![continuation_reply("before_root", false, "BEFORE_ROOT")],
        RuntimeSettings {
            context_budget_tokens: Some(1_048_576),
            ..Default::default()
        },
        Some("medium"),
        false,
    )
    .await;
    // Freeze a pre-image prefix. Switching to a visual model must not add
    // an image tool to that protected prefix, even with an attached grant.
    let root = f._temp.path().join("root-image");
    std::fs::create_dir(&root).unwrap();
    let (_, initial_grant) = super::tests::root_image_tests::attach_with_image_permission(
        &f.runtime, f.session, &root, false,
    );
    assert!(!initial_grant.image_read);
    f.runtime.activate();
    f.runtime
        .submit(f.session, Uuid::new_v4(), "establish prefix".into())
        .await
        .unwrap();
    done(&f).await;
    assert_eq!(f.mock.requests.lock().unwrap().len(), 1);
    f.runtime = super::tests::root_image_tests::with_vision(&f.runtime);
    f.runtime.recover().await.unwrap();
    let (_, grant) = super::tests::root_image_tests::attach(&f.runtime, f.session, &root);
    f.runtime.activate();
    assert!(grant.image_read);
    assert_eq!(grant.source, initial_grant.source);
    f.mock.replies.lock().unwrap().extend([
        continuation_named_tool_reply(
            "guess_root",
            "root_image_read",
            json!({"root_id":grant.source.root_id,"path":"absent.png"}),
        ),
        continuation_reply("after_guess", false, "AFTER_GUESS"),
    ]);
    f.runtime
        .submit(f.session, Uuid::new_v4(), "continue".into())
        .await
        .unwrap();
    done(&f).await;
    let store = f.runtime.store.lock().unwrap();
    let history = all_events(&store, f.session).unwrap();
    assert!(
        !history
            .iter()
            .any(|event| event.payload.get("root_image").is_some())
    );
    assert!(
        history
            .iter()
            .filter(|event| event.kind == "request.snapshot" && event.payload["purpose"] == "main")
            .all(|event| event.payload["tool_name_mapping"]
                .get("root_image_read")
                .is_none())
    );

    let requests = f.mock.requests.lock().unwrap();
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[0]["tools"], requests[1]["tools"]);
    assert_eq!(requests[1]["tools"], requests[2]["tools"]);
    assert!(
        history
            .iter()
            .filter(|event| event.kind == "request.snapshot")
            .all(|event| event.payload["tool_name_mapping"]["root_file_read"] == "root.file.read")
    );
    drop(requests);
    let last = model_responses(&history).last().copied().unwrap();
    assert!(
        message_from(&store, last).unwrap()["content"]
            .as_str()
            .unwrap()
            .contains("answer after_guess")
    );
    assert!(history.iter().any(|event| {
        event.kind == "tool.result"
            && event.payload["message"]["content"]
                .as_str()
                .is_some_and(|content| content.contains("root_image_not_available"))
    }));
}

#[tokio::test]
async fn ssh_responses_first_grant_cannot_change_an_existing_protected_prefix() {
    let f = fixture_with_images(
        vec![continuation_reply("ssh_before", false, "SSH_BEFORE")],
        RuntimeSettings {
            context_budget_tokens: Some(1_048_576),
            ..Default::default()
        },
        Some("medium"),
        true,
    )
    .await;
    // Install authority from startup, but issue no SSH grant before the signed prefix.
    let (sender, _) = broadcast::channel(64);
    let access = Arc::new(crate::history_access::HistoryAccess::new(sender));
    let settings = crate::remote_ssh::RemoteSshSettings {
        ssh_program: Some("/usr/bin/ssh".into()),
        connections: [(
            "fixture".into(),
            crate::remote_ssh::ConnectionConfig {
                host: "127.0.0.1".into(),
                port: 1,
                user: "tester".into(),
                identity_file: "/never-read-a-real-key".into(),
                host_key_type: "ssh-ed25519".into(),
                host_key_base64:
                    "AAAAC3NzaC1lZDI1NTE5AAAAIAkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJ".into(),
                host_key_sha256: "SHA256:xcTb/ZL8NmQsvo9k2j/c7dIyp7nvDnswfPZHlzcZwz0".into(),
                authorization_scope: crate::remote_ssh::AuthorizationScope::AccountReadonly,
                allow_execute: false,
                allow_write: false,
            },
        )]
        .into(),
    };
    access.install_remote_ssh(&settings).unwrap();
    f.runtime.install_history_access(access.clone());
    f.runtime.activate();
    f.runtime
        .submit(
            f.session,
            Uuid::new_v4(),
            "establish protected prefix".into(),
        )
        .await
        .unwrap();
    done(&f).await;
    assert_eq!(f.mock.requests.lock().unwrap().len(), 1);
    assert!(
        !f.mock.requests.lock().unwrap()[0]["tools"]
            .to_string()
            .contains("ssh_read")
    );
    let workspace = f
        .runtime
        .store
        .lock()
        .unwrap()
        .get_session(f.session)
        .unwrap()
        .workspace_id;
    let source = access.configured_remote_ssh(workspace).pop().unwrap();
    access
        .grant_remote_ssh(
            Uuid::new_v4(),
            workspace,
            f.session,
            "fixture",
            &source.configuration_sha256,
            &["read".to_string()],
            access.prepare_generation().unwrap(),
        )
        .unwrap();
    f.runtime
        .submit(f.session, Uuid::new_v4(), "use newly authorized SSH".into())
        .await
        .unwrap();
    done(&f).await;
    assert_eq!(
        f.mock.requests.lock().unwrap().len(),
        1,
        "blocked transition must not reach provider"
    );
    let after = history(&f);
    assert!(after.iter().any(|e| e.kind == "audit.note"
        && e.payload["action"] == "provider_continuation_blocked"
        && e.payload["code"] == "continuation_prefix_changed"));
    assert!(
        !after
            .iter()
            .any(|e| e.kind == "audit.note" && e.payload["version"] == 8)
    );
    assert!(!after.iter().any(|e| e.kind == "tool.started"));
}

// ---------------------------------------------------------------------------
// PC-003: only transient in-stream errors reuse the bounded model retry loop
// ---------------------------------------------------------------------------

fn stream_error_event(code: &str) -> Vec<u8> {
    sse(&[json!({
        "type": "error",
        "code": code,
        "message": "secret provider text"
    })])
}

#[tokio::test]
async fn responses_stream_error_events_retry_within_model_retry_limit() {
    for (code, kind, provider_code) in [
        ("overloaded", "server", "provider_server_error"),
        ("rate_limit_exceeded", "rate_limit", "provider_rate_limit"),
    ] {
        let f = fixture(
            vec![stream_error_event(code), text_reply("recovered")],
            RuntimeSettings {
                context_budget_tokens: Some(1_048_576),
                model_retry_limit: 1,
                ..Default::default()
            },
        )
        .await;
        let wire_bodies = f.mock.retry_bodies.get_or_init(Default::default);
        submit(&f, "start").await;
        done(&f).await;
        let requests = wire_bodies.lock().unwrap();
        assert_eq!(requests.len(), 2, "{code}");
        assert!(
            requests[0] == requests[1],
            "{code} retry must resend identical request bytes"
        );
        let events = history(&f);
        let failure = events
            .iter()
            .find(|event| event.kind == "model.failed")
            .unwrap_or_else(|| panic!("{code} must be audited as model.failed"));
        assert_eq!(failure.payload["kind"], kind, "{code}");
        assert_eq!(failure.payload["code"], provider_code, "{code}");
        assert_eq!(failure.payload["http_status"], Value::Null, "{code}");
        assert_eq!(failure.payload["retryable"], true, "{code}");
        assert!(
            events
                .iter()
                .any(|event| event.kind == "run.finished"
                    && event.payload["status"] == "completed"),
            "{code} retry must let the run complete"
        );
    }
}

#[tokio::test]
async fn responses_stream_quota_errors_do_not_retry() {
    for code in ["insufficient_quota", "quota_exceeded"] {
        for terminal in [
            json!({"type":"error", "code":code, "message":"private quota detail"}),
            json!({"type":"response.failed", "response":{"status":"failed",
                "error":{"code":code, "message":"private quota detail"}}}),
        ] {
            let f = fixture(
                vec![sse(&[terminal])],
                RuntimeSettings {
                    context_budget_tokens: Some(1_048_576),
                    model_retry_limit: 1,
                    ..Default::default()
                },
            )
            .await;
            submit(&f, "start").await;
            done(&f).await;
            assert_eq!(f.mock.requests.lock().unwrap().len(), 1, "{code}");
            let events = history(&f);
            let mut failures = events.iter().filter(|event| event.kind == "model.failed");
            let failure = failures.next().unwrap();
            assert!(failures.next().is_none(), "{code}");
            assert_eq!(failure.payload["kind"], "rate_limit", "{code}");
            assert_eq!(failure.payload["code"], "provider_rate_limit", "{code}");
            assert_eq!(failure.payload["http_status"], Value::Null, "{code}");
            assert_eq!(failure.payload["retryable"], false, "{code}");
            assert!(failure.payload["partial_audit_asset"].is_object(), "{code}");
            assert!(!failure.payload.to_string().contains("private quota detail"));
            assert!(model_responses(&events).is_empty());
            assert!(
                events
                    .iter()
                    .any(|e| e.kind == "run.finished" && e.payload["status"] == "failed")
            );
        }
    }
}
