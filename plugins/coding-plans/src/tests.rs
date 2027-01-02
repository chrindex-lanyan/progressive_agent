use super::*;
use axum::{Router, routing::post};
use v2::{Block, Message};

fn input() -> InferenceRequest {
    serde_json::from_value(
        json!({"model":"MiniMax-M4","max_output_tokens":4096,"reasoning_effort":"high",
        "tools":[{"name":"read","parameters":{"type":"object"}}],
        "messages":[{"role":"system","blocks":[{"type":"text","text":"instructions"}]},
            {"role":"user","blocks":[{"type":"text","text":"read file"}]}]}),
    )
    .unwrap()
}

pub(super) fn routes() -> Vec<Value> {
    let v: Value = serde_json::from_str(CATALOG).unwrap();
    v["provides"]["providers"][0]["plans"]
        .as_array()
        .unwrap()
        .clone()
}

#[test]
fn subscription_addresses_are_exact_and_keys_use_the_correct_header() {
    let client = Client::new();
    for row in routes() {
        let mut params =
            json!({"base_url":row["base_url"],"api_key":"test-key","session_id":"ses1"});
        let mut input = input();
        input.model = row["model"].as_str().unwrap().into();
        if row["thinking_levels"].as_array().unwrap().is_empty() {
            input.reasoning_effort = None;
        }
        let req = request(&client, &params, &input).unwrap().build().unwrap();
        let body: Value = serde_json::from_slice(req.body().unwrap().as_bytes().unwrap()).unwrap();
        assert_eq!(body["model"], row["model"]);
        assert!(req.url().path().ends_with("/v1/messages"));
        assert!(!body.to_string().contains("test-key"));
        assert_eq!(body["system"], "instructions");
        assert_eq!(body["tools"][0]["input_schema"]["type"], "object");
        if row["id"] == "kimi-code" {
            assert_eq!(req.headers()["x-api-key"], "test-key");
            assert!(!req.headers().contains_key("authorization"));
        } else {
            assert_eq!(req.headers()["authorization"], "Bearer test-key");
        }
        if row["id"] == "opencode-go" {
            assert_eq!(req.headers()["x-opencode-session"], "ses1");
            assert!(body.get("thinking").is_none());
            params["session_id"] = Value::Null;
            assert!(request(&client, &params, &input).is_err());
        } else {
            let mode = if row["id"] == "minimax-m-plan" {
                "adaptive"
            } else {
                "enabled"
            };
            assert_eq!(body["thinking"]["type"], mode);
            assert_eq!(body["output_config"]["effort"], "high");
            assert!(!req.headers().contains_key("x-opencode-session"));
        }
        params["base_url"] = format!("{}/other", row["base_url"].as_str().unwrap()).into();
        assert!(request(&client, &params, &input).is_err());
    }
}

#[test]
fn glm_offline_messages_contract_has_no_live_route() {
    let mut data = input();
    data.model = "glm-5.2".into();
    let body = messages::payload("glm-coding-plan", &data).unwrap();
    assert_eq!(body["thinking"]["type"], "enabled");
    assert_eq!(body["output_config"]["effort"], "high");
    data.reasoning_effort = Some("none".into());
    let off = messages::payload("glm-coding-plan", &data).unwrap();
    assert_eq!(off["thinking"]["type"], "disabled");
    assert!(off.get("output_config").is_none());
    assert!(plan("https://open.bigmodel.cn/api/anthropic/v1").is_err());
}

async fn mock(status: u16, body: String) -> RequestBuilder {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/messages", listener.local_addr().unwrap());
    let status = axum::http::StatusCode::from_u16(status).unwrap();
    let router = Router::new().route(
        "/messages",
        post(move || async move {
            (
                status,
                [("content-type", "text/event-stream"), ("retry-after", "2")],
                body,
            )
        }),
    );
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    Client::builder().no_proxy().build().unwrap().post(url)
}

fn sse(frames: &[Value]) -> String {
    frames
        .iter()
        .map(|frame| format!("data: {frame}\n\n"))
        .collect()
}

