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
                "document":json!({"pending":["MODEL_CHECKPOINT"]}),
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
    done_within(f, Duration::from_secs(8)).await;
}

async fn done_within(f: &Fixture, timeout: Duration) {
    f.runtime.drain(timeout).await;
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
    assert_eq!(f.mock.requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn responses_thinking_off_keeps_only_visible_text_on_follow_up_and_replay() {
    let reasoning = reasoning_output("unsolicited", "PRIVATE_UNREQUESTED_CIPHER");
    let reply = sse(&[
        json!({"type":"response.output_item.added","output_index":0,"item":reasoning}),
        json!({"type":"response.reasoning_text.delta","delta":"PRIVATE_UNREQUESTED_TEXT"}),
        json!({"type":"response.output_item.done","output_index":0,"item":reasoning}),
        json!({"type":"response.completed","response":{"status":"completed","output":[reasoning,
            {"type":"message","role":"assistant","content":[{"type":"output_text","text":"visible reply"}]}]}}),
    ]);
    let f = fixture_with_modes(
        vec![reply, text_reply("continued")],
        RuntimeSettings {
            context_budget_tokens: Some(1_048_576),
            ..RuntimeSettings::default()
        },
        None,
        false,
        Some(false),
        false,
    )
    .await;
    for prompt in ["answer", "continue"] {
        submit(&f, prompt).await;
        done(&f).await;
    }
    let requests = f.mock.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0]["reasoning"]["effort"], "none");
    assert!(requests[1]["input"].to_string().contains("visible reply"));
    assert!(!requests[1].to_string().contains("PRIVATE_UNREQUESTED"));
    let events = history(&f);
    assert_eq!(model_responses(&events).len(), 2);
    assert!(
        events
            .iter()
            .all(|event| !event.payload.to_string().contains("PRIVATE_UNREQUESTED"))
    );
    assert_eq!(
        f.runtime.replay(f.session).await.unwrap()["replayable"],
        true
    );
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

    let snapshot = events
        .iter()
        .find(|e| e.kind == "request.snapshot")
        .unwrap();
    let copy = &snapshot.payload["request_body_asset"]["sha256"];
    let reads = std::cell::Cell::new(0);
    crate::recall::execute(
        &|asset| {
            if *copy == asset.sha256 {
                reads.set(reads.get() + 1);
            }
            f.runtime.store.lock().unwrap().read_asset(asset)
        },
        &events,
        crate::recall::Request {
            session: f.session,
            run: serde_json::from_value(snapshot.payload["run_id"].clone()).unwrap(),
            step: serde_json::from_value(snapshot.payload["step_id"].clone()).unwrap(),
            name: "context.search",
            args: json!({"query":"one sentence","source":"human"}),
            max_bytes: crate::recall::MAX_RESULT,
        },
        &[],
        &|| Ok(()),
    )
    .unwrap();
    assert_eq!(reads.get(), 1);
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
        f.runtime.queue_compact(f.session).await.unwrap()["queued"],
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

    // A later switch to Chat still resolves the checkpoint in the original
    // Responses layout. Do not load the request to try a Chat-only shortcut.
    let snapshot = events
        .iter()
        .rfind(|e| crate::projection::is_main_projection(e))
        .unwrap();
    assert_eq!(
        snapshot.payload["context_plan_summary"]["l2"]["insertion_index"],
        0
    );
    let copy = &snapshot.payload["request_body_asset"]["sha256"];
    let reads = std::cell::Cell::new(0);
    let mut cache = None;
    let checkpoint = crate::projection::live_checkpoint(
        &|asset| {
            if *copy == asset.sha256 {
                reads.set(reads.get() + 1);
            }
            f.runtime.store.lock().unwrap().read_asset(asset)
        },
        &events,
        &json!({"provider":"chat"}),
        &ProviderConfig::default(),
        true,
        &crate::projection::live_model_history(&events),
        &mut cache,
    )
    .unwrap()
    .unwrap();
    assert_eq!(checkpoint.snapshot_id, snapshot.event_id);
    assert_eq!(reads.get(), 1);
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
        assert_eq!(error.code(), "incompatible_history_reasoning_content");
    }
}

#[tokio::test]
async fn responses_incomplete_call_is_not_dispatched_before_retry() {
    let call = json!({"type":"function_call","id":"fc","call_id":"call","name":"file_read",
        "arguments":"{\"description\":\"Read test file\",\"path\":\"source.txt\"}"});
    let mut incomplete = call.clone();
    incomplete["status"] = json!("incomplete");
    let reply = sse(&[
        json!({"type":"response.output_item.done","output_index":0,"item":call}),
        json!({"type":"response.completed","response":{"status":"completed",
            "output":[incomplete],"usage":usage()}}),
    ]);
    let f = fixture(
        vec![reply, text_reply("recovered")],
        RuntimeSettings {
            model_retry_limit: 1,
            ..RuntimeSettings::default()
        },
    )
    .await;
    std::fs::write(f.workspace.join("source.txt"), "must not be read").unwrap();
    submit(&f, "read the file").await;
    done(&f).await;
    let events = history(&f);
    assert!(!events.iter().any(|e| matches!(
        e.kind.as_str(),
        "tool.started" | "tool.result" | "approval.requested"
    )));
    let failure = events.iter().find(|e| e.kind == "model.failed").unwrap();
    assert_eq!(failure.payload["code"], "incomplete_tool_call");
    let responses = model_responses(&events);
    assert_eq!(responses.len(), 1);
    assert_eq!(responses[0].payload["message"]["content"], "recovered");
    let requests = f.mock.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0], requests[1]);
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

