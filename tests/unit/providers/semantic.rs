//! Exercise the real preset process against the same HTTP exchange as the
//! built-in client. A completed tool result from the previous step is replayed.
use super::*;
use axum::{Json, Router, body::Body, routing::post};
use futures_util::stream;

#[path = "subscription.rs"]
mod subscription;

async fn fixture(sse: String, keep_open: bool) -> (ChatClient, Value, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = ChatClient::new(
        ProviderConfig {
            profile: Profile::DeepSeek,
            base_url: format!("http://{}/v1", listener.local_addr().unwrap()),
            thinking: Some(true),
            reasoning_effort: Some("max".into()),
            max_output_tokens: 3072,
            total_timeout_ms: 30_000,
            ..Default::default()
        },
        "fixture-key".into(),
    )
    .unwrap()
    .use_deepseek_plugin(true)
    .unwrap();
    let request = client
        .build_request(
            &[
                json!({"role":"user","content":"Read both notes"}),
                json!({"role":"assistant","content":null,"reasoning_content":"Start with A",
                    "tool_calls":[{"type":"function","id":"first",
                        "function":{"name":"read","arguments":"{\"name\":\"A\"}"}}]}),
                json!({"role":"tool","tool_call_id":"first","content":"Note A"}),
            ],
            &[json!({"type":"function","function":{"name":"read","parameters":{"type":"object"}}})],
        )
        .unwrap();
    let server = serve_expected(listener, request.clone(), sse, keep_open);
    (client, request, server)
}

fn serve_expected(
    listener: tokio::net::TcpListener,
    expected: Value,
    sse: String,
    keep_open: bool,
) -> tokio::task::JoinHandle<()> {
    let app = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(actual): Json<Value>| async move {
            assert_eq!(actual, expected);
            let body = if keep_open {
                let first = stream::iter([Ok::<_, std::io::Error>(sse)]);
                Body::from_stream(first.chain(stream::pending()))
            } else {
                Body::from(sse)
            };
            ([("content-type", "text/event-stream")], body)
        }),
    );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() })
}

#[tokio::test]
async fn mixed_history_only_fills_missing_reasoning_when_required() {
    // A plain reply from a previous model precedes a DeepSeek tool call.
    let history = [
        json!({"role":"user","content":"Start"}),
        json!({"role":"assistant","content":"Ready"}),
        json!({"role":"user","content":"Read A"}),
        json!({"role":"assistant","content":null,"reasoning_content":" \nkeep 原文\t ",
            "tool_calls":[{"id":"a","type":"function","function":{"name":"read","arguments":"{}"}}]}),
        json!({"role":"tool","tool_call_id":"a","content":"Note A"}),
    ];
    let tools =
        [json!({"type":"function","function":{"name":"read","parameters":{"type":"object"}}})];
    let reply = json!({"choices":[{"index":0,"delta":{"content":"ok"},"finish_reason":"stop"}]});
    for (thinking, effort, reset) in [
        (None, None, true),
        (Some(false), None, false),
        (None, Some("none"), false),
    ] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let config = ProviderConfig {
            profile: Profile::DeepSeek,
            base_url: format!("http://{}/v1", listener.local_addr().unwrap()),
            model: "deepseek-test".into(),
            max_output_tokens: 4096,
            thinking,
            reasoning_effort: effort.map(str::to_owned),
            ..Default::default()
        };
        let client = ChatClient::new(config.clone(), "fixture-key".into()).unwrap();
        let preset = client.clone().use_deepseek_plugin(true).unwrap();
        // Pin the HTTP shape independently of both projection paths.
        let mut expected = json!({"model":"deepseek-test","messages":history,"max_tokens":4096,
            "stream":true,"n":1,"stream_options":{"include_usage":true},"tools":tools,"tool_choice":"auto"});
        if reset {
            // Sending an uncorrected body cannot silently trigger a reset.
            let error = preset
                .complete_with_admission(
                    expected.clone(),
                    CancellationToken::new(),
                    None,
                    Some(&|| panic!("incompatible history reached admission")),
                )
                .await
                .err()
                .unwrap();
            assert_eq!(error.code(), "incompatible_history_missing_reasoning");
            expected["messages"][1]["reasoning_content"] = json!("");
        }
        if thinking == Some(false) {
            expected["thinking"] = json!({"type":"disabled"});
        }
        if let Some(effort) = effort {
            expected["reasoning_effort"] = json!(effort);
        }
        let body = build_request_with_fallback(&config, &history, &tools, reset).unwrap();
        assert_eq!(body, expected);
        let sse = format!("data: {reply}\n\ndata: [DONE]\n\n");
        let server = serve_expected(listener, expected, sse, false);
        for route in [client, preset] {
            route
                .complete(body.clone(), CancellationToken::new(), None)
                .await
                .unwrap();
        }
        server.abort();
    }
}