#[tokio::test]
async fn signed_reasoning_and_tool_results_survive_the_next_turn() {
    let frames = sse(&[
        json!({"type":"message_start","message":{"usage":{"input_tokens":12,"cache_read_input_tokens":8,"cache_creation_input_tokens":4}}}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"check"}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"ab"}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"cd"}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"content_block_start","index":1,"content_block":{"type":"text","text":"reading"}}),
        json!({"type":"content_block_stop","index":1}),
        json!({"type":"content_block_start","index":2,"content_block":{"type":"tool_use","id":"a","name":"read","input":{}}}),
        json!({"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"{\"x\":"}}),
        json!({"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"1}"}}),
        json!({"type":"content_block_stop","index":2}),
        json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":5}}),
        json!({"type":"message_stop"}),
    ]);
    let mut events = Vec::new();
    send(mock(200, frames).await, Duration::from_secs(2), |e| {
        events.push(e)
    })
    .await
    .unwrap();
    assert!(matches!(events.last(),Some(Event::Finish{reason}) if reason=="tool_calls"));
    assert!(events.iter().any(|e|matches!(e,Event::Usage{usage} if usage["total_tokens"]==29 && usage["prompt_tokens_details"]["cached_tokens"]==8)));
    let mut req = input();
    req.messages.push(Message {
        role: "assistant".into(),
        blocks: events
            .into_iter()
            .filter_map(|e| {
                if let Event::Block { block } = e {
                    Some(block)
                } else {
                    None
                }
            })
            .collect(),
    });
    req.messages.push(Message {
        role: "tool".into(),
        blocks: vec![
            Block::ToolResult {
                id: "a".into(),
                content: "file content".into(),
            },
            Block::Image {
                media_type: "image/png".into(),
                data_base64: "YWJj".into(),
            },
        ],
    });
    for row in routes() {
        let body = messages::payload(row["id"].as_str().unwrap(), &req).unwrap();
        let msgs = &body["messages"];
        assert_eq!(msgs.as_array().unwrap().len(), 3);
        assert_eq!(
            msgs[1]["content"][0],
            json!({"type":"thinking","thinking":"check","signature":"abcd"})
        );
        assert_eq!(msgs[1]["content"][1]["text"], "reading");
        assert_eq!(msgs[1]["content"][2]["input"]["x"], 1);
        assert_eq!(msgs[2]["content"].as_array().unwrap().len(), 1);
        assert_eq!(msgs[2]["content"][0]["tool_use_id"], "a");
        assert_eq!(msgs[2]["content"][0]["content"][1]["type"], "image");
    }
}

#[tokio::test]
async fn quota_errors_are_sanitized_and_partial_calls_never_complete() {
    let idle = Duration::from_secs(1);
    let err = send(
        mock(
            429,
            json!({"error":{"code":"insufficient_quota","message":"secret"}}).to_string(),
        )
        .await,
        idle,
        |_| panic!(),
    )
    .await
    .unwrap_err();
    assert_eq!(
        err,
        json!({"http_status":429,"retry_after_ms":2000,"inference_code":"insufficient_quota"})
    );
    let partial = sse(&[
        json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"a","name":"read","input":{}}}),
    ]);
    for body in [
        partial.clone(),
        partial + "data: {\"type\":\"message_stop\"}\n\n",
    ] {
        let err = send(mock(200, body).await, idle, |e| {
            assert!(matches!(e, Event::Progress))
        })
        .await
        .unwrap_err();
        assert_eq!(err["code"], "missing_done");
    }
    let mut errors = 0;
    let frame = sse(&[json!({"type":"error","error":{"type":"overloaded_error"}})]);
    send(mock(200, frame).await, idle, |e| {
        assert!(matches!(e, Event::Error { .. }));
        errors += 1;
    })
    .await
    .unwrap();
    assert_eq!(errors, 1);
}