fn metered_reply(id: &str, tokens: u64) -> Vec<u8> {
    with_input_tokens(continuation_reply(id, false, "OPAQUE_TEST"), tokens)
}

fn with_input_tokens(reply: Vec<u8>, tokens: u64) -> Vec<u8> {
    let mut value = String::from_utf8(reply).unwrap();
    value = value
        .replace(
            "\"input_tokens\":12",
            &format!("\"input_tokens\":{}", tokens),
        )
        .replace(
            "\"total_tokens\":15",
            &format!("\"total_tokens\":{}", tokens + 3),
        );
    value.into_bytes()
}

fn million_token_model(f: &Fixture, level: &str) {
    let mut catalog = f.runtime.registry().catalog().clone();
    let model = catalog
        .providers
        .get_mut("legacy")
        .unwrap()
        .models
        .get_mut("default")
        .unwrap();
    model.context_window = 1_000_000;
    model.legacy_context = false;
    model.context_window_source = crate::providers::catalog::ContextWindowSource::Declared;
    model.thinking = true;
    model.thinking_level_map.clear();
    model.thinking_levels = vec!["high".into(), "none".into()];
    model.default_thinking_level = Some(level.into());
    *f.runtime.registry.write().unwrap() = Arc::new(
        crate::runtime::ProviderRegistry::with_test_lookup(
            catalog,
            Arc::new(|_| Some("mock".into())),
        )
        .unwrap(),
    );
}

#[tokio::test]
async fn responses_protected_checkpoint_resumes_at_the_local_limit_and_replays() {
    for manual in [false, true] {
        let summary = json!({"goal":"retain old","constraints":[],"completed":[],"open":[],"risks":[],"next":[]});
        let mut frames = vec![
            metered_reply("first", 600000),
            // Cross the actual send limit (1M - 64 - 256) to exercise
            // pause / manual recovery. 800K alone only triggers compaction.
            metered_reply("second", if manual { 999_118 } else { 799_118 }),
        ];
        if manual {
            frames.push(text_reply("malformed summary"));
            frames.push(text_reply("still malformed"));
        }
        // Some routes emit reasoning even though the single-use summary
        // request has disabled reasoning and never needs to replay it.
        let reasoning = json!({"type":"reasoning","id":"rs_summary","summary":[]});
        let visible = json!({"type":"message","id":"msg_summary","role":"assistant","status":"completed",
            "content":[{"type":"output_text","text":summary.to_string()}]});
        frames.extend([
            sse(&[
                json!({"type":"response.output_item.added","output_index":0,"item":reasoning}),
                json!({"type":"response.reasoning_text.delta","output_index":0,"delta":"PRIVATE_SUMMARY_TRACE"}),
                json!({"type":"response.output_item.done","output_index":0,"item":reasoning}),
                json!({"type":"response.completed","response":{"status":"completed","output":[reasoning,visible],"usage":usage()}}),
            ]),
            continuation_reply("after", false, "NEW_PROOF"),
            continuation_reply("next", false, "LAST_PROOF"),
        ]);
        let f = fixture_with_effort(
            frames,
            RuntimeSettings {
                compaction: crate::compaction::CompactionSettings {
                    enabled: true,
                    l1_keep_recent_messages: 2,
                    ..Default::default()
                },
                ..Default::default()
            },
            Some("high"),
        )
        .await;
        million_token_model(&f, "high");
        submit(&f, &"older context details ".repeat(1100)).await;
        done(&f).await;
        submit(&f, "more work").await;
        done(&f).await;
        submit(&f, &"add enough text to cross the threshold ".repeat(360)).await;
        done(&f).await;
        if manual {
            assert!(history(&f).iter().any(|e| e.kind == "run.finished"
                && e.payload["context_block_reason"] == "l2_summary_invalid_output"));
            f.runtime.request_compact(f.session).await.unwrap();
            done(&f).await;
            assert_eq!(f.mock.requests.lock().unwrap().len(), 5);
            f.runtime.resume(f.session, false).await.unwrap();
            done(&f).await;
        }
        assert!(
            !history(&f)
                .iter()
                .any(|e| e.kind == "model.failed" && e.payload["purpose"] == "context_summary")
        );
        submit(&f, "verify continuation").await;
        done(&f).await;
        let requests = f.mock.requests.lock().unwrap().clone();
        assert_eq!(requests.len(), if manual { 7 } else { 5 });
        let input = requests[requests.len() - 3].to_string();
        assert!(input.contains("older context details"));
        assert!(!input.contains("OPAQUE_TEST"));
        let main = requests.last().unwrap()["input"].to_string();
        assert!(main.contains("retain old"));
        assert!(!main.contains("PRIVATE_SUMMARY_TRACE"));
        assert!(!main.contains("rs_summary"));
        assert!(!main.contains("older context details"));
        assert!(main.contains("NEW_PROOF"));
        assert_eq!(main.matches("OPAQUE_TEST").count(), 1);
        assert_eq!(
            f.runtime.replay(f.session).await.unwrap()["replayable"],
            true
        );
    }
}