#[tokio::test]
async fn preset_matches_builtin_tool_continuation_usage_and_metadata() {
    let start = json!({"id":"reply","choices":[{"index":0,"logprobs":null,
        "delta":{"role":"assistant","reasoning_content":"Then B","trace":"step",
            "tool_calls":[{"index":0,"id":"second","type":"function","extra":1,
                "function":{"name":"read","arguments":"{\"name\":"}}]}}]});
    let finish = json!({"choices":[{"index":0,"finish_reason":"tool_calls",
        "delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"B\"}"}}]}}]});
    let usage = json!({"choices":[],"usage":{"total_tokens":17,"prompt_cache_hit_tokens":0}});
    let sse = format!("data: {start}\n\ndata: {finish}\n\ndata: {usage}\n\ndata: [DONE]\n\n");
    // A keep-alive gateway need not close the HTTP stream after the terminal event.
    let (client, request, server) = fixture(sse, true).await;
    let builtin = client.clone().use_deepseek_plugin(false).unwrap();
    let expected = builtin
        .complete(request.clone(), CancellationToken::new(), None)
        .await
        .unwrap();
    let actual = client
        .complete(request, CancellationToken::new(), None)
        .await
        .unwrap();
    server.abort();
    assert_eq!(json!(actual), json!(expected));
    assert_eq!(actual.message["reasoning_content"], "Then B");
    assert_eq!(
        actual.message["tool_calls"][0]["function"]["arguments"],
        r#"{"name":"B"}"#
    );
    assert_eq!(actual.usage.unwrap()["total_tokens"], 17);
    assert_eq!(actual.metadata["tools"]["0"]["extra"], 1);
}

#[tokio::test]
async fn preset_incomplete_tool_calls_remain_audit_only() {
    for (finish, end, code) in [
        (json!("tool_calls"), "", "missing_done"),
        (Value::Null, "data: [DONE]\n\n", "missing_finish"),
    ] {
        let chunk = json!({"choices":[{"index":0,"finish_reason":finish,
            "delta":{"tool_calls":[{"index":0,"id":"second","type":"function",
                "function":{"name":"read","arguments":"{}"}}]}}],"usage":null});
        let (client, request, server) = fixture(format!("data: {chunk}\n\n{end}"), false).await;
        let err = client
            .complete(request, CancellationToken::new(), None)
            .await
            .err()
            .unwrap();
        server.abort();
        assert_eq!(err.code(), code);
        let partial = err.partial().unwrap();
        assert_eq!(partial["audit_only"], true);
        assert_eq!(partial["message"]["tool_calls"][0]["id"], "second");
        assert_eq!(partial["metadata"]["usage_state"], "null");
    }
}

#[tokio::test]
async fn stream_errors_after_text_preserve_retry_policy_without_supplier_messages() {
    for (code, retry) in [
        ("rate_limit_error", RetryPolicy::Bounded),
        ("insufficient_quota", RetryPolicy::Never),
    ] {
        let delta = json!({"choices":[{"index":0,"delta":{"content":"partial"}}]});
        let failure = json!({"error":{"type":code,"message":"private supplier detail"}});
        let sse = format!("data: {delta}\n\nevent: error\ndata: {failure}\n\n");
        let (preset, request, server) = fixture(sse, false).await;
        let builtin = preset.clone().use_deepseek_plugin(false).unwrap();
        for client in [builtin, preset] {
            let err = client
                .complete(request.clone(), CancellationToken::new(), None)
                .await
                .err()
                .unwrap();
            assert_eq!(err.http_status(), None);
            assert_eq!(err.code(), "provider_rate_limit");
            assert_eq!(err.retry_policy(), retry);
            let partial = err.partial().unwrap();
            assert_eq!(partial["message"]["content"], "partial");
            assert!(!format!("{err:?} {partial}").contains("private supplier detail"));
        }
        server.abort();
    }
}

#[tokio::test]
async fn preset_cancel_or_deadline_after_preview_preserves_audit_only_text() {
    for code in ["cancelled", "total_deadline"] {
        let chunk = json!({"choices":[{"index":0,"delta":{"content":"partial"}}]});
        let (client, request, server) = fixture(format!("data: {chunk}\n\n"), true).await;
        let cancel = CancellationToken::new();
        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        let (result, ()) =
            tokio::join!(client.complete(request, cancel.clone(), Some(tx)), async {
                let preview = tokio::time::timeout(Duration::from_secs(5), rx.recv())
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(preview["message"]["content"], "partial");
                if code == "cancelled" {
                    cancel.cancel();
                } else {
                    // Advance Core's clock only after actual IPC and HTTP delivery.
                    tokio::time::pause();
                    tokio::time::advance(Duration::from_secs(31)).await;
                    tokio::time::resume();
                }
            });
        server.abort();
        let err = result.err().unwrap();
        assert_eq!(err.code(), code);
        let partial = err.partial().unwrap();
        assert_eq!(partial["audit_only"], true);
        assert_eq!(partial["message"]["content"], "partial");
    }
}