#[tokio::test]
async fn interrupted_stream_reports_the_latest_cumulative_usage() {
    let start = json!({"type":"message_start","message":{"usage":{
        "input_tokens":1200,"cache_read_input_tokens":300,"output_tokens":1
    }}});
    let delta = json!({"type":"message_delta","usage":{"output_tokens":9}});
    let error = json!({"type":"error","error":{"type":"overloaded_error"}});
    for (frames, output) in [(vec![start.clone()], 1), (vec![start, delta, error], 9)] {
        let mut events = Vec::new();
        let result = send(mock(200, sse(&frames)).await, Duration::from_secs(2), |e| {
            if !matches!(e, Event::Progress) {
                events.push(e);
            }
        })
        .await;
        if frames.len() == 1 {
            assert_eq!(result.unwrap_err()["code"], "missing_done");
        } else {
            result.unwrap();
            assert!(matches!(events.pop(), Some(Event::Error { .. })));
        }
        assert!(matches!(events.last(), Some(Event::Usage { usage })
            if usage["prompt_tokens"] == 1500
            && usage["completion_tokens"] == output
            && usage["total_tokens"] == 1500 + output));
    }
}

#[tokio::test]
async fn opaque_thinking_is_replayed_without_displaying_the_payload() {
    let frames = sse(&[
        json!({"type":"content_block_start","index":0,"content_block":{"type":"redacted_thinking"}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"data_delta","data":"opaque"}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"content_block_start","index":1,"content_block":{"type":"thinking","thinking":""}}),
        json!({"type":"content_block_delta","index":1,"delta":{"type":"signature_delta","signature":"signed"}}),
        json!({"type":"content_block_stop","index":1}),
        json!({"type":"content_block_start","index":2,"content_block":{"type":"text","text":""}}),
        json!({"type":"content_block_delta","index":2,"delta":{"type":"text_delta","text":"done"}}),
        json!({"type":"content_block_stop","index":2}),
        json!({"type":"message_delta","delta":{"stop_reason":"end_turn"}}),
        json!({"type":"message_stop"}),
    ]);
    let mut blocks = Vec::new();
    send(mock(200, frames).await, Duration::from_secs(1), |e| {
        if let Event::Block { block } = e {
            blocks.push(block)
        }
    })
    .await
    .unwrap();
    assert!(matches!(
        blocks.as_slice(),
        [
            Block::Continuation { .. },
            Block::Continuation { .. },
            Block::Text { .. }
        ]
    ));
    let mut req = input();
    req.messages.push(Message {
        role: "assistant".into(),
        blocks,
    });
    let body = messages::payload("minimax-m-plan", &req).unwrap();
    assert_eq!(
        body["messages"][1]["content"],
        json!([
            {"type":"redacted_thinking","data":"opaque"},
            {"type":"thinking","thinking":"","signature":"signed"},
            {"type":"text","text":"done"}
        ])
    );
}

fn tool_stream(initial: Value, delta: Option<&str>, stop: &str) -> String {
    let mut frames = vec![
        json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"a","name":"read","input":initial}}),
    ];
    if let Some(raw) = delta {
        frames.push(json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":raw}}));
    }
    frames.extend([
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"message_delta","delta":{"stop_reason":stop},"usage":{"output_tokens":7}}),
        json!({"type":"message_stop"}),
    ]);
    sse(&frames)
}