#[tokio::test]
async fn responses_compact_inside_one_tool_loop_preserves_only_the_retained_pair() {
    for (manual, oversized) in [(false, false), (true, false), (false, true)] {
        let summary = json!({"goal":"finish inspection","constraints":[],"completed":[],"open":[],"risks":[],"next":[]});
        let mut frames = vec![
            continuation_reply("old", true, "OLD_CIPHERTEXT"),
            with_input_tokens(
                continuation_reply("live", true, "LIVE_CIPHERTEXT"),
                if manual { 12 } else { 600_000 },
            ),
        ];
        if !manual {
            frames.push(text_reply(&summary.to_string()));
        }
        frames.push(continuation_reply("final", false, "FINAL_CIPHERTEXT"));
        if manual {
            frames.push(text_reply(&summary.to_string()));
        }
        frames.push(continuation_reply("later", false, "NEXT_CIPHERTEXT"));
        let mut f = fixture_with_effort(
            frames,
            RuntimeSettings {
                context_budget_tokens: oversized.then_some(64_000),
                compaction: crate::compaction::CompactionSettings {
                    l1_keep_recent_messages: 2,
                    ..Default::default()
                },
                ..Default::default()
            },
            Some("high"),
        )
        .await;
        million_token_model(&f, "high");
        std::fs::write(f.workspace.join("source.txt"), "test content").unwrap();
        // A quote-heavy user message fits in the main wire request, but
        // escaping its first complete tool group again exceeds the summary cap.
        let prompt = if oversized {
            "\"".repeat(60_000)
        } else {
            "old context ".repeat(900)
        };
        submit(&f, &prompt).await;
        done(&f).await;
        if manual {
            f.runtime.request_compact(f.session).await.unwrap();
            done(&f).await;
        }
        let requests = f.mock.requests.lock().unwrap().clone();
        assert_eq!(requests.len(), 4, "manual={manual}");
        let summary_input = requests[if manual { 3 } else { 2 }]["input"].to_string();
        assert_eq!(summary_input.contains("Partial excerpts"), oversized);
        assert!(summary_input.contains("call_old"));
        assert!(!summary_input.contains("call_live"));
        assert!(!summary_input.contains("CIPHERTEXT"));
        if !manual {
            let resumed = requests[3]["input"].to_string();
            assert!(resumed.contains("LIVE_CIPHERTEXT"));
            assert!(!resumed.contains("OLD_CIPHERTEXT"));
            assert_eq!(resumed.matches("function_call_output").count(), 1);
        }
        reopen_continuation_fixture(&mut f).await;
        million_token_model(&f, "high");
        submit(&f, "continue").await;
        done(&f).await;
        let requests = f.mock.requests.lock().unwrap().clone();
        assert_eq!(requests.len(), 5);
        let tail = requests[4]["input"].to_string();
        assert!(tail.contains("finish inspection"));
        assert!(!tail.contains("OLD_CIPHERTEXT"));
        assert!(!tail.contains("call_old"));
        assert_eq!(tail.matches("LIVE_CIPHERTEXT").count(), 1);
        assert_eq!(tail.matches("FINAL_CIPHERTEXT").count(), 1);
        assert_eq!(tail.matches("function_call_output").count(), 1);
        assert_eq!(tail.matches("call_live").count(), 2);
        assert_eq!(
            f.runtime.replay(f.session).await.unwrap()["replayable"],
            true
        );
    }
}

