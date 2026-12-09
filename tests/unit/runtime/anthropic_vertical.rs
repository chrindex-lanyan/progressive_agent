use super::*;
use crate::providers::chat::Profile;
use axum::{Json, Router, extract::State, response::IntoResponse, routing::post};
use std::collections::VecDeque;

#[derive(Clone)]
struct Mock {
    replies: Arc<Mutex<VecDeque<Vec<u8>>>>,
    requests: Arc<Mutex<Vec<Value>>>,
    headers: Arc<Mutex<Vec<axum::http::HeaderMap>>>,
    delay: Arc<Mutex<Option<Duration>>>,
    fail_request: Arc<std::sync::atomic::AtomicUsize>,
}

async fn mock_messages(
    State(mock): State<Mock>,
    headers: axum::http::HeaderMap,
    Json(body): Json<Value>,
) -> axum::response::Response {
    let number = {
        let mut requests = mock.requests.lock().unwrap();
        requests.push(body);
        requests.len()
    };
    mock.headers.lock().unwrap().push(headers);
    if mock
        .fail_request
        .compare_exchange(number, 0, Ordering::SeqCst, Ordering::SeqCst)
        .is_ok()
    {
        return axum::http::StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    let delay = *mock.delay.lock().unwrap();
    if let Some(delay) = delay {
        tokio::time::sleep(delay).await;
    }
    let frame = mock
        .replies
        .lock()
        .unwrap()
        .pop_front()
        .unwrap_or_else(|| text_reply("scripted fallback"));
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
    fixture_with_thinking(replies, settings, false).await
}

async fn fixture_with_thinking(
    replies: Vec<Vec<u8>>,
    settings: RuntimeSettings,
    thinking: bool,
) -> Fixture {
    fixture_with_images(replies, settings, thinking, false).await
}

async fn fixture_with_images(
    replies: Vec<Vec<u8>>,
    settings: RuntimeSettings,
    thinking: bool,
    vision_enabled: bool,
) -> Fixture {
    fixture_with_modes(replies, settings, thinking, vision_enabled, false).await
}

async fn fixture_with_modes(
    replies: Vec<Vec<u8>>,
    settings: RuntimeSettings,
    thinking: bool,
    vision_enabled: bool,
    anthropic_allow_empty_signature: bool,
) -> Fixture {
    let mock = Mock {
        replies: Arc::new(Mutex::new(replies.into())),
        requests: Arc::new(Mutex::new(Vec::new())),
        headers: Arc::new(Mutex::new(Vec::new())),
        delay: Arc::new(Mutex::new(None)),
        fail_request: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let app = Router::new()
        .route("/v1/messages", post(mock_messages))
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
            .create_session(Uuid::new_v4(), "anthropic messages vertical")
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
        profile: Profile::AnthropicMessages,
        vision_enabled,
        anthropic_allow_empty_signature,
        base_url: format!("http://{address}/v1"),
        model: "claude-wire".into(),
        max_output_tokens: 64,
        anthropic_thinking: thinking
            .then_some(crate::providers::chat::AnthropicThinking::Adaptive {}),
        reasoning_effort: thinking.then(|| "high".into()),
        connect_timeout_ms: 1000,
        idle_timeout_ms: 2000,
        total_timeout_ms: 5000,
        ..ProviderConfig::default()
    };
    let client =
        Arc::new(ChatClient::new(config.clone(), "loopback-anthropic-only".into()).unwrap());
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

fn sse(events: &[(&str, Value)]) -> Vec<u8> {
    let mut text = String::new();
    for (name, value) in events {
        text.push_str(&format!("event: {name}\ndata: {value}\n\n"));
    }
    text.into_bytes()
}

fn usage_start() -> Value {
    json!({
        "input_tokens": 10,
        "cache_read_input_tokens": 4,
        "cache_creation_input_tokens": 2,
        "output_tokens": 1,
    })
}

fn usage_delta() -> Value {
    json!({ "output_tokens": 3 })
}

fn text_reply(text: &str) -> Vec<u8> {
    sse(&[
        (
            "message_start",
            json!({ "type": "message_start", "message": {
                "id": "msg_vertical", "type": "message", "role": "assistant",
                "content": [], "model": "claude-wire", "usage": usage_start()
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
                "usage": usage_delta() }),
        ),
        ("message_stop", json!({ "type": "message_stop" })),
    ])
}

fn tool_reply(call_id: &str, name: &str, arguments: &str) -> Vec<u8> {
    let arguments = if let Ok(Value::Object(mut fields)) = serde_json::from_str(arguments) {
        fields
            .entry("description")
            .or_insert(json!("Check test input"));
        Value::Object(fields).to_string()
    } else {
        arguments.to_owned()
    };
    let middle = arguments.len() / 2;
    let (first, second) = arguments.split_at(middle);
    sse(&[
        (
            "message_start",
            json!({ "type": "message_start", "message": {
                "id": "msg_tool_vertical", "type": "message", "role": "assistant",
                "content": [], "model": "claude-wire", "usage": usage_start()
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
                "delta": { "type": "input_json_delta", "partial_json": first } }),
        ),
        (
            "content_block_delta",
            json!({ "type": "content_block_delta", "index": 0,
                "delta": { "type": "input_json_delta", "partial_json": second } }),
        ),
        (
            "content_block_stop",
            json!({ "type": "content_block_stop", "index": 0 }),
        ),
        (
            "message_delta",
            json!({ "type": "message_delta",
                "delta": { "stop_reason": "tool_use", "stop_sequence": null },
                "usage": usage_delta() }),
        ),
        ("message_stop", json!({ "type": "message_stop" })),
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

fn header_value(headers: &axum::http::HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
}

const UNSIGNED_TOOL_ID: &str = "toolu_vertical_1";
const UNSIGNED_TOOL_ARGS: &str = r#"{"description":"Check test input","path":"source.txt"}"#;
const UNSOLICITED_THINKING: &str = "private unsigned thinking fixture";
const VISIBLE_SIGNED_THINKING: &str = "provider supplied signed thinking fixture";

fn unsigned_tool_reply() -> Vec<u8> {
    reply_with_thinking(
        tool_reply(UNSIGNED_TOOL_ID, "file_read", UNSIGNED_TOOL_ARGS),
        None,
        None,
    )
}

fn signed_reply(frame: Vec<u8>, signature: &str) -> Vec<u8> {
    let summary = (signature == "OPAQUE_TWO").then_some(VISIBLE_SIGNED_THINKING);
    reply_with_thinking(frame, Some(signature), summary)
}

fn reply_with_thinking(frame: Vec<u8>, signature: Option<&str>, summary: Option<&str>) -> Vec<u8> {
    let mut original: Vec<Value> = std::str::from_utf8(&frame)
        .unwrap()
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let mut thinking = json!({"type":"thinking","thinking":""});
    if signature.is_some() {
        thinking["signature"] = json!("");
    }
    let mut events = vec![
        original.remove(0),
        json!({"type":"content_block_start","index":0,"content_block":thinking}),
    ];
    let offset = if signature.is_some() {
        events.push(json!({"type":"content_block_start","index":1,"content_block":{"type":"redacted_thinking","data":"OPAQUE_REDACTED"}}));
        events.push(json!({"type":"content_block_stop","index":1}));
        2
    } else {
        1
    };
    for mut value in original {
        if value["type"] == "message_delta" {
            // A compatible stream may finish its first block after later blocks.
            if let Some(summary) = summary {
                events.push(json!({"type":"content_block_delta","index":0,
                    "delta":{"type":"thinking_delta","thinking":summary}}));
            }
            let delta = match signature {
                Some(signature) => json!({"type":"signature_delta","signature":signature}),
                None => json!({"type":"thinking_delta","thinking":UNSOLICITED_THINKING}),
            };
            events.push(json!({"type":"content_block_delta","index":0,"delta":delta}));
            events.push(json!({"type":"content_block_stop","index":0}));
        }
        if let Some(index) = value["index"].as_u64() {
            value["index"] = json!(index + offset);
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

async fn reopen_thinking_fixture(f: &mut Fixture) {
    f.runtime.shutdown();
    done(f).await;
    assert_eq!(f.runtime.leaders.load(Ordering::SeqCst), 0);
    let store = f.runtime.store.clone();
    let data = f._temp.path().join("data");
    let scratch = f._temp.path().join("thinking-reopen-scratch");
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

async fn save_thinking_progress(f: &Fixture, enabled: bool, text: &str) {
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

fn verify_thinking_bundle(f: &Fixture) {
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
async fn image_input_anthropic_signed_tools_retry_progress_reopen_preserve_original() {
    let mut f = fixture_with_images(
        vec![
            signed_reply(
                tool_reply("image_read", "file_read", r#"{"path":"source.txt"}"#),
                "IMAGE_SIGNATURE_ONE",
            ),
            signed_reply(text_reply("first done"), "IMAGE_SIGNATURE_TWO"),
            signed_reply(text_reply("after reopen"), "IMAGE_SIGNATURE_THREE"),
        ],
        RuntimeSettings {
            context_budget_tokens: Some(1_048_576),
            ..Default::default()
        },
        true,
        true,
    )
    .await;
    let bytes = crate::images::tests::jpeg_bytes();
    std::fs::write(f.workspace.join("original.jpg"), &bytes).unwrap();
    std::fs::write(f.workspace.join("source.txt"), "tool source").unwrap();
    f.mock.fail_request.store(2, Ordering::SeqCst);
    save_thinking_progress(&f, true, "IMAGE_PROGRESS").await;
    f.runtime.activate();
    f.runtime
        .submit_with_images(
            f.session,
            Uuid::new_v4(),
            "describe original".into(),
            vec![crate::images::ImageSource {
                path: "original.jpg".into(),
            }],
        )
        .await
        .unwrap();
    done(&f).await;
    let requests = f.mock.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[1], requests[2]);
    let image = requests[0]["messages"][0]["content"][1].clone();
    assert_eq!(image["type"], "image");
    assert_eq!(image["source"]["media_type"], "image/jpeg");
    assert_eq!(requests[1]["messages"][0]["content"][1], image);
    assert!(requests[1].to_string().contains("IMAGE_SIGNATURE_ONE"));
    std::fs::remove_file(f.workspace.join("original.jpg")).unwrap();
    reopen_thinking_fixture(&mut f).await;
    save_thinking_progress(&f, false, "IMAGE_PROGRESS").await;
    submit(&f, "continue after restart").await;
    done(&f).await;
    assert_eq!(f.mock.requests.lock().unwrap().len(), 4);
    assert_eq!(
        f.mock.requests.lock().unwrap()[3]["messages"][0]["content"][1],
        image
    );
    super::tests::image_tests::assert_image_evidence(&f.runtime, f.session, &bytes).await;
}

#[tokio::test]
async fn anthropic_transcript_flags_only_visible_utf8_clipping() {
    let thinking = format!("thinking start {}!", "界".repeat(35_000));
    let body = format!("!{} body end", "字".repeat(35_000));
    let f = fixture_with_thinking(
        vec![
            reply_with_thinking(
                text_reply("short body"),
                Some("OPAQUE_LONG"),
                Some(&thinking),
            ),
            signed_reply(text_reply(&body), "OPAQUE_BODY"),
        ],
        RuntimeSettings {
            context_budget_tokens: Some(1_048_576),
            ..Default::default()
        },
        true,
    )
    .await;
    submit(&f, "long thinking").await;
    done(&f).await;
    submit(&f, "long body").await;
    done(&f).await;

    for operator in [false, true] {
        let page = f
            .runtime
            .transcript_after(f.session, 0, 128, operator)
            .await
            .unwrap();
        let mut responses = page["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|row| row["type"] == "model.response");
        let thinking_row = responses.next().unwrap();
        assert_eq!(thinking_row["message"]["content"], "short body");
        assert_eq!(thinking_row["truncated"], operator);
        let thinking_id = serde_json::from_value(thinking_row["event_id"].clone()).unwrap();
        let expanded = f
            .runtime
            .transcript_preview(
                f.session,
                thinking_id,
                TranscriptPreviewSection::Thinking,
                TranscriptPreviewCursor::Default,
                operator,
            )
            .await;
        if operator {
            assert_eq!(thinking_row["thinking_truncated"], true);
            let mut start = thinking.len() - crate::runtime::TRANSCRIPT_PREVIEW_BYTES;
            while !thinking.is_char_boundary(start) {
                start += 1;
            }
            assert_eq!(
                expanded.unwrap(),
                json!({"content": &thinking[start..],
                "start_byte": start, "end_byte": thinking.len(), "total_bytes": thinking.len()})
            );
            assert_eq!(
                f.runtime
                    .transcript_preview(
                        f.session,
                        thinking_id,
                        TranscriptPreviewSection::Thinking,
                        TranscriptPreviewCursor::Before(start),
                        operator
                    )
                    .await
                    .unwrap(),
                json!({"content": &thinking[..start], "start_byte": 0,
                "end_byte": start, "total_bytes": thinking.len()})
            );
            let mut display_start = thinking.len() - crate::runtime::TRANSCRIPT_DISPLAY_BYTES;
            while !thinking.is_char_boundary(display_start) {
                display_start += 1;
            }
            assert_eq!(
                thinking_row["message"]["reasoning_content"],
                &thinking[display_start..]
            );
        } else {
            assert!(thinking_row["message"].get("reasoning_content").is_none());
            assert!(thinking_row.get("thinking_truncated").is_none());
            assert_eq!(expanded.unwrap_err().code, crate::wire::NOT_FOUND);
        }
        let body_row = responses.next().unwrap();
        assert_eq!(body_row["truncated"], true);
        assert_eq!(body_row["body_truncated"], true);
        let mut display_end = crate::runtime::TRANSCRIPT_DISPLAY_BYTES;
        while !body.is_char_boundary(display_end) {
            display_end -= 1;
        }
        assert_eq!(body_row["message"]["content"], &body[..display_end]);
        let body_id = serde_json::from_value(body_row["event_id"].clone()).unwrap();
        assert_eq!(
            f.runtime
                .transcript_preview(
                    f.session,
                    body_id,
                    TranscriptPreviewSection::Body,
                    TranscriptPreviewCursor::Default,
                    operator
                )
                .await
                .unwrap(),
            {
                let mut end = crate::runtime::TRANSCRIPT_PREVIEW_BYTES;
                while !body.is_char_boundary(end) {
                    end -= 1;
                }
                json!({"content": &body[..end], "start_byte": 0, "end_byte": end, "total_bytes": body.len()})
            }
        );
        assert!(responses.next().is_none());
        let encoded = page.to_string();
        assert!(!encoded.contains("OPAQUE_") && !encoded.contains("provider_continuation"));
    }
}

#[tokio::test]
async fn anthropic_thinking_tool_retry_progress_reopen_new_user_and_final_source_replay() {
    let mut f = fixture_with_thinking(
        vec![
            signed_reply(
                tool_reply("signed_read", "file_read", r#"{"path":"source.txt"}"#),
                "OPAQUE_ONE",
            ),
            signed_reply(text_reply("first done"), "OPAQUE_TWO"),
            signed_reply(text_reply("second done"), "OPAQUE_THREE"),
            signed_reply(text_reply("third done"), "OPAQUE_FOUR"),
        ],
        RuntimeSettings {
            context_budget_tokens: Some(1_048_576),
            ..Default::default()
        },
        true,
    )
    .await;
    f.mock.fail_request.store(2, Ordering::SeqCst);
    std::fs::write(f.workspace.join("source.txt"), "source content").unwrap();
    std::fs::write(f.workspace.join("AGENTS.md"), "Keep fixed instructions.\n").unwrap();
    let mut notifications = f.runtime.events.subscribe();
    save_thinking_progress(&f, true, "INITIAL_PROGRESS").await;
    submit(&f, "read source").await;
    done(&f).await;
    assert_eq!(f.mock.requests.lock().unwrap().len(), 3);
    let events = history(&f);
    assert_eq!(model_responses(&events).len(), 2);
    assert_eq!(
        events
            .iter()
            .filter(|event| event.kind == "tool.started")
            .count(),
        1
    );
    let requests = f.mock.requests.lock().unwrap().clone();
    assert_eq!(requests[1], requests[2]);
    assert_eq!(
        requests[1]["messages"][1]["content"][0],
        json!({"type":"thinking","thinking":"","signature":"OPAQUE_ONE"})
    );
    assert_eq!(
        requests[1]["messages"][1]["content"][1],
        json!({"type":"redacted_thinking","data":"OPAQUE_REDACTED"})
    );
    assert_eq!(
        requests[1]["messages"][2]["content"][0]["type"],
        "tool_result"
    );
    assert!(
        !requests[0]["system"]
            .as_str()
            .unwrap()
            .contains("Frozen step clock")
    );
    let transcript = f.runtime.transcript(f.session, 0, 128).await.unwrap();
    let live_history = f
        .runtime
        .transcript_after(f.session, 0, 128, true)
        .await
        .unwrap();
    for (page, operator) in [(&transcript, false), (&live_history, true)] {
        let row = page["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["message"]["content"] == "first done")
            .unwrap();
        assert_eq!(row["truncated"], false);
        assert_eq!(
            row["message"]["reasoning_content"].as_str(),
            operator.then_some(VISIBLE_SIGNED_THINKING)
        );
        let encoded = page.to_string();
        assert!(!encoded.contains("OPAQUE_") && !encoded.contains("provider_continuation"));
    }
    while let Ok(notification) = notifications.try_recv() {
        assert!(!notification.to_string().contains("OPAQUE_"));
    }
    save_thinking_progress(&f, true, "REVISED_PROGRESS").await;
    reopen_thinking_fixture(&mut f).await;
    let reopened_history = f
        .runtime
        .transcript_older(f.session, None, 128, true)
        .await
        .unwrap()
        .to_string();
    assert!(reopened_history.contains(VISIBLE_SIGNED_THINKING));
    assert!(
        !reopened_history.contains("OPAQUE_")
            && !reopened_history.contains("provider_continuation")
    );
    assert_eq!(f.mock.requests.lock().unwrap().len(), 3);
    submit(&f, "continue after restart").await;
    done(&f).await;
    save_thinking_progress(&f, false, "DISABLED_DOCUMENT").await;
    submit(&f, "continue without active progress").await;
    done(&f).await;
    let requests = f.mock.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 5);
    for (previous, next) in [(&requests[1], &requests[3]), (&requests[3], &requests[4])] {
        assert_eq!(previous["system"], next["system"]);
        assert_eq!(previous["tools"], next["tools"]);
        let prefix = previous["messages"].as_array().unwrap();
        assert_eq!(
            &next["messages"].as_array().unwrap()[..prefix.len()],
            prefix.as_slice()
        );
    }
    assert!(requests[3].to_string().contains("REVISED_PROGRESS"));
    assert!(!requests[4].to_string().contains("DISABLED_DOCUMENT"));
    assert!(
        !history(&f)
            .iter()
            .any(|event| event.kind == crate::context::CLOCK_NOTICE_EVENT)
    );
    let replay = f.runtime.replay(f.session).await.unwrap();
    assert_eq!(replay["replayable"], true);
    assert_eq!(replay["network_called"], false);
    assert_eq!(replay["requests"].as_array().unwrap().len(), 4);
    verify_thinking_bundle(&f);
    let store = f.runtime.store.lock().unwrap();
    let events = all_events(&store, f.session).unwrap();
    let last = events
        .iter()
        .rposition(|event| event.kind == "model.response")
        .unwrap();
    let original = message_from(&store, &events[last]).unwrap();
    assert_eq!(events[last].payload["metadata"]["profile_version"], 2);
    let mut warned = events.clone();
    warned[last].payload["metadata"]["responses_reasoning_compat"] =
        json!("missing_encrypted_content");
    let read = |reference: &AssetRef| store.read_asset(reference);
    let replay_error = replay_events(f.session, &warned, &read).unwrap_err();
    let observation_error =
        crate::projection::validate_observed_response_compat_warning(&read, &warned[last])
            .unwrap_err();
    for error in [replay_error, observation_error] {
        assert_eq!(
            error.message,
            "invalid durable provider continuation contract"
        );
    }
    for variant in 0..9 {
        let mut changed = events.clone();
        changed[last]
            .payload
            .as_object_mut()
            .unwrap()
            .remove("message_asset");
        changed[last].payload["message"] = original.clone();
        let message = &mut changed[last].payload["message"];
        match variant {
            0 => {
                message["provider_continuation"]
                    .as_object_mut()
                    .unwrap()
                    .remove("request_sha256");
            }
            1 => {
                message["provider_continuation"]
                    .as_object_mut()
                    .unwrap()
                    .remove("progress");
            }
            2 => message["provider_continuation"]["progress"]["item"]["text"] = json!("forged"),
            3 => message["provider_continuation"]["content"][0]["signature"] = json!(""),
            4 => message["provider_continuation"]["reasoning_effort"] = json!("low"),
            5 => message["provider_continuation"]["message_count"] = json!(1),
            6 => message["content"] = json!("forged visible answer"),
            _ => {
                message
                    .as_object_mut()
                    .unwrap()
                    .remove("provider_continuation");
            }
        }
        if variant == 8 {
            changed[last].payload["metadata"]["profile_version"] = json!(1);
        }
        assert!(
            replay_events(f.session, &changed, &|reference| store
                .read_asset(reference))
            .is_err(),
            "variant {variant}"
        );
    }
    assert_eq!(f.mock.requests.lock().unwrap().len(), 5);
}

#[tokio::test]
async fn anthropic_thinking_failure_and_progress_reminders_keep_tool_result_order_after_restart() {
    let mut f = fixture_with_thinking(
        vec![
            signed_reply(
                tool_reply("missing", "file_read", r#"{"path":"missing.txt"}"#),
                "OPAQUE_FAILURE",
            ),
            signed_reply(text_reply("failure observed"), "OPAQUE_OBSERVED"),
            signed_reply(text_reply("restart observed"), "OPAQUE_RESTART"),
        ],
        RuntimeSettings {
            context_budget_tokens: Some(1_048_576),
            tool_failure_help_threshold: 1,
            ..Default::default()
        },
        true,
    )
    .await;
    save_thinking_progress(&f, true, "Check failures").await;
    f.mock.fail_request.store(2, Ordering::SeqCst);
    submit(&f, "read missing file").await;
    done(&f).await;
    assert_eq!(
        crate::failure_reminder::state(&history(&f)).unwrap(),
        (1, 1)
    );
    let requests = f.mock.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[1], requests[2]);
    let content = requests[1]["messages"][2]["content"].as_array().unwrap();
    assert_eq!(content[0]["type"], "tool_result");
    assert!(
        content[1]["text"]
            .as_str()
            .unwrap()
            .contains(crate::progress::CONTINUATION_PREFIX)
    );
    assert!(
        content[2]["text"]
            .as_str()
            .unwrap()
            .contains("Consecutive tool-layer failures: 1")
    );
    reopen_thinking_fixture(&mut f).await;
    submit(&f, "continue after failure").await;
    done(&f).await;
    assert_eq!(
        crate::failure_reminder::state(&history(&f)).unwrap(),
        (1, 1)
    );
    let requests = f.mock.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 4);
    assert_eq!(
        &requests[3]["messages"].as_array().unwrap()[..3],
        requests[1]["messages"].as_array().unwrap().as_slice()
    );
    assert_eq!(
        f.runtime.replay(f.session).await.unwrap()["replayable"],
        true
    );
    verify_thinking_bundle(&f);
}

#[tokio::test]
async fn anthropic_thinking_not_sent_reopens_and_waits_for_explicit_resume() {
    let mut f = fixture_with_thinking(
        vec![
            signed_reply(text_reply("anchor"), "OPAQUE_ANCHOR"),
            signed_reply(text_reply("resumed"), "OPAQUE_RESUMED"),
        ],
        RuntimeSettings {
            context_budget_tokens: Some(1_048_576),
            ..Default::default()
        },
        true,
    )
    .await;
    submit(&f, "first").await;
    done(&f).await;
    let gate = Arc::new(ModelAdmissionGate {
        entered: Notify::new(),
        release: Notify::new(),
    });
    *f.runtime.model_admission_gate.lock().unwrap() = Some(gate.clone());
    submit(&f, "stop before send").await;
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
    reopen_thinking_fixture(&mut f).await;
    submit(&f, "queue after restart").await;
    done(&f).await;
    assert_eq!(f.mock.requests.lock().unwrap().len(), 1);
    f.runtime.resume(f.session, false).await.unwrap();
    done(&f).await;
    let requests = f.mock.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        requests[1]["messages"][1]["content"][0]["signature"],
        "OPAQUE_ANCHOR"
    );
    assert_eq!(
        f.runtime.replay(f.session).await.unwrap()["replayable"],
        true
    );
    verify_thinking_bundle(&f);
}

#[tokio::test]
async fn anthropic_thinking_progress_failure_periodic_and_self_stop_reminders_compose() {
    let f=fixture_with_thinking(vec![
        signed_reply(tool_reply("combined_failure","file_read",r#"{"path":"missing.txt"}"#),"OPAQUE_FAILURE"),
        signed_reply(text_reply("first done"),"OPAQUE_FIRST"),
        signed_reply(tool_reply("combined_plan","task_plan_set",r#"{"expected_revision":1,"items":[{"title":"finish after failure","status":"done"}]}"#),"OPAQUE_PLAN"),
        signed_reply(text_reply("finished"),"OPAQUE_FINAL"),
    ],RuntimeSettings{max_steps:4,context_budget_tokens:Some(1_048_576),tool_failure_help_threshold:1,..Default::default()},true).await;
    let session = f.session;
    f.runtime
        .db(move |store| {
            store.set_plan(
                session,
                None,
                &[crate::plan::PlanItemInput {
                    id: None,
                    title: "finish after failure".into(),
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
            store.set_plan_last_reminded_for_test(session, Some(&old))?;
            Ok(())
        })
        .await
        .unwrap();
    save_thinking_progress(&f, true, "Review failures and finish the plan").await;
    submit(&f, "start combined reminders").await;
    done(&f).await;
    let requests = f.mock.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 4);
    for pair in requests.windows(2) {
        assert_eq!(pair[0]["system"], pair[1]["system"]);
        let prefix = pair[0]["messages"].as_array().unwrap();
        assert_eq!(
            &pair[1]["messages"].as_array().unwrap()[..prefix.len()],
            prefix.as_slice()
        );
    }
    let events = history(&f);
    assert!(events.iter().any(|event| event.kind == "request.snapshot"
        && event.payload["reminder"]["rule_id"] == "tasknode.self_stop"));
    assert!(
        events
            .iter()
            .any(|event| event.kind == "injection.delivered")
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| event.kind == "request.snapshot"
                && event.payload.get("tool_failure_reminder").is_some())
            .count(),
        1
    );
    assert_eq!(crate::failure_reminder::state(&events).unwrap(), (0, 0));
    {
        let store = f.runtime.store.lock().unwrap();
        let runs = store.list_runs(f.session).unwrap();
        assert_eq!(runs.len(), 2);
        assert!(runs.iter().all(|run| run.status == "completed"));
        assert_eq!(store.plan(f.session).unwrap().items[0].status, "done");
    }
    assert_eq!(
        f.runtime.replay(f.session).await.unwrap()["replayable"],
        true
    );
    verify_thinking_bundle(&f);
}

#[tokio::test]
async fn anthropic_thinking_missing_signature_never_retries_or_dispatches_a_tool() {
    let f = fixture_with_thinking(
        vec![unsigned_tool_reply()],
        RuntimeSettings {
            context_budget_tokens: Some(1_048_576),
            model_retry_limit: 2,
            ..Default::default()
        },
        true,
    )
    .await;
    submit(&f, "read").await;
    done(&f).await;
    let events = history(&f);
    let requests = f.mock.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 1, "never retry or resend in text mode");
    assert_eq!(requests[0]["thinking"], json!({"type":"adaptive"}));
    assert_eq!(requests[0]["output_config"]["effort"], "high");
    assert!(!events.iter().any(|event| matches!(
        event.kind.as_str(),
        "model.response" | "tool.started" | "tool.result" | "approval.requested"
    )));
    let failure = events
        .iter()
        .find(|event| event.kind == "model.failed")
        .unwrap();
    assert_eq!(failure.payload["kind"], "protocol");
    assert_eq!(
        failure.payload["code"],
        "continuation_thinking_signature_missing"
    );
    assert_eq!(failure.payload["retryable"], false);
    assert!(events.iter().any(|event| {
        event.kind == "run.finished"
            && event.payload["status"] == "failed"
            && event.payload["model_failure_attempt_id"] == failure.payload["attempt_id"]
    }));
    let journal = serde_json::to_string(&events).unwrap();
    assert!(!journal.contains(UNSOLICITED_THINKING));
    assert_eq!(
        f.runtime.replay(f.session).await.unwrap()["replayable"],
        true
    );
}

#[tokio::test]
async fn anthropic_empty_signature_tool_loop_is_audited_and_replays_after_reopen() {
    const SOURCE: &str = "compatibility fixture file content";
    const SIGNATURE: &str = "OPAQUE_SIGNED_AFTER_COMPAT";
    let mut f = fixture_with_modes(
        vec![
            unsigned_tool_reply(),
            signed_reply(text_reply("tool result received"), SIGNATURE),
            text_reply("reopened compatibility turn"),
        ],
        RuntimeSettings {
            context_budget_tokens: Some(1_048_576),
            ..Default::default()
        },
        true,
        false,
        true,
    )
    .await;
    std::fs::write(f.workspace.join("source.txt"), SOURCE).unwrap();
    let mut notifications = f.runtime.events.subscribe();
    submit(&f, "read the fixture").await;
    done(&f).await;

    let requests = f.mock.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 2);
    let initial = &requests[0];
    let followup = &requests[1];
    for request in &requests {
        assert_eq!(request["thinking"], json!({"type":"adaptive"}));
        assert_eq!(request["output_config"]["effort"], "high");
        assert!(request.get("anthropic_allow_empty_signature").is_none());
    }
    let prefix = initial["messages"].as_array().unwrap();
    let messages = followup["messages"].as_array().unwrap();
    assert_eq!(messages.len(), prefix.len() + 2);
    assert_eq!(&messages[..prefix.len()], prefix);
    let assistant = &messages[prefix.len()];
    assert_eq!(assistant["role"], "assistant");
    assert_eq!(
        assistant["content"],
        json!([
            {"type":"thinking","thinking":UNSOLICITED_THINKING,"signature":""},
            {"type":"tool_use","id":UNSIGNED_TOOL_ID,"name":"file_read",
                "input":{"description":"Check test input","path":"source.txt"}}
        ])
    );
    assert_eq!(messages.last().unwrap()["role"], "user");
    let result = &messages.last().unwrap()["content"][0];
    assert_eq!(result["type"], "tool_result");
    assert_eq!(result["tool_use_id"], UNSIGNED_TOOL_ID);
    assert!(result["content"].as_str().unwrap().contains(SOURCE));

    let events = history(&f);
    let responses = model_responses(&events);
    assert_eq!(responses.len(), 2);
    for response in &responses {
        assert_eq!(response.payload["metadata"]["profile_version"], 3);
        assert!(response.payload.get("message_asset").is_some());
        assert!(response.payload.get("message").is_none());
    }
    assert_eq!(
        responses[0].payload["metadata"]["anthropic_thinking_compat"],
        "missing_signature"
    );
    assert!(
        responses[1].payload["metadata"]
            .get("anthropic_thinking_compat")
            .is_none()
    );
    {
        let store = f.runtime.store.lock().unwrap();
        let read = |reference: &AssetRef| store.read_asset(reference);
        crate::projection::validate_observed_response_compat_warning(&read, responses[0]).unwrap();
        let stored = message_from(&store, responses[0]).unwrap();
        let carrier = &stored["provider_continuation"];
        assert_eq!(carrier["contract"], "anthropic_messages/thinking-v2");
        assert_eq!(carrier["content"], assistant["content"]);
        assert!(stored["content"].is_null());
        let mut bad = events.clone();
        let missing_warning = bad
            .iter_mut()
            .find(|event| event.event_id == responses[0].event_id)
            .unwrap();
        missing_warning.payload["metadata"]
            .as_object_mut()
            .unwrap()
            .remove("anthropic_thinking_compat");
        assert!(replay_events(f.session, &bad, &read).is_err());
        let mut bad = events.clone();
        let spurious_warning = bad
            .iter_mut()
            .find(|event| event.event_id == responses[1].event_id)
            .unwrap();
        spurious_warning.payload["metadata"]["anthropic_thinking_compat"] =
            json!("missing_signature");
        assert!(
            crate::projection::validate_observed_response_compat_warning(&read, spurious_warning)
                .is_err()
        );
        assert!(replay_events(f.session, &bad, &read).is_err());
    }
    let transcript = f.runtime.transcript(f.session, 0, 128).await.unwrap();
    for private in [UNSOLICITED_THINKING, SIGNATURE, "OPAQUE_REDACTED"] {
        assert!(!serde_json::to_string(&events).unwrap().contains(private));
        assert!(!transcript.to_string().contains(private));
    }
    while let Ok(notification) = notifications.try_recv() {
        let serialized = notification.to_string();
        assert!(!serialized.contains(UNSOLICITED_THINKING) && !serialized.contains(SIGNATURE));
    }
    reopen_thinking_fixture(&mut f).await;
    assert_eq!(f.mock.requests.lock().unwrap().len(), 2);
    submit(&f, "continue after reopening the compatibility session").await;
    done(&f).await;
    let requests = f.mock.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 3);
    let continued = requests[2]["messages"].as_array().unwrap();
    assert_eq!(&continued[..messages.len()], messages);
    assert_eq!(
        continued[messages.len()]["content"][0]["signature"],
        SIGNATURE
    );
    assert_eq!(
        continued[messages.len()]["content"][1]["data"],
        "OPAQUE_REDACTED"
    );

    let replay = f.runtime.replay(f.session).await.unwrap();
    assert_eq!(replay["replayable"], true);
    assert_eq!(replay["network_called"], false);
    assert_eq!(replay["tools_called"], false);
    let requests_replayed = replay["requests"].as_array().unwrap();
    assert_eq!(requests_replayed.len(), 3);
    assert!(
        requests_replayed
            .iter()
            .all(|entry| entry["matches"] == true)
    );
    let events = history(&f);
    assert_eq!(
        events
            .iter()
            .filter(|event| event.kind == "tool.started")
            .count(),
        1
    );
    let results: Vec<_> = events
        .iter()
        .filter(|event| event.kind == "tool.result")
        .collect();
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].payload["status"], "completed");
    assert_eq!(results[0].payload["provider_tool_id"], UNSIGNED_TOOL_ID);
    verify_thinking_bundle(&f);
    assert_eq!(f.mock.requests.lock().unwrap().len(), 3);
}

#[tokio::test]
async fn anthropic_thinking_budget_blocks_l1_l2_and_changed_instructions_preserve_history() {
    let mut settings = RuntimeSettings {
        context_budget_tokens: Some(1_048_576),
        ..Default::default()
    };
    settings.compaction.enabled = true;
    let f = fixture_with_thinking(
        vec![signed_reply(
            text_reply("large answer"),
            &"OPAQUE_LARGE_".repeat(7000),
        )],
        settings,
        true,
    )
    .await;
    submit(&f, "first").await;
    done(&f).await;
    let before = history(&f);
    let original = message_from(
        &f.runtime.store.lock().unwrap(),
        model_responses(&before)[0],
    )
    .unwrap();
    let mut settings = f.runtime.live_settings();
    settings.context_budget_tokens = Some(32768);
    f.runtime.install_runtime_settings(settings);
    submit(&f, "smaller budget").await;
    done(&f).await;
    assert_eq!(f.mock.requests.lock().unwrap().len(), 1);
    let after = history(&f);
    assert!(after.iter().any(|event|event.kind=="audit.note"&&event.payload["action"]=="context_blocked"));
    assert!(
        !after.iter().any(|event| event.kind == "request.snapshot"
            && event.payload["purpose"] == "context_summary")
    );
    assert_eq!(
        message_from(&f.runtime.store.lock().unwrap(), model_responses(&after)[0]).unwrap(),
        original
    );
    assert_eq!(
        f.runtime.replay(f.session).await.unwrap()["replayable"],
        true
    );
    verify_thinking_bundle(&f);
    let mut settings = f.runtime.live_settings();
    settings.context_budget_tokens = Some(1_048_576);
    f.runtime.install_runtime_settings(settings);
    std::fs::write(f.workspace.join("AGENTS.md"), "Changed instructions.\n").unwrap();
    submit(&f, "new instructions").await;
    done(&f).await;
    assert_eq!(f.mock.requests.lock().unwrap().len(), 1);
    // Changing settings cannot clear the durable exhausted-budget control.
    f.runtime.resume(f.session, true).await.unwrap();
    done(&f).await;
    assert_eq!(f.mock.requests.lock().unwrap().len(), 1);
    assert!(history(&f).iter().any(|event| event.kind == "audit.note"
        && event.payload["action"] == "provider_continuation_blocked"
        && event.payload["code"] == "continuation_prefix_changed"));
    assert_eq!(
        f.runtime.replay(f.session).await.unwrap()["replayable"],
        true
    );
    verify_thinking_bundle(&f);
}

#[tokio::test]
async fn anthropic_text_turn_persists_usage_and_replays() {
    let f = fixture(
        vec![text_reply("Hello from Anthropic")],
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
    assert_eq!(body["model"], "claude-wire");
    assert_eq!(body["stream"], true);
    assert_eq!(body["max_tokens"], 64);
    assert!(body.get("messages").is_some());
    assert!(body.get("stream_options").is_none());
    assert!(body.get("n").is_none());
    assert!(body.get("thinking").is_none());
    assert!(body.get("tools").is_some(), "runtime exposes tools");
    assert!(
        !body["system"]
            .as_str()
            .unwrap()
            .contains("Frozen step clock")
    );
    assert_eq!(body["messages"][0]["role"], "user");
    assert_eq!(body["messages"][0]["content"][0]["type"], "text");
    assert!(
        body["messages"][0]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("Please answer with one sentence")
    );

    let headers = f.mock.headers.lock().unwrap().clone();
    assert_eq!(headers.len(), 1);
    assert_eq!(
        header_value(&headers[0], "x-api-key").as_deref(),
        Some("loopback-anthropic-only")
    );
    assert_eq!(
        header_value(&headers[0], "anthropic-version").as_deref(),
        Some("2023-06-01")
    );
    assert_eq!(header_value(&headers[0], "authorization"), None);

    let events = history(&f);
    let responses = model_responses(&events);
    assert_eq!(responses.len(), 1);
    assert_eq!(
        responses[0].payload["message"]["content"],
        "Hello from Anthropic"
    );
    assert_eq!(responses[0].payload["finish_reason"], "stop");
    assert_eq!(responses[0].payload["usage"]["prompt_tokens"], 16);
    assert_eq!(responses[0].payload["usage"]["completion_tokens"], 3);
    assert_eq!(responses[0].payload["usage"]["total_tokens"], 19);
    assert_eq!(responses[0].payload["usage"]["prompt_cache_hit_tokens"], 4);
    for alias in [
        "input_tokens",
        "output_tokens",
        "cache_read_input_tokens",
        "cache_creation_input_tokens",
        "prompt_tokens_details",
    ] {
        assert!(
            responses[0].payload["usage"].get(alias).is_none(),
            "provider alias must not be persisted: {alias}"
        );
    }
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

#[test]
fn legacy_final_response_cannot_publish_a_responses_compat_warning() {
    let session = Uuid::new_v4();
    let message = json!({"role":"assistant","content":"ordinary legacy reply"});
    let bytes = serde_json::to_vec(&message).unwrap();
    let asset = crate::images::reference(&bytes);
    for payload in [
        json!({"message":message,"metadata":{"profile":"anthropic_messages","profile_version":1}}),
        json!({"message_asset":asset,"metadata":{"profile":"open_ai_responses","profile_version":1}}),
        json!({"message":message}),
    ] {
        let mut event = JournalEvent {
            schema_version: 1,
            event_id: Uuid::new_v4(),
            session_id: session,
            seq: "1".into(),
            kind: "model.response".into(),
            created_at: "2025-01-01T00:00:00Z".into(),
            payload,
            checksum: None,
        };
        let unused = |_: &AssetRef| panic!("unmarked final reply must not load a message asset");
        assert_eq!(
            replay_events(session, std::slice::from_ref(&event), &unused).unwrap()["replayable"],
            true
        );
        crate::projection::validate_observed_response_compat_warning(&unused, &event).unwrap();

        let read = |reference: &AssetRef| {
            assert_eq!(reference, &asset);
            Ok(bytes.clone())
        };
        for warning in [json!("missing_encrypted_content"), Value::Null] {
            event.payload["metadata"]["responses_reasoning_compat"] = warning;
            let replay_error =
                replay_events(session, std::slice::from_ref(&event), &read).unwrap_err();
            let observation_error =
                crate::projection::validate_observed_response_compat_warning(&read, &event)
                    .unwrap_err();
            for error in [replay_error, observation_error] {
                assert_eq!(
                    error.message,
                    "invalid durable provider continuation contract"
                );
            }
        }
    }
}

#[tokio::test]
async fn anthropic_text_tool_turn_discards_unsigned_thinking_and_replays_the_tool_result() {
    let source = "vertical source content\n";
    let call_id = UNSIGNED_TOOL_ID;
    let arguments = UNSIGNED_TOOL_ARGS;
    let f = fixture(
        vec![
            text_reply("first turn"),
            unsigned_tool_reply(),
            text_reply("tool turn done"),
        ],
        RuntimeSettings {
            context_budget_tokens: Some(1_048_576),
            ..RuntimeSettings::default()
        },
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
        assert!(request.get("thinking").is_none());
        assert!(request.get("output_config").is_none());
    }
    assert_eq!(
        requests[0]["messages"].as_array().unwrap().len(),
        1,
        "first request only carries the first user turn"
    );
    // The tool-response request has no tool call yet.
    assert!(
        !requests[1]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|message| message["content"]
                .as_array()
                .is_some_and(|blocks| blocks.iter().any(|block| block["type"] == "tool_use")))
    );
    let third = &requests[2];
    assert_eq!(third["model"], "claude-wire");
    let messages = third["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 5);
    for (index, message) in messages.iter().enumerate() {
        let expected = if index % 2 == 0 { "user" } else { "assistant" };
        assert_eq!(message["role"], expected, "message {index}");
        let blocks = message["content"].as_array().unwrap();
        assert!(!blocks.is_empty(), "message {index}");
        assert!(message.get("tool_calls").is_none());
        assert!(message.get("tool_call_id").is_none());
    }
    assert_eq!(
        messages[3]["content"],
        json!([{"type":"tool_use","id":call_id,"name":"file_read",
            "input":{"description":"Check test input","path":"source.txt"}}])
    );
    let result = messages[4]["content"]
        .as_array()
        .unwrap()
        .iter()
        .find(|block| block["type"] == "tool_result")
        .expect("tool_result must follow the tool_use");
    assert_eq!(result["tool_use_id"], call_id);
    assert!(
        result["content"]
            .as_str()
            .unwrap()
            .contains("vertical source content"),
        "tool output: {}",
        result["content"]
    );
    assert!(third.get("instructions").is_none());
    assert!(third.get("input").is_none());

    let headers = f.mock.headers.lock().unwrap().clone();
    assert_eq!(headers.len(), 3);
    for captured in &headers {
        assert_eq!(
            header_value(captured, "x-api-key").as_deref(),
            Some("loopback-anthropic-only")
        );
        assert_eq!(
            header_value(captured, "anthropic-version").as_deref(),
            Some("2023-06-01")
        );
        assert_eq!(header_value(captured, "authorization"), None);
    }

    let events = history(&f);
    let responses = model_responses(&events);
    assert_eq!(responses.len(), 3);
    assert_eq!(responses[0].payload["message"]["content"], "first turn");
    assert_eq!(responses[1].payload["finish_reason"], "tool_calls");
    let stored = message_from(&f.runtime.store.lock().unwrap(), responses[1]).unwrap();
    assert!(stored["content"].is_null());
    assert!(stored.get("provider_continuation").is_none());
    assert_eq!(
        responses[1].payload["message"]["tool_calls"][0]["id"],
        call_id
    );
    assert_eq!(
        responses[1].payload["message"]["tool_calls"][0]["function"]["arguments"],
        arguments
    );
    assert_eq!(responses[2].payload["message"]["content"], "tool turn done");
    assert_eq!(responses[2].payload["finish_reason"], "stop");
    for response in &responses {
        assert_eq!(response.payload["usage"]["prompt_tokens"], 16);
        assert_eq!(response.payload["usage"]["completion_tokens"], 3);
        assert_eq!(response.payload["usage"]["total_tokens"], 19);
        assert_eq!(response.payload["usage"]["prompt_cache_hit_tokens"], 4);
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
async fn anthropic_cancellation_settles_without_provider_response() {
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

#[tokio::test]
async fn anthropic_protected_legacy_chain_continues_without_web_read_discovery() {
    let mut f = fixture_with_thinking(
        vec![
            signed_reply(
                text_reply("legacy web read fixture"),
                "SIGNED_LEGACY_WEB_READ",
            ),
            signed_reply(
                text_reply("continued web read fixture"),
                "SIGNED_CONTINUED_WEB_READ",
            ),
        ],
        RuntimeSettings {
            context_budget_tokens: Some(1_048_576),
            ..Default::default()
        },
        true,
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

    reopen_thinking_fixture(&mut f).await;
    // A live catalog must also leave this admitted tool prefix intact.
    f.runtime
        .install_history_access(Arc::new(crate::history_access::HistoryAccess::default()));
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
    assert!(!requests[1]["tools"].to_string().contains("history_sources"));
    assert!(!requests[1]["tools"].to_string().contains("get_system_time"));
    assert!(!requests[1]["tools"].to_string().contains("subagent_run"));
    assert!(!requests[1]["tools"].to_string().contains("blackboard_"));
    assert_eq!(requests[0]["system"], requests[1]["system"]);
    assert!(
        !requests[1]["system"]
            .as_str()
            .unwrap()
            .contains(crate::prompts::RESPONSE_LANGUAGE_GUIDANCE)
    );
    assert_eq!(
        requests[1]["messages"][1]["content"][0],
        json!({"type":"thinking","thinking":"","signature":"SIGNED_LEGACY_WEB_READ"})
    );
    assert_eq!(model_responses(&history(&f)).len(), 2);
    let replay = f.runtime.replay(f.session).await.unwrap();
    assert_eq!(replay["replayable"], true);
    assert_eq!(replay["network_called"], false);
    assert_eq!(f.mock.requests.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn anthropic_protected_prefix_keeps_previous_examples_with_current_tool_schema() {
    let mut f = fixture_with_thinking(
        vec![
            signed_reply(text_reply("original reply"), "SIGNED_BEFORE_EXAMPLES"),
            signed_reply(text_reply("continued reply"), "SIGNED_AFTER_EXAMPLES"),
        ],
        RuntimeSettings {
            context_budget_tokens: Some(1_048_576),
            ..Default::default()
        },
        true,
    )
    .await;
    let previous = super::turn::legacy_prefix_fixture::Guard::previous_examples(f.session);
    submit(&f, "before new examples").await;
    done(&f).await;
    drop(previous);

    reopen_thinking_fixture(&mut f).await;
    submit(&f, "continue after new examples").await;
    done(&f).await;
    let requests = f.mock.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0]["system"], requests[1]["system"]);
    assert_eq!(requests[0]["tools"], requests[1]["tools"]);
    let system = requests[1]["system"].as_str().unwrap();
    assert!(system.contains("Help usage: help with {} lists current definitions"));
    assert!(system.contains(crate::prompts::RESPONSE_LANGUAGE_GUIDANCE));
    let help = requests[1]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == "help")
        .unwrap();
    assert!(
        help["input_schema"]["required"]
            .as_array()
            .unwrap()
            .iter()
            .any(|name| name == "description")
    );
    assert_eq!(model_responses(&history(&f)).len(), 2);
    assert_eq!(
        f.runtime.replay(f.session).await.unwrap()["replayable"],
        true
    );
}

#[tokio::test]
async fn anthropic_protected_command_examples_survive_upgrade_and_reopen() {
    for parent_version in [true, false] {
        let mut f = fixture_with_thinking(
            vec![
                signed_reply(text_reply("before reopen"), "SIGNED_COMMAND_BEFORE"),
                signed_reply(text_reply("after reopen"), "SIGNED_COMMAND_AFTER"),
            ],
            RuntimeSettings {
                context_budget_tokens: Some(1_048_576),
                ..Default::default()
            },
            true,
        )
        .await;
        let parent = parent_version.then(|| {
            super::turn::legacy_prefix_fixture::Guard::before_command_policy_example(f.session)
        });
        submit(&f, "establish command guidance").await;
        done(&f).await;
        drop(parent);

        reopen_thinking_fixture(&mut f).await;
        submit(&f, "continue with frozen command guidance").await;
        done(&f).await;

        let requests = f.mock.requests.lock().unwrap().clone();
        assert_eq!(requests.len(), 2);
        let system = requests[0]["system"].as_str().unwrap();
        assert_eq!(
            system.contains("arbitrary shell scripts require human approval."),
            parent_version
        );
        assert_eq!(
            system.contains(
                "Approval depends on the session policy and the frozen execution boundary."
            ),
            !parent_version
        );
        assert_eq!(requests[0]["system"], requests[1]["system"]);
        assert_eq!(requests[0]["tools"], requests[1]["tools"]);
        assert_eq!(model_responses(&history(&f)).len(), 2);
        assert_eq!(
            f.runtime.replay(f.session).await.unwrap()["replayable"],
            true
        );
    }
}

#[tokio::test]
async fn anthropic_protected_parent_job_schemas_survive_upgrade_and_reopen() {
    let mut f = fixture_with_thinking(
        vec![
            signed_reply(text_reply("before upgrade"), "SIGNED_PARENT_JOBS"),
            signed_reply(text_reply("after upgrade"), "SIGNED_CURRENT_JOBS"),
        ],
        RuntimeSettings {
            context_budget_tokens: Some(1_048_576),
            ..Default::default()
        },
        true,
    )
    .await;
    let parent = super::turn::legacy_prefix_fixture::Guard::before_job_notifications(f.session);
    submit(&f, "before job notifications rollout").await;
    done(&f).await;
    drop(parent);
    assert_eq!(f.mock.requests.lock().unwrap().len(), 1);
    let original = f.mock.requests.lock().unwrap()[0].clone();
    let old_read = original["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == "job_read")
        .unwrap();
    assert_eq!(
        old_read["description"],
        "Read this session job state and incremental logs. Wait or cancel affects only this read."
    );
    assert!(
        old_read["input_schema"]["properties"]
            .get("inspect_process")
            .is_none()
    );
    assert!(
        old_read["input_schema"]["required"]
            .as_array()
            .unwrap()
            .contains(&json!("description"))
    );

    reopen_thinking_fixture(&mut f).await;
    submit(&f, "continue with the upgraded runtime").await;
    done(&f).await;
    let requests = f.mock.requests.lock().unwrap().clone();
    assert_eq!(
        requests.len(),
        2,
        "upgrades must not strand existing signed history"
    );
    assert_eq!(requests[0]["tools"], requests[1]["tools"]);
    assert_eq!(requests[0]["system"], requests[1]["system"]);
    assert_eq!(model_responses(&history(&f)).len(), 2);
    // Wire compatibility must not replace today's execution registry with
    // historical authorization/schema data.
    let events = history(&f);
    let snapshot = events
        .iter()
        .rev()
        .find(|event| event.kind == "request.snapshot")
        .unwrap();
    let registry_ref: AssetRef = parse(snapshot.payload["tool_registry_asset"].clone()).unwrap();
    let registry: Vec<Value> = serde_json::from_slice(
        &f.runtime
            .store
            .lock()
            .unwrap()
            .read_asset(&registry_ref)
            .unwrap(),
    )
    .unwrap();
    let current_read = registry
        .iter()
        .find(|tool| tool["function"]["name"] == "job.read")
        .unwrap();
    assert!(
        current_read["function"]["parameters"]["properties"]
            .get("inspect_process")
            .is_some()
    );
    assert_eq!(
        f.runtime.replay(f.session).await.unwrap()["replayable"],
        true
    );
    verify_thinking_bundle(&f);
}

#[tokio::test]
async fn anthropic_unsent_legacy_snapshot_does_not_freeze_response_language() {
    let mut f = fixture_with_thinking(
        vec![signed_reply(text_reply("received"), "OPAQUE_LANGUAGE")],
        RuntimeSettings {
            context_budget_tokens: Some(1_048_576),
            ..Default::default()
        },
        true,
    )
    .await;
    f.session = super::tests::tool_labels::unmarked_session(&f.runtime, f.session).await;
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
            requests[0]["system"]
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
    {
        let requests = f.mock.requests.lock().unwrap();
        assert!(
            requests[0]["system"]
                .as_str()
                .unwrap()
                .contains("Use brief call descriptions in the user's language when required.")
        );
    }
    assert_eq!(
        f.runtime.replay(f.session).await.unwrap()["replayable"],
        true
    );
}

#[tokio::test]
async fn root_image_anthropic_signed_loopback_reopens_with_the_same_private_projection() {
    use base64::Engine as _;
    let mut f = fixture_with_images(
        Vec::new(),
        RuntimeSettings {
            context_budget_tokens: Some(1_048_576),
            ..Default::default()
        },
        true,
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
        signed_reply(
            tool_reply("root_image_one", "root_image_read", &args.to_string()),
            "ROOT_IMAGE_ONE",
        ),
        signed_reply(text_reply("root image seen"), "ROOT_IMAGE_TWO"),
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
    reopen_thinking_fixture(&mut f).await;
    assert!(f.runtime.replay(f.session).await.is_err());
    assert_eq!(super::root_image_tools::private_reads(f.session), count);
    super::tests::root_image_tests::attach(&f.runtime, f.session, &root);
    assert_eq!(
        f.runtime.replay(f.session).await.unwrap()["replayable"],
        true
    );

    f.mock.replies.lock().unwrap().push_back(signed_reply(
        text_reply("private copy resumed"),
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
            .contains("private copy resumed")
    );
}

#[tokio::test]
async fn root_image_anthropic_old_protected_prefix_does_not_acquire_a_new_tool() {
    let mut f = fixture_with_images(
        vec![signed_reply(text_reply("before root"), "BEFORE_ROOT")],
        RuntimeSettings {
            context_budget_tokens: Some(1_048_576),
            ..Default::default()
        },
        true,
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
        signed_reply(
            tool_reply(
                "guess_root",
                "root_image_read",
                &json!({"root_id":grant.source.root_id,"path":"absent.png"}).to_string(),
            ),
            "GUESS_ROOT",
        ),
        signed_reply(text_reply("denied"), "DENIED_ROOT"),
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
            .contains("denied")
    );
    assert!(history.iter().any(|event| {
        event.kind == "tool.result"
            && event.payload["message"]["content"]
                .as_str()
                .is_some_and(|content| content.contains("root_image_not_available"))
    }));
}

#[tokio::test]
async fn ssh_anthropic_first_grant_cannot_change_an_existing_protected_prefix() {
    let f = fixture_with_images(
        vec![signed_reply(text_reply("SSH_BEFORE"), "SSH_BEFORE")],
        RuntimeSettings {
            context_budget_tokens: Some(1_048_576),
            ..Default::default()
        },
        true,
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
// Stop→resume without new input (PC-002) and in-stream transient retries (PC-003)
// ---------------------------------------------------------------------------

fn error_event(error_type: &str) -> Vec<u8> {
    sse(&[(
        "error",
        json!({
            "type": "error",
            "error": { "type": error_type, "message": "secret provider text" }
        }),
    )])
}

fn incomplete_output_reply() -> Vec<u8> {
    sse(&[
        (
            "message_start",
            json!({ "type": "message_start", "message": {
                "id": "msg_incomplete", "type": "message", "role": "assistant",
                "content": [], "model": "claude-wire", "usage": usage_start()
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
                "delta": { "type": "text_delta", "text": "partial" } }),
        ),
        (
            "content_block_stop",
            json!({ "type": "content_block_stop", "index": 0 }),
        ),
        (
            "message_delta",
            json!({ "type": "message_delta",
                "delta": { "stop_reason": "max_tokens", "stop_sequence": null },
                "usage": usage_delta() }),
        ),
        ("message_stop", json!({ "type": "message_stop" })),
    ])
}

#[tokio::test]
async fn anthropic_thinking_resume_without_input_reports_the_real_boundary() {
    let f = fixture_with_thinking(
        vec![
            signed_reply(text_reply("anchor"), "OPAQUE_ANCHOR"),
            signed_reply(text_reply("resumed"), "OPAQUE_RESUMED"),
        ],
        RuntimeSettings {
            context_budget_tokens: Some(1_048_576),
            ..Default::default()
        },
        true,
    )
    .await;
    submit(&f, "first").await;
    done(&f).await;
    f.runtime
        .stop(f.session, StopMode::Immediate)
        .await
        .unwrap();
    let error = f.runtime.resume(f.session, false).await.unwrap_err();
    assert!(
        error.message.contains("新的用户消息"),
        "unexpected resume error: {}",
        error.message
    );
    assert_eq!(
        error.data.as_ref().unwrap()["reason"],
        "provider_continuation_requires_user_message"
    );
    assert_eq!(f.mock.requests.lock().unwrap().len(), 1);
    assert!(
        f.runtime.lock().sessions[&f.session].controls.user_stopped,
        "a rejected resume must not clear the stop"
    );
    // A real queued input supplies the user boundary and resumes normally.
    submit(&f, "new input").await;
    f.runtime.resume(f.session, false).await.unwrap();
    done(&f).await;
    let requests = f.mock.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        requests[1]["messages"].as_array().unwrap().last().unwrap()["role"],
        "user"
    );
    assert_eq!(
        f.runtime.replay(f.session).await.unwrap()["replayable"],
        true
    );
    verify_thinking_bundle(&f);
}

#[tokio::test]
async fn anthropic_thinking_resume_accepts_the_due_next_round_checkpoint() {
    let f = fixture_with_thinking(
        vec![
            signed_reply(text_reply("anchor"), "OPAQUE_ANCHOR"),
            signed_reply(text_reply("resumed"), "OPAQUE_RESUMED"),
        ],
        RuntimeSettings {
            context_budget_tokens: Some(1_048_576),
            progress_reminder_rounds: 2,
            ..Default::default()
        },
        true,
    )
    .await;
    submit(&f, "first").await;
    done(&f).await;
    f.runtime
        .stop(f.session, StopMode::Immediate)
        .await
        .unwrap();
    assert_eq!(f.mock.requests.lock().unwrap().len(), 1);
    f.runtime.resume(f.session, false).await.unwrap();
    done(&f).await;
    let requests = f.mock.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 2);
    let last = requests[1]["messages"].as_array().unwrap().last().unwrap();
    assert_eq!(last["role"], "user");
    assert!(last.to_string().contains("2 main rounds started"));
    assert_eq!(
        f.runtime.replay(f.session).await.unwrap()["replayable"],
        true
    );
    verify_thinking_bundle(&f);
}

#[tokio::test]
async fn anthropic_text_resume_without_input_keeps_the_existing_prefill_path() {
    let f = fixture(
        vec![
            text_reply("anchor"),
            text_reply("resumed by explicit resume"),
        ],
        RuntimeSettings {
            context_budget_tokens: Some(1_048_576),
            ..Default::default()
        },
    )
    .await;
    submit(&f, "first").await;
    done(&f).await;
    f.runtime
        .stop(f.session, StopMode::Immediate)
        .await
        .unwrap();
    f.runtime.resume(f.session, false).await.unwrap();
    done(&f).await;
    let requests = f.mock.requests.lock().unwrap().clone();
    assert_eq!(
        requests.len(),
        2,
        "the non-thinking prefill path is unchanged by PC-002"
    );
    assert_eq!(
        requests[1]["messages"].as_array().unwrap().last().unwrap()["role"],
        "assistant"
    );
}

#[tokio::test]
async fn anthropic_stream_transient_errors_retry_within_model_retry_limit() {
    for (error_type, kind) in [
        ("overloaded_error", "server"),
        ("rate_limit_error", "rate_limit"),
    ] {
        let f = fixture(
            vec![error_event(error_type), text_reply("recovered")],
            RuntimeSettings {
                context_budget_tokens: Some(1_048_576),
                model_retry_limit: 1,
                ..Default::default()
            },
        )
        .await;
        submit(&f, "start").await;
        done(&f).await;
        let requests = f.mock.requests.lock().unwrap().clone();
        assert_eq!(requests.len(), 2, "{error_type}");
        assert_eq!(
            requests[0], requests[1],
            "{error_type} retry must reuse the frozen body"
        );
        let events = history(&f);
        let failure = events
            .iter()
            .find(|event| event.kind == "model.failed")
            .unwrap_or_else(|| panic!("{error_type} must be audited as model.failed"));
        assert_eq!(failure.payload["kind"], kind, "{error_type}");
        assert_eq!(
            failure.payload["code"],
            if kind == "server" {
                "provider_server_error"
            } else {
                "provider_rate_limit"
            },
            "{error_type}"
        );
        assert_eq!(failure.payload["http_status"], Value::Null, "{error_type}");
        assert_eq!(failure.payload["retryable"], true, "{error_type}");
        assert!(
            events
                .iter()
                .any(|event| event.kind == "run.finished"
                    && event.payload["status"] == "completed"),
            "{error_type} retry must let the run complete"
        );
    }
}

#[tokio::test]
async fn anthropic_incomplete_stream_is_not_retried() {
    let f = fixture(
        vec![incomplete_output_reply()],
        RuntimeSettings {
            context_budget_tokens: Some(1_048_576),
            model_retry_limit: 2,
            ..Default::default()
        },
    )
    .await;
    submit(&f, "start").await;
    done(&f).await;
    assert_eq!(
        f.mock.requests.lock().unwrap().len(),
        1,
        "incomplete output must not be resent"
    );
    let events = history(&f);
    let failure = events
        .iter()
        .find(|event| event.kind == "model.failed")
        .unwrap();
    assert_eq!(failure.payload["kind"], "incomplete");
    assert_eq!(failure.payload["code"], "output_length");
    assert_eq!(failure.payload["retryable"], false);
}

#[tokio::test]
async fn anthropic_http_503_still_retries_after_stream_error_classification() {
    let f = fixture(
        vec![text_reply("after unavailable")],
        RuntimeSettings {
            context_budget_tokens: Some(1_048_576),
            model_retry_limit: 1,
            ..Default::default()
        },
    )
    .await;
    f.mock.fail_request.store(1, Ordering::SeqCst);
    submit(&f, "start").await;
    done(&f).await;
    let requests = f.mock.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 2, "HTTP 503 must still retry");
    assert_eq!(requests[0], requests[1]);
    let events = history(&f);
    let failure = events
        .iter()
        .find(|event| event.kind == "model.failed")
        .unwrap();
    assert_eq!(failure.payload["http_status"], 503);
    assert_eq!(failure.payload["retryable"], true);
}

fn context_window_exceeded_reply() -> Vec<u8> {
    sse(&[
        (
            "message_start",
            json!({ "type": "message_start", "message": {
                "id": "msg_ctx_overflow", "type": "message", "role": "assistant",
                "content": [], "model": "claude-wire", "usage": usage_start()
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
                "delta": { "type": "text_delta", "text": "partial" } }),
        ),
        (
            "content_block_stop",
            json!({ "type": "content_block_stop", "index": 0 }),
        ),
        (
            "message_delta",
            json!({ "type": "message_delta",
                "delta": { "stop_reason": "model_context_window_exceeded", "stop_sequence": null },
                "usage": usage_delta() }),
        ),
        ("message_stop", json!({ "type": "message_stop" })),
    ])
}

#[tokio::test]
async fn anthropic_streaming_context_window_exceeded_recovers_once() {
    let summary_json = json!({
        "goal": "compact after streaming overflow",
        "constraints": [],
        "completed": [{"action": "prior turns"}],
        "open": [],
        "risks": [],
        "next": ["answer"]
    })
    .to_string();
    let f = fixture(
        vec![
            text_reply(&"a".repeat(4_000)),
            text_reply(&"b".repeat(4_000)),
            context_window_exceeded_reply(),
            text_reply(&summary_json),
            text_reply("recovered anthropic reply"),
        ],
        RuntimeSettings {
            max_requests: 3,
            context_budget_tokens: Some(1_048_576),
            compaction: crate::compaction::CompactionSettings {
                enabled: true,
                l1_enabled: true,
                l2_enabled: true,
                l1_keep_recent_messages: 2,
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .await;
    submit(&f, &"u".repeat(4_000)).await;
    done(&f).await;
    submit(&f, &"v".repeat(4_000)).await;
    done(&f).await;
    submit(&f, "trigger anthropic overflow").await;
    done(&f).await;

    assert_eq!(f.mock.requests.lock().unwrap().len(), 5);
    let events = history(&f);
    assert!(events.iter().any(|e| {
        e.kind == "audit.note" && e.payload["action"] == "provider_overflow_recovery"
    }));
    let finished = events
        .iter()
        .rev()
        .find(|e| e.kind == "run.finished")
        .unwrap();
    assert_eq!(finished.payload["status"], "completed");
    assert_eq!(
        f.runtime.replay(f.session).await.unwrap()["replayable"],
        true
    );
}

#[tokio::test]
async fn anthropic_streaming_overflow_never_rewrites_signed_thinking_history() {
    let signed_turn = sse(&[
        (
            "message_start",
            json!({ "type": "message_start", "message": {
                "id": "msg_signed", "type": "message", "role": "assistant",
                "content": [], "model": "claude-wire", "usage": usage_start()
            } }),
        ),
        (
            "content_block_start",
            json!({ "type": "content_block_start", "index": 0,
                "content_block": { "type": "thinking", "thinking": "", "signature": "" } }),
        ),
        (
            "content_block_delta",
            json!({ "type": "content_block_delta", "index": 0,
                "delta": { "type": "thinking_delta", "thinking": "private chain" } }),
        ),
        (
            "content_block_delta",
            json!({ "type": "content_block_delta", "index": 0,
                "delta": { "type": "signature_delta", "signature": "sig-valid-1" } }),
        ),
        (
            "content_block_stop",
            json!({ "type": "content_block_stop", "index": 0 }),
        ),
        (
            "content_block_start",
            json!({ "type": "content_block_start", "index": 1,
                "content_block": { "type": "text", "text": "" } }),
        ),
        (
            "content_block_delta",
            json!({ "type": "content_block_delta", "index": 1,
                "delta": { "type": "text_delta", "text": "signed answer" } }),
        ),
        (
            "content_block_stop",
            json!({ "type": "content_block_stop", "index": 1 }),
        ),
        (
            "message_delta",
            json!({ "type": "message_delta",
                "delta": { "stop_reason": "end_turn", "stop_sequence": null },
                "usage": usage_delta() }),
        ),
        ("message_stop", json!({ "type": "message_stop" })),
    ]);
    let f = fixture_with_thinking(
        vec![
            signed_turn,
            text_reply(&"b".repeat(4_000)),
            context_window_exceeded_reply(),
            text_reply("must not summarize"),
        ],
        RuntimeSettings {
            max_requests: 4,
            context_budget_tokens: Some(1_048_576),
            compaction: crate::compaction::CompactionSettings {
                enabled: true,
                l1_enabled: true,
                l2_enabled: true,
                l1_keep_recent_messages: 2,
                ..Default::default()
            },
            ..Default::default()
        },
        true,
    )
    .await;
    submit(&f, &"u".repeat(4_000)).await;
    done(&f).await;
    submit(&f, &"v".repeat(4_000)).await;
    done(&f).await;
    submit(&f, "overflow with signed thinking").await;
    done(&f).await;

    assert_eq!(
        f.mock.requests.lock().unwrap().len(),
        3,
        "must not invoke L2 summary over protected signed thinking continuation"
    );
    let events = history(&f);
    assert!(
        !events
            .iter()
            .any(|e| { e.kind == "request.snapshot" && e.payload["purpose"] == "context_summary" })
    );
    assert!(!events.iter().any(|e| {
        e.kind == "audit.note" && e.payload["action"] == "provider_overflow_recovery"
    }));
}