#[tokio::test]
async fn context_exhaustion_and_output_limit_explain_truncated_tool_input() {
    use pa_plugin_protocol::inference_error::StreamError;

    for reason in ["model_context_window_exceeded", "max_tokens"] {
        let body = tool_stream(json!({}), Some(r#"{"path":"#), reason);
        let mut events = Vec::new();
        send(mock(200, body).await, Duration::from_secs(2), |event| {
            if !matches!(event, Event::Progress) {
                events.push(event);
            }
        })
        .await
        .unwrap();
        assert_eq!(events.len(), 2);
        assert!(matches!(&events[0], Event::Usage { usage } if usage["completion_tokens"] == 7));
        if reason == "max_tokens" {
            assert!(matches!(&events[1], Event::Finish { reason } if reason == "length"));
        } else {
            assert!(matches!(
                events[1],
                Event::Error {
                    kind: StreamError::Context
                }
            ));
        }
    }
}

#[tokio::test]
async fn broken_tool_after_thinking_has_usage_but_never_commits_a_call() {
    let frames = sse(&[
        json!({"type":"message_start","message":{"usage":{"input_tokens":120}}}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":"Checking"}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"content_block_start","index":1,"content_block":{"type":"tool_use","name":"edit","id":"a","input":{}}}),
        json!({"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":r#"{"path":"#}}),
        json!({"type":"content_block_stop","index":1}),
        json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":247}}),
        json!({"type":"message_stop"}),
    ]);
    let mut output = None;
    let error = send(mock(200, frames).await, Duration::from_secs(2), |event| {
        assert!(!matches!(
            event,
            Event::Finish { .. }
                | Event::Block {
                    block: Block::ToolCall { .. }
                }
        ));
        if let Event::Usage { usage } = event {
            output = usage["completion_tokens"].as_u64();
        }
    })
    .await
    .unwrap_err();
    assert_eq!(error["code"], "invalid_tool_arguments");
    assert_eq!(output, Some(247));
}

#[tokio::test]
async fn new_tool_calls_require_complete_consistent_objects() {
    for (initial, delta, code) in [
        (json!({}), Some(r#"{"path":"#), "invalid_tool_arguments"),
        (json!({}), Some("[]"), "tool_arguments_must_be_object"),
        (
            json!({"path":"a"}),
            Some(r#"{"path":"b"}"#),
            "conflicting_tool_arguments",
        ),
        (json!([]), None, "tool_arguments_must_be_object"),
        (Value::Null, Some(""), "tool_arguments_must_be_object"),
    ] {
        let body = tool_stream(initial, delta, "tool_use");
        let err = send(mock(200, body).await, Duration::from_secs(2), |event| {
            assert!(matches!(event, Event::Progress | Event::Usage { .. }));
        })
        .await
        .unwrap_err();
        assert_eq!(err["code"], code);
    }
    for (initial, delta) in [
        (json!({}), Some("")),
        (json!({"path":"a"}), None),
        (json!({"path":"a"}), Some("")),
        (json!({"path":"a"}), Some(r#"{ "path": "a" }"#)),
    ] {
        let body = tool_stream(initial.clone(), delta, "tool_use");
        let mut calls = Vec::new();
        send(mock(200, body).await, Duration::from_secs(2), |event| {
            if let Event::Block {
                block: Block::ToolCall { arguments, .. },
            } = event
            {
                calls.push(arguments);
            }
        })
        .await
        .unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(serde_json::from_str::<Value>(&calls[0]).unwrap(), initial);
    }
}

#[test]
fn legacy_broken_calls_keep_raw_arguments_and_their_own_results() {
    let mut req = input();
    let bad = r#"{"path":"#;
    req.messages.push(Message {
        role: "assistant".into(),
        blocks: [("a", bad), ("b", r#"{"path":"ok"}"#), ("c", "[]")]
            .into_iter()
            .map(|(id, arguments)| Block::ToolCall {
                id: id.into(),
                name: "read".into(),
                arguments: arguments.into(),
            })
            .collect(),
    });
    for (id, content) in [
        ("a", "invalid_arguments_json"),
        ("b", "ok"),
        ("c", "wrong_type"),
    ] {
        req.messages.push(Message {
            role: "tool".into(),
            blocks: vec![Block::ToolResult {
                id: id.into(),
                content: content.into(),
            }],
        });
    }
    let body = messages::payload("minimax-m-plan", &req).unwrap();
    assert_eq!(
        body["messages"][1]["content"],
        json!([
            {"type":"tool_use","name":"read","id":"a","input":{"_pa_invalid_arguments":bad}},
            {"type":"tool_use","name":"read","id":"b","input":{"path":"ok"}},
            {"type":"tool_use","name":"read","id":"c","input":{"_pa_invalid_arguments":"[]"}},
        ])
    );
    assert_eq!(
        body["messages"][2]["content"],
        json!([
            {"type":"tool_result","tool_use_id":"a","content":"invalid_arguments_json"},
            {"type":"tool_result","tool_use_id":"b","content":"ok"},
            {"type":"tool_result","tool_use_id":"c","content":"wrong_type"},
        ])
    );
}