#[tokio::test]
async fn responses_idle_protected_checkpoint_keeps_tool_pair_after_reopen() {
    let summary = json!({"goal":"retain named goal","constraints":[],"completed":[],"open":[],"risks":[],"next":[]});
    let mut f = fixture_with_effort(
        vec![
            continuation_reply("first", false, "OLD_PROOF"),
            continuation_reply("paired", true, "TOOL_PROOF"),
            continuation_reply("last", false, "RETAINED_PROOF"),
            text_reply(&summary.to_string()),
            continuation_reply("next", false, "NEW_PROOF"),
        ],
        RuntimeSettings {
            compaction: crate::compaction::CompactionSettings {
                enabled: true,
                l1_keep_recent_messages: 2,
                ..Default::default()
            },
            ..Default::default()
        },
        Some("high"),
    )
    .await;
    submit(&f, &"old context ".repeat(800)).await;
    done(&f).await;
    submit(&f, "do work").await;
    done(&f).await;
    f.runtime.request_compact(f.session).await.unwrap();
    done(&f).await;
    assert_eq!(f.mock.requests.lock().unwrap().len(), 4);
    reopen_continuation_fixture(&mut f).await;
    submit(&f, "continue").await;
    done(&f).await;
    let requests = f.mock.requests.lock().unwrap().clone();
    let main = requests.last().unwrap()["input"].to_string();
    assert!(main.contains("retain named goal"));
    assert!(!main.contains("OLD_PROOF"));
    assert!(main.contains("TOOL_PROOF"));
    assert!(main.contains("RETAINED_PROOF"));
    assert_eq!(main.matches("function_call_output").count(), 1);
    assert_eq!(
        f.runtime.replay(f.session).await.unwrap()["replayable"],
        true
    );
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
    std::fs::write(f.workspace.join("source.txt"), "effort source").unwrap();
    submit(&f, "establish low effort").await;
    done(&f).await;
    configuration_effort(&f, "high");
    std::fs::write(
        f.workspace.join("AGENTS.md"),
        "Instructions alongside higher effort.\n",
    )
    .unwrap();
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
        let _ = changed;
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
    let _store = f.runtime.store.lock().unwrap();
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
    assert!(!is_effective_history(
        state,
        &crate::projection::bound_history(&events)
    ));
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
    std::fs::write(f.workspace.join("source.txt"), "dynamic tool source").unwrap();
    submit(&f, "establish a prefix with no tools").await;
    done(&f).await;
    assert_eq!(f.mock.requests.lock().unwrap().len(), 1);
    dynamic_tools(&f, true);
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
        assert_eq!(request["parallel_tool_calls"], false);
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
        let _ = changed;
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
    let _store = f.runtime.store.lock().unwrap();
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
        let _ = changed;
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
        let _ = changed;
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
    let _ = missing;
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
        let _ = changed;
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
async fn responses_empty_reasoning_retries_without_committing_a_phantom_turn() {
    let empty = sse(&[json!({"type":"response.completed","response":{
        "status":"completed","usage":usage(),"output":[reasoning_output("empty","NOT_FOR_REPLAY")]
    }})]);
    let answer = sse(&[
        json!({"type":"response.output_item.done","output_index":1,"item":{
            "type":"message","id":"m","role":"assistant","status":"completed",
            "content":[{"type":"output_text","text":"recovered"}]
        }}),
        json!({"type":"response.completed","response":{
            "status":"completed","usage":usage(),"output":[reasoning_output("ok","REPLAY_ME")]
        }}),
    ]);
    let f = fixture_with_effort(
        vec![empty, answer, continuation_reply("next", false, "NEXT")],
        RuntimeSettings {
            model_retry_limit: 1,
            empty_reply_limit: 2,
            ..Default::default()
        },
        Some("high"),
    )
    .await;
    let wire = f.mock.retry_bodies.get_or_init(Default::default);
    submit(&f, "begin").await;
    done(&f).await;
    {
        let attempts = wire.lock().unwrap();
        assert_eq!(attempts.len(), 2);
        assert!(attempts[0] == attempts[1]);
    }
    let events = history(&f);
    let failed = events.iter().find(|e| e.kind == "model.failed").unwrap();
    assert_eq!(failed.payload["code"], "responses_empty_output");
    assert_eq!(failed.payload["retryable"], true);
    assert_eq!(failed.payload["usage"]["prompt_tokens"], 12);
    assert_eq!(
        failed.payload["responses_output"]["terminal"]["reasoning"],
        1
    );
    assert!(!failed.payload.to_string().contains("NOT_FOR_REPLAY"));
    assert_eq!(model_responses(&events).len(), 1);
    submit(&f, "continue").await;
    done(&f).await;
    let requests = f.mock.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 3);
    let input = requests[2]["input"].to_string();
    assert!(input.contains("REPLAY_ME") && input.contains("recovered"));
    assert!(!input.contains("NOT_FOR_REPLAY"));
    assert_eq!(
        f.runtime.replay(f.session).await.unwrap()["replayable"],
        true
    );
}

