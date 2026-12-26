use super::*;
use axum::{
    Json, Router,
    http::{HeaderMap, StatusCode},
    routing::post,
};

fn request() -> InferenceRequest {
    serde_json::from_value(json!({
        "model":"test","max_output_tokens":512,"reasoning_effort":"high",
        "tools":[{"name":"read","description":"Read file","parameters":{"type":"object"}}],
        "messages":[
            {"role":"system","blocks":[{"type":"text","text":"System"}]},
            {"role":"user","blocks":[{"type":"text","text":"Check"},
                {"type":"image","media_type":"image/png","data_base64":"eA=="}]}
        ]
    }))
    .unwrap()
}

fn sse(events: &[Value]) -> String {
    events
        .iter()
        .map(|event| format!("data: {event}\r\n\r\n"))
        .collect()
}

async fn mock(status: StatusCode, body: String) -> (Result<(), &'static str>, Vec<Value>) {
    let app = Router::new().route(
        "/responses",
        post(
            move |headers: HeaderMap, Json(payload): Json<Value>| async move {
                assert_eq!(headers["authorization"], "Bearer test");
                assert_eq!(headers["chatgpt-account-id"], "abc");
                assert_eq!(headers["accept"], "text/event-stream");
                assert_eq!(payload["instructions"], "System");
                assert_eq!(
                    payload["input"][0]["content"][1]["image_url"],
                    "data:image/png;base64,eA=="
                );
                assert_eq!(payload["tools"][0]["name"], "read");
                assert_eq!(payload["reasoning"]["effort"], "high");
                assert_eq!(payload["store"], false);
                assert_eq!(payload["stream"], true);
                assert!(payload.get("max_output_tokens").is_none());
                (status, body)
            },
        ),
    );
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let url = format!("http://{}/responses", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let client = Client::builder().no_proxy().build().unwrap();
    let builder = authorize(
        client.post(url),
        &Credentials {
            access_token: "test".into(),
            account_id: "abc".into(),
        },
    );
    let mut events = Vec::new();
    let result = send(builder, &request(), |event| {
        if !matches!(event, Event::Progress) {
            events.push(json!(event));
        }
    })
    .await;
    (result, events)
}

#[tokio::test]
async fn stream_and_terminal_snapshot_replay_one_call() {
    let reasoning = json!({"id":"r1","type":"reasoning","encrypted_content":"cipher",
        "summary":[{"type":"summary_text","text":"Check files"}]});
    let message = json!({"type":"message","content":[{"type":"output_text","text":"Inspecting"}]});
    let call = json!({"type":"function_call","call_id":"pair","name":"read","arguments":"{}"});
    let (result, events) = mock(StatusCode::OK, sse(&[
        json!({"type":"response.reasoning_summary_text.delta","output_index":0,"delta":"Check files"}),
        json!({"type":"response.output_item.done","output_index":0,"item":reasoning}),
        json!({"type":"response.output_text.delta","output_index":1,"delta":"Inspect"}),
        json!({"type":"response.output_text.done","output_index":1,"text":"Inspecting"}),
        json!({"type":"response.output_item.done","output_index":1,"item":message}),
        json!({"type":"response.output_item.added","output_index":2,"item":{"type":"function_call","call_id":"pair","name":"read","arguments":""}}),
        json!({"type":"response.function_call_arguments.done","output_index":2,"arguments":"{}"}),
        json!({"type":"response.output_item.done","output_index":2,"item":call}),
        json!({"type":"response.completed","response":{"output":[reasoning,message,call],"usage":{
            "input_tokens":42,"output_tokens":8,"total_tokens":50,"input_tokens_details":{"cached_tokens":35},
            "output_tokens_details":{"reasoning_tokens":3}
        }}})
    ]) + "data: [DONE]\n\n").await;
    assert_eq!(result, Ok(()));
    assert_eq!(events.len(), 7);
    assert_eq!(events[0]["block"]["text"], "Check files");
    assert_eq!(events[1]["block"]["data"], reasoning);
    assert_eq!(events[2]["block"]["text"], "Inspect");
    assert_eq!(events[3]["block"]["text"], "ing");
    assert_eq!(events[4]["block"]["id"], "pair");
    assert_eq!(
        events[5]["usage"],
        json!({"prompt_tokens":42,"completion_tokens":8,"total_tokens":50,
        "prompt_tokens_details":{"cached_tokens":35},"completion_tokens_details":{"reasoning_tokens":3}})
    );
    assert_eq!(events[6]["reason"], "tool_calls");

    let mut follow = request();
    follow.messages.push(
        serde_json::from_value(json!({"role":"assistant",
        "blocks":events[..5].iter().map(|e|&e["block"]).collect::<Vec<_>>()}))
        .unwrap(),
    );
    follow.messages.push(
        serde_json::from_value(json!({"role":"tool","blocks":[
            {"type":"tool_result","id":"pair","content":"done"},
            {"type":"image","media_type":"image/png","data_base64":"eA=="}
        ]}))
        .unwrap(),
    );
    let body = payload(&follow).unwrap();
    assert_eq!(body["input"][1], reasoning);
    assert_eq!(body["input"][4], call);
    assert_eq!(
        body["input"][5],
        json!({"type":"function_call_output","call_id":"pair","output":"done"})
    );
    assert_eq!(body["input"][6]["role"], "user");
}

#[tokio::test]
async fn replay_commentary_and_keep_partial_calls_out() {
    let (result,events) = mock(StatusCode::OK,sse(&[
        json!({"type":"response.completed","response":{"output":[
            {"type":"message","phase":"commentary","content":[{"type":"output_text","text":"Checking"}]},
            {"type":"function_call","call_id":"next","name":"read","arguments":"{}"}
        ]}})
    ])).await;
    assert_eq!(result, Ok(()));
    let mut follow = request();
    follow.messages.push(
        serde_json::from_value(json!({"role":"assistant",
        "blocks":events[..3].iter().map(|e|&e["block"]).collect::<Vec<_>>()}))
        .unwrap(),
    );
    let body = payload(&follow).unwrap();
    assert_eq!(body["input"][1]["phase"], "commentary");
    assert_eq!(body["input"][2]["call_id"], "next");
    let (result, events) = mock(
        StatusCode::OK,
        sse(&[
            json!({"type":"response.output_item.added","item":{
            "type":"function_call","call_id":"next","name":"read","arguments":"{}"}}),
            json!({"type":"response.completed","response":{"output":[]}}),
        ]),
    )
    .await;
    assert_eq!(result, Err("missing_done"));
    assert!(events.is_empty());
}

#[tokio::test]
async fn only_pre_stream_401_can_refresh_and_retry() {
    let (result, events) = mock(StatusCode::UNAUTHORIZED, "private".into()).await;
    assert_eq!(result, Err("oauth_unauthorized"));
    assert!(events.is_empty());
    let (result, events) = mock(StatusCode::OK,sse(&[
        json!({"type":"response.failed","response":{"error":{"code":"server_error","message":"private"}}}),
    ])).await;
    assert_eq!(result, Ok(()));
    assert_eq!(events, vec![json!({"type":"error","kind":"server"})]);
    let (result, events) = mock(
        StatusCode::TOO_MANY_REQUESTS,
        json!({"error":{"type":"usage_limit_reached"}}).to_string(),
    )
    .await;
    assert_eq!(result, Ok(()));
    assert_eq!(events, vec![json!({"type":"error","kind":"quota"})]);
}

#[tokio::test]
async fn partial_call_never_finishes_successfully() {
    let added = json!({"type":"response.output_item.added","output_index":0,"item":{
        "type":"function_call","call_id":"pair","name":"read","arguments":""}});
    let (result, events) = mock(
        StatusCode::OK,
        sse(&[
            added.clone(),
            json!({"type":"response.function_call_arguments.delta","output_index":0,"delta":"{"}),
        ]),
    )
    .await;
    assert_eq!(result, Err("missing_done"));
    assert!(events.is_empty());
    let (result,events) = mock(StatusCode::OK,sse(&[added,json!({"type":"response.incomplete","response":{"incomplete_details":{"reason":"max_output_tokens"}}})])).await;
    assert_eq!(result, Ok(()));
    assert_eq!(events, vec![json!({"type":"finish","reason":"length"})]);
}

#[test]
fn catalog_uses_reported_capabilities() {
    let result = catalog(&json!({"models":[
        {"slug":"test","context_window":200000,"input_modalities":["text","image"],
            "supported_reasoning_levels":[{"effort":"low"},"high","other","low"]},
        {"id":"new"},{"slug":"hidden","visibility":"hide"},
        {"id":"lite","use_responses_lite":true}
    ]}))
    .unwrap();
    assert_eq!(
        result,
        json!({"models":[{"id":"test","context_window":200000,
        "supports_image_input":true,"thinking_levels":["low","high"]},{"id":"new"}]})
    );
    assert_eq!(
        catalog(&json!({"models":[{"id":"lite","use_responses_lite":true}]})),
        Err("oauth_models_empty")
    );
    assert_eq!(
        catalog(&json!({"models":[{"id":"hidden","visibility":"hide"}]})).unwrap(),
        json!({"models":[{"id":"hidden"}]})
    );
}

#[tokio::test]
async fn late_message_phase_cannot_attach_to_a_subsequent_tool_call() {
    let call = json!({"type":"function_call","call_id":"id","name":"read","arguments":"{}"});
    let (result, events) = mock(StatusCode::OK, sse(&[
        json!({"type":"response.output_text.delta","output_index":0,"delta":"Checking"}),
        json!({"type":"response.output_item.done","output_index":1,"item":call}),
        json!({"type":"response.completed","response":{"output":[
            {"type":"message","phase":"commentary","content":[{"type":"output_text","text":"Checking"}]},call
        ]}}),
    ])).await;
    assert_eq!(result, Ok(()));
    let blocks: Vec<_> = events.iter().filter_map(|e| e.get("block")).collect();
    let mut follow = request();
    follow
        .messages
        .push(serde_json::from_value(json!({"role":"assistant","blocks":blocks})).unwrap());
    let body = payload(&follow).unwrap();
    assert_eq!(body["input"][1]["role"], "assistant");
    assert_eq!(body["input"][2], call);
}