#[tokio::test]
async fn responses_finished_text_without_replay_item_gets_one_protocol_retry() {
    for (part_only, recover) in [(false, true), (false, false), (true, true), (true, false)] {
        let text = if part_only {
            json!({"type":"response.content_part.done","item_id":"m","output_index":1,
                "content_index":0,"part":{"type":"output_text","text":"UNCOMMITTED_TEXT"}})
        } else {
            json!({"type":"response.output_text.done","item_id":"m","output_index":1,
                "content_index":0,"text":"UNCOMMITTED_TEXT"})
        };
        let missing = sse(&[
            text,
            json!({"type":"response.completed","response":{"status":"completed",
                "output":[reasoning_output("only","UNCOMMITTED_STATE")],"usage":usage()}}),
        ]);
        let second = if recover {
            continuation_reply("ok", false, "FINAL")
        } else {
            missing.clone()
        };
        let f = fixture_with_effort(
            vec![missing, second],
            RuntimeSettings {
                model_retry_limit: 5,
                ..Default::default()
            },
            Some("high"),
        )
        .await;
        let wire = f.mock.retry_bodies.get_or_init(Default::default);
        submit(&f, "begin").await;
        done(&f).await;
        {
            let attempts = wire.lock().unwrap();
            assert_eq!(attempts.len(), 2);
            assert_eq!(attempts[0], attempts[1]);
        }
        let events = history(&f);
        let failures: Vec<_> = events.iter().filter(|e| e.kind == "model.failed").collect();
        assert_eq!(failures.len(), if recover { 1 } else { 2 });
        for (i, failure) in failures.iter().enumerate() {
            assert_eq!(
                failure.payload["code"],
                "continuation_missing_visible_output"
            );
            assert_eq!(failure.payload["retryable"], i == 0);
        }
        assert_eq!(model_responses(&events).len(), usize::from(recover));
        assert!(!events.iter().any(|e| e.kind == "tool.started"));
        assert_eq!(
            f.runtime.replay(f.session).await.unwrap()["replayable"],
            true
        );
    }
}

#[tokio::test]
async fn responses_empty_default_recovers_on_fourth_or_fifth_attempt() {
    let empty = sse(&[json!({"type":"response.completed","response":{
        "status":"completed","usage":usage(),"output":[reasoning_output("empty","NOT_FOR_REPLAY")]
    }})]);
    let recover = async |attempt: usize| {
        let mut replies = vec![empty.clone(); attempt - 1];
        replies.push(continuation_reply("ok", false, "FINAL"));
        let f = fixture_with_effort(replies, RuntimeSettings::default(), Some("high")).await;
        submit(&f, "begin").await;
        done_within(&f, Duration::from_secs(50)).await;
        assert_eq!(f.mock.requests.lock().unwrap().len(), attempt);
        assert_eq!(model_responses(&history(&f)).len(), 1);
    };
    tokio::join!(recover(4), recover(5));
}

#[tokio::test]
async fn responses_empty_default_retries_then_resumes_without_committing_empty_messages() {
    let blank = sse(&[json!({"type":"response.completed","response":{
        "status":"completed","usage":usage(),"output":[]
    }})]);
    let thinking = sse(&[json!({"type":"response.completed","response":{
        "status":"completed","usage":usage(),"output":[reasoning_output("empty","NOT_FOR_REPLAY")]
    }})]);
    let f = fixture_with_effort(
        vec![
            blank.clone(),
            thinking.clone(),
            blank.clone(),
            thinking,
            blank,
            continuation_reply("ok", false, "FINAL"),
        ],
        RuntimeSettings::default(),
        Some("high"),
    )
    .await;
    let wire = f.mock.retry_bodies.get_or_init(Default::default);
    let start = tokio::time::Instant::now();
    submit(&f, "begin").await;
    done_within(&f, Duration::from_secs(50)).await;
    assert!(start.elapsed() >= Duration::from_secs(36));
    let events = history(&f);
    let failures: Vec<_> = events.iter().filter(|e| e.kind == "model.failed").collect();
    assert_eq!(failures.len(), 5);
    for (index, failure) in failures.iter().enumerate() {
        assert_eq!(failure.payload["code"], "responses_empty_output");
        assert_eq!(failure.payload["empty_replies"], index + 1);
        assert_eq!(failure.payload["empty_reply_limit"], 5);
        assert_eq!(failure.payload["retryable"], index < 4);
    }
    assert!(model_responses(&events).is_empty());
    assert!(!events.iter().any(|e| e.kind == "tool.started"));
    {
        let bodies = wire.lock().unwrap();
        assert_eq!(bodies.len(), 5);
        assert!(bodies.windows(2).all(|pair| pair[0] == pair[1]));
    }
    f.runtime.resume(f.session, false).await.unwrap();
    done(&f).await;
    assert_eq!(wire.lock().unwrap().len(), 6);
    assert_eq!(model_responses(&history(&f)).len(), 1);
}

#[tokio::test]
async fn responses_empty_reasoning_stops_at_either_configured_limit() {
    let empty = sse(&[json!({"type":"response.completed","response":{
        "status":"completed","output":[reasoning_output("empty","OPAQUE")]
    }})]);
    for (empty_reply_limit, model_retry_limit, expected) in
        [(2, 5, 2), (3, 0, 1), (1, 5, 1), (3, 5, 3)]
    {
        let f = fixture_with_effort(
            vec![empty.clone(); 3],
            RuntimeSettings {
                empty_reply_limit,
                model_retry_limit,
                ..Default::default()
            },
            Some("high"),
        )
        .await;
        submit(&f, "begin").await;
        done(&f).await;
        assert_eq!(f.mock.requests.lock().unwrap().len(), expected);
        let events = history(&f);
        let failed = events
            .iter()
            .rev()
            .find(|e| e.kind == "model.failed")
            .unwrap();
        assert_eq!(failed.payload["retryable"], false);
        assert_eq!(failed.payload["code"], "responses_empty_output");
        assert!(model_responses(&events).is_empty());
        assert!(!events.iter().any(|event| event.kind == "tool.started"));
    }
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

#[tokio::test]
async fn responses_mid_session_team_blackboard_and_thinking_toggles_reset_continuation_and_replay()
{
    let f = fixture_with_effort(
        vec![
            continuation_reply("first turn", false, "OPAQUE_TURN_1"),
            continuation_reply(
                "second turn with team and blackboard",
                false,
                "OPAQUE_TURN_2",
            ),
            continuation_reply("third turn after thinking switch", false, "OPAQUE_TURN_3"),
        ],
        RuntimeSettings {
            context_budget_tokens: Some(1_048_576),
            ..Default::default()
        },
        Some("medium"),
    )
    .await;
    submit(&f, "establish responses continuation").await;
    done(&f).await;

    f.runtime
        .set_session_team_mode(f.session, true)
        .await
        .unwrap();
    let session = f.session;
    f.runtime
        .db(move |store| store.set_blackboard_mode(session, true))
        .await
        .unwrap();
    submit(&f, "continue with team and blackboard enabled").await;
    done(&f).await;

    let mut catalog = f.runtime.registry().catalog().clone();
    let model = catalog
        .providers
        .get_mut("legacy")
        .unwrap()
        .models
        .get_mut("default")
        .unwrap();
    model.thinking = true;
    model.thinking_level_map.clear();
    model.thinking_levels = vec!["low".into(), "medium".into(), "high".into()];
    model.default_thinking_level = Some("medium".into());
    *f.runtime.registry.write().unwrap() = Arc::new(
        crate::runtime::ProviderRegistry::with_test_lookup(
            catalog,
            Arc::new(|_| Some("fake".into())),
        )
        .unwrap(),
    );
    let rev = f
        .runtime
        .db(move |store| Ok(store.session_metadata(session)?.revision))
        .await
        .unwrap();
    f.runtime
        .set_thinking_level(f.session, Uuid::new_v4(), rev, Some("high".into()))
        .await
        .unwrap();
    submit(&f, "continue with higher effort").await;
    done(&f).await;

    let requests = f.mock.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 3);
    let second_tools: Vec<_> = requests[1]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    assert!(
        second_tools.contains(&"team_spawn"),
        "second_tools={second_tools:?}"
    );
    assert!(!second_tools.contains(&"blackboard_get"));
    assert!(
        requests[1]["instructions"]
            .as_str()
            .is_some_and(|s| s.contains("@blackboard.md")),
        "expected @blackboard.md guidance in second Responses instructions"
    );
    assert_eq!(requests[2]["reasoning"]["effort"], "high");

    let events = history(&f);
    let snapshots: Vec<_> = events
        .iter()
        .filter(|e| e.kind == "request.snapshot" && e.payload["purpose"] == "main")
        .collect();
    assert_eq!(snapshots.len(), 3);
    assert!(snapshots[0].payload.get("continuation_reset").is_none());
    assert_eq!(snapshots[1].payload["continuation_reset"], json!(true));
    assert_eq!(snapshots[2].payload["continuation_reset"], json!(true));
    assert_eq!(
        f.runtime.replay(f.session).await.unwrap()["replayable"],
        true
    );
}

#[tokio::test]
async fn responses_replay_preserves_rejected_snapshots_and_repaired_prefixes() {
    let mut f = fixture_with_effort(
        vec![
            continuation_reply("same", false, "ONE"),
            continuation_reply("same", false, "TWO"),
            continuation_reply("third", false, "THREE"),
            continuation_reply("fourth", false, "FOUR"),
        ],
        RuntimeSettings {
            compaction: crate::compaction::CompactionSettings {
                enabled: false,
                ..Default::default()
            },
            ..Default::default()
        },
        Some("medium"),
    )
    .await;
    for input in ["first", "second"] {
        submit(&f, input).await;
        done(&f).await;
    }
    reopen_continuation_fixture(&mut f).await;
    for input in ["continue", "again"] {
        submit(&f, input).await;
        done(&f).await;
    }
    let mut events = history(&f);
    assert_eq!(model_responses(&events).len(), 4);
    // Recreate the second carrier as stored before the cross-turn fix. The
    // third and fourth request digests must still bind the repaired prefix.
    let second = events
        .iter_mut()
        .filter(|e| e.kind == "model.response")
        .nth(1)
        .unwrap();
    let mut message = message_from(&f.runtime.store.lock().unwrap(), second).unwrap();
    let output = &mut message["provider_continuation"]["output"];
    assert!(output[0].get("id").is_none() && output[1].get("id").is_none());
    output[0]["id"] = json!("rs_same");
    output[1]["id"] = json!("msg_same");
    second
        .payload
        .as_object_mut()
        .unwrap()
        .remove("message_asset");
    second.payload["message"] = message;
    let read = |reference: &AssetRef| f.runtime.store.lock().unwrap().read_asset(reference);
    assert_eq!(
        replay_events(f.session, &events, &read).unwrap()["replayable"],
        true
    );

    // An old failed third request already had both duplicate IDs frozen.
    // Reconstruct exactly those bytes from the original history.
    let mut snapshot = events
        .iter()
        .filter(|e| e.kind == "request.snapshot" && e.payload["purpose"] == "main")
        .nth(2)
        .unwrap()
        .clone();
    let mut legacy = f.mock.requests.lock().unwrap()[2].clone();
    assert_eq!(legacy["input"][4]["encrypted_content"], "TWO");
    legacy["input"][4]["id"] = json!("rs_same");
    legacy["input"][5]["id"] = json!("msg_same");
    let bytes = encode(&legacy).unwrap();
    let asset = f.runtime.store.lock().unwrap().put_asset(&bytes).unwrap();
    snapshot.payload["request_body_asset"] = json!(asset);
    snapshot.payload["request_sha256"] = json!(digest(&bytes));
    let rebuilt = project_snapshot(&read, &snapshot, &events).unwrap();
    assert_eq!(encode(&rebuilt).unwrap(), bytes);
    snapshot
        .payload
        .as_object_mut()
        .unwrap()
        .remove("request_body_asset");
    assert_eq!(project_snapshot(&read, &snapshot, &events).unwrap(), legacy);
    snapshot.payload["request_sha256"] = json!("unrelated digest");
    assert_ne!(project_snapshot(&read, &snapshot, &events).unwrap(), legacy);
    assert_eq!(f.mock.requests.lock().unwrap().len(), 4);
}

#[tokio::test]
async fn responses_projection_keeps_legacy_parallel_tool_calls_flag() {
    let settings = RuntimeSettings {
        compaction: crate::compaction::CompactionSettings {
            enabled: false,
            ..Default::default()
        },
        ..Default::default()
    };
    let f = fixture(vec![text_reply("done")], settings).await;
    submit(&f, "projection compatibility").await;
    done(&f).await;
    let events = history(&f);
    let snapshot = events
        .iter()
        .find(|e| e.kind == "request.snapshot" && e.payload["purpose"] == "main")
        .unwrap();
    let read = |reference: &AssetRef| f.runtime.store.lock().unwrap().read_asset(reference);
    let reference: AssetRef =
        serde_json::from_value(snapshot.payload["request_body_asset"].clone()).unwrap();
    let mut legacy: Value = serde_json::from_slice(&read(&reference).unwrap()).unwrap();
    assert_eq!(legacy["parallel_tool_calls"], json!(false));
    legacy["parallel_tool_calls"] = json!(true);
    let bytes = encode(&legacy).unwrap();
    let asset = f.runtime.store.lock().unwrap().put_asset(&bytes).unwrap();
    let mut forged = snapshot.clone();
    forged.payload["request_body_asset"] = serde_json::to_value(asset).unwrap();
    forged.payload["request_sha256"] = json!(digest(&bytes));
    assert_eq!(
        project_snapshot(&read, &forged, &events).unwrap(),
        legacy,
        "projection must preserve the stored parallel flag without trusting the rest of the body"
    );
}

fn file_read_batch(base: usize, n: usize, thinking: bool) -> Vec<u8> {
    let mut output = Vec::new();
    if thinking {
        output.push(reasoning_output(&format!("g{base}"), "OPAQUE_TEST"));
    }
    for j in base..base + n {
        let args = json!({"description":"Inspect source","path":format!("s{j}.txt")});
        output.push(json!({
            "type":"function_call","id":format!("fc_{j}"),"call_id":format!("call_{j}"),
            "name":"file_read","arguments":args.to_string(),"status":"completed"
        }));
    }
    let mut events: Vec<_> = output
        .iter()
        .enumerate()
        .map(|(i, item)| json!({"type":"response.output_item.done","output_index":i,"item":item}))
        .collect();
    events.push(json!({"type":"response.completed","response":{
        "id":format!("resp_{base}"),"status":"completed","output":output,"usage":usage()
    }}));
    sse(&events)
}

#[tokio::test]
async fn responses_compacts_large_parallel_group_before_main_limit() {
    // The first indivisible batch alone is larger than the canonical L2 limit.
    // After the fourth tail result the calibrated pressure exceeds 871,744.
    let batch = |base, n, tokens| with_input_tokens(file_read_batch(base, n, true), tokens);
    let summary = json!({"goal":"Audit example","constraints":[],"completed":[],"open":[],"risks":[],"next":[]});
    let f = fixture_with_effort(
        vec![
            batch(0, 18, 12),
            batch(18, 1, 320_000),
            batch(19, 1, 338_000),
            batch(20, 1, 356_000),
            batch(21, 1, 854_588),
            text_reply(&summary.to_string()),
            continuation_reply("end", false, "FINISHED"),
        ],
        RuntimeSettings::default(),
        Some("high"),
    )
    .await;
    million_token_model(&f, "high");
    let mut catalog = f.runtime.registry().catalog().clone();
    let model = catalog
        .providers
        .get_mut("legacy")
        .unwrap()
        .models
        .get_mut("default")
        .unwrap();
    model.max_output_tokens = 128000;
    model.output_tokens = Some(128000);
    *f.runtime.registry.write().unwrap() = Arc::new(
        crate::runtime::ProviderRegistry::with_test_lookup(
            catalog,
            Arc::new(|_| Some("mock".into())),
        )
        .unwrap(),
    );
    for j in 0..22 {
        std::fs::write(
            f.workspace.join(format!("s{j}.txt")),
            "a".repeat(if j >= 18 { 63500 } else { 61000 }),
        )
        .unwrap();
    }
    submit(&f, "read").await;
    done_within(&f, Duration::from_secs(45)).await;
    let events = history(&f);
    assert_eq!(
        events.iter().filter(|e| e.kind == "tool.result").count(),
        22
    );
    assert_eq!(
        events
            .iter()
            .rev()
            .find(|e| e.kind == "run.finished")
            .unwrap()
            .payload["status"],
        "completed"
    );
    assert_eq!(
        events
            .iter()
            .filter(|e| e.kind == "context.summary")
            .count(),
        1
    );
    let bodies = f.mock.requests.lock().unwrap().clone();
    let summary = bodies[bodies.len() - 2].to_string();
    assert!(summary.contains("Harness L2 summary input"));
    assert!(summary.contains("Harness summary preview"));
    assert_eq!(bodies[bodies.len() - 2]["max_output_tokens"], 32768);
    assert_eq!(bodies.last().unwrap()["max_output_tokens"], 128000);
    assert!(!summary.contains("OPAQUE_TEST"));
    let msgs = bodies.last().unwrap().to_string();
    assert!(msgs.contains("Audit example"));
    assert_eq!(msgs.matches("function_call_output").count(), 4);
    assert_eq!(
        f.runtime.replay(f.session).await.unwrap()["replayable"],
        true
    );
}

#[tokio::test]
async fn responses_reuses_preview_prefix_after_enabling_thinking() {
    let mut replies: Vec<_> = (0..9).map(|i| file_read_batch(i * 6, 6, false)).collect();
    replies.extend([
        text_reply("answer"),
        text_reply("OK"),
        text_reply("OK"),
        text_reply("OK"),
        continuation_reply("new", true, "SENTINEL"),
        continuation_reply("end", false, "FINISHED"),
    ]);
    let f = fixture(replies, RuntimeSettings::default()).await;
    let mut catalog = f.runtime.registry().catalog().clone();
    let provider = catalog.providers.get_mut("legacy").unwrap();
    let model = provider.models.get_mut("default").unwrap();
    model.context_window = 1000000;
    model.legacy_context = false;
    model.context_window_source = crate::providers::catalog::ContextWindowSource::Declared;
    model.max_output_tokens = 128000;
    model.output_tokens = Some(128000);
    let mut on = model.clone();
    on.thinking = true;
    on.thinking_levels = vec!["high".into(), "none".into()];
    on.default_thinking_level = Some("high".into());
    on.wire_model = "thinking".into();
    provider.models.insert("thinking".into(), on);
    f.runtime.install_catalog(
        Arc::new(
            ProviderRegistry::with_test_lookup(catalog, Arc::new(|_| Some("mock".into()))).unwrap(),
        ),
        CatalogSource::Config,
    );
    for j in 0..54 {
        std::fs::write(f.workspace.join(format!("s{j}.txt")), "a".repeat(60000)).unwrap();
    }
    std::fs::write(f.workspace.join("source.txt"), "tiny").unwrap();
    for text in ["look at files", "hello", "check", "OK"] {
        submit(&f, text).await;
        done_within(&f, Duration::from_secs(90)).await;
        let events = history(&f);
        assert_eq!(
            events
                .iter()
                .rev()
                .find(|e| e.kind == "run.finished")
                .unwrap()
                .payload["status"],
            "completed"
        );
    }
    f.runtime
        .select_model(
            f.session,
            Uuid::new_v4(),
            ModelSelection {
                provider_id: "legacy".into(),
                model_id: "thinking".into(),
            },
        )
        .await
        .unwrap();
    submit(&f, "read again").await;
    done_within(&f, Duration::from_secs(90)).await;
    let events = history(&f);
    assert_eq!(
        events.iter().filter(|e| e.kind == "tool.result").count(),
        55
    );
    assert_eq!(
        events
            .iter()
            .rev()
            .find(|e| e.kind == "run.finished")
            .unwrap()
            .payload["status"],
        "completed"
    );
    let bodies = f.mock.requests.lock().unwrap().clone();
    let last = bodies.last().unwrap().to_string();
    assert!(last.contains("SENTINEL"));
    assert!(last.contains("Harness-truncated tool result"));
    assert!(
        !bodies
            .iter()
            .any(|b| b.to_string().contains("Harness L2 summary input"))
    );
    assert_eq!(
        f.runtime.replay(f.session).await.unwrap()["replayable"],
        true
    );
}
