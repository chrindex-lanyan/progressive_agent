//! Local fake-endpoint protocol checks for `pa-provider-deepseek`; no real account calls.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, Uri};
use axum::response::Response;
use axum::routing::post;
use base64::Engine;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::process::Command;

const SECRET: &str = "local-test-key-not-for-logs";

type RecordedRequest = (String, Value, Option<String>);
type MockResponder =
    Arc<dyn Fn(Value) -> (StatusCode, Vec<(&'static str, &'static str)>, Vec<u8>) + Send + Sync>;

struct MockServer {
    url: String,
    requests: Arc<Mutex<Vec<RecordedRequest>>>,
    shutdown: Option<tokio::sync::oneshot::Sender<()>>,
}

impl Drop for MockServer {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
    }
}

async fn start_mock_server<F>(handler: F) -> MockServer
where
    F: Fn(Value) -> (StatusCode, Vec<(&'static str, &'static str)>, Vec<u8>)
        + Send
        + Sync
        + 'static,
{
    let requests = Arc::new(Mutex::new(Vec::<RecordedRequest>::new()));
    let state = (Arc::clone(&requests), Arc::new(handler) as MockResponder);
    let app = Router::new()
        .fallback(post(
            |State((recorded, responder)): State<(
                Arc<Mutex<Vec<RecordedRequest>>>,
                MockResponder,
            )>,
             uri: Uri,
             headers: HeaderMap,
             body: Bytes| async move {
                let parsed: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                let auth = headers
                    .get("authorization")
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_owned);
                recorded.lock().expect("recorded requests lock").push((
                    uri.path().to_owned(),
                    parsed.clone(),
                    auth,
                ));
                let (status, resp_headers, payload) = responder(parsed);
                let mut builder = Response::builder().status(status);
                for (name, value) in resp_headers {
                    builder = builder.header(
                        HeaderName::from_static(name),
                        HeaderValue::from_static(value),
                    );
                }
                builder
                    .body(axum::body::Body::from(payload))
                    .expect("valid response")
            },
        ))
        .with_state(state);

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock server");
    let addr = listener.local_addr().expect("mock server addr");
    let (tx, rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app)
            .with_graceful_shutdown(async {
                let _ = rx.await;
            })
            .await;
    });
    MockServer {
        url: format!("http://{addr}"),
        requests,
        shutdown: Some(tx),
    }
}

async fn run_stdio(frames: &[Value]) -> (i32, Vec<Value>, String, String) {
    let mut input = Vec::new();
    for frame in frames {
        input.extend_from_slice(
            serde_json::to_string(frame)
                .expect("serialize frame")
                .as_bytes(),
        );
        input.push(b'\n');
    }
    run_stdio_bytes(input).await
}

async fn run_stdio_bytes(input: Vec<u8>) -> (i32, Vec<Value>, String, String) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_pa-provider-deepseek"))
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn pa-provider-deepseek");
    let mut stdin = child.stdin.take().expect("child stdin");
    // The plugin may reject an oversized frame and exit before consuming all
    // stdin, so a broken-pipe write error is expected and reported via output.
    let _ = stdin.write_all(&input).await;
    drop(stdin);
    let output = child.wait_with_output().await.expect("wait child");
    let code = output.status.code().unwrap_or(-1);
    let stdout = String::from_utf8(output.stdout).expect("utf8 stdout");
    let stderr = String::from_utf8(output.stderr).expect("utf8 stderr");
    let parsed = stdout
        .lines()
        .filter(|line| !line.is_empty())
        .map(|line| serde_json::from_str::<Value>(line).expect("json frame"))
        .collect();
    (code, parsed, stdout, stderr)
}

async fn stdio_call(method: &str, params: Value) -> (i32, Vec<Value>, String, String) {
    run_stdio(&[
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocol_version": 1}}),
        json!({"jsonrpc": "2.0", "id": 2, "method": method, "params": params}),
    ])
    .await
}

#[tokio::test]
async fn credentialed_https_proxy_is_rejected_before_connect_or_proxy_auth() {
    let proxy = TcpListener::bind("127.0.0.1:0").await.expect("bind proxy");
    let port = proxy.local_addr().expect("proxy addr").port();
    for (method, extra) in [
        ("web.search", json!({"queries": ["evidence"]})),
        ("web.extract", json!({"url":"https://example.org/doc"})),
        ("provider.complete", json!({"body": {"stream": true}})),
    ] {
        let mut params = json!({
            "endpoint": "https://example.invalid/v1/tools/search",
            "api_key": SECRET,
            "proxy": format!("https://fake-user:fake-password@127.0.0.1:{port}"),
            "connect_timeout_ms": 100,
            "idle_timeout_ms": 100,
        });
        for (k, v) in extra.as_object().expect("extra object") {
            params[k] = v.clone();
        }
        let (code, frames, stdout, stderr) = stdio_call(method, params).await;
        assert_eq!(code, 1);
        assert_eq!(
            frames.last().expect("error frame")["error"]["message"],
            "unsupported_proxy_scheme"
        );
        assert!(!stdout.contains("fake-password"));
        assert!(!stderr.contains("fake-password"));
        assert!(
            tokio::time::timeout(Duration::from_millis(100), proxy.accept())
                .await
                .is_err(),
            "proxy must not receive any TCP connection"
        );
    }
}

#[tokio::test]
async fn extract_sends_only_the_reviewed_url_and_preserves_the_original_source() {
    let server = start_mock_server(|_| {
        let page = json!({"title":"资料","content":"# 标题\n正文","url":"https://other.example/"});
        (StatusCode::OK, vec![], page.to_string().into_bytes())
    })
    .await;
    let url = "https://example.org/说明?lang=zh";
    let (code, frames, stdout, stderr) = stdio_call(
        "web.extract",
        json!({
            "endpoint":format!("{}/v1/tools/fetch",server.url),
            "api_key":SECRET,"url":url,
        }),
    )
    .await;
    assert_eq!(code, 0);
    assert_eq!(
        frames[1]["result"],
        json!({
            "url":url,"title":"资料","content":"# 标题\n正文","provider":"deepseek","untrusted":true,"truncated":false,
        })
    );
    assert_eq!(
        *server.requests.lock().unwrap(),
        vec![(
            "/v1/tools/fetch".to_owned(),
            json!({"url":url}),
            Some(format!("Bearer {SECRET}"))
        )]
    );
    assert!(!stdout.contains(SECRET) && !stderr.contains(SECRET));
}

#[tokio::test]
async fn extract_clips_unicode_and_rejects_bad_urls_and_unusable_pages() {
    let server = start_mock_server(|req| {
        let page = match req["url"].as_str() {
            Some("https://example.org/invalid") => json!({"content":["private detail"]}),
            Some("https://example.org/empty") => json!({"title":"","content":"  "}),
            Some("https://example.org/missing") => {
                return (StatusCode::NOT_FOUND, vec![], b"private detail".to_vec());
            }
            _ => json!({"title":"题".repeat(301),"content":"📝".repeat(32_769)}),
        };
        (StatusCode::OK, vec![], page.to_string().into_bytes())
    })
    .await;
    let endpoint = format!("{}/v1/tools/fetch", server.url);
    let prefix = "https://example.org/";
    let url = format!("{prefix}{}", "文".repeat(8192 - prefix.len()));
    let (code, frames, _, _) = stdio_call(
        "web.extract",
        json!({"endpoint":endpoint,"api_key":SECRET,"url":url}),
    )
    .await;
    assert_eq!(code, 0);
    let page = &frames[1]["result"];
    assert_eq!(page["title"], "题".repeat(300));
    assert_eq!(page["content"], "📝".repeat(32_768));
    assert_eq!(page["truncated"], true);
    for (input, expected) in [
        ("file:///local/file", "invalid_extract_request"),
        ("https://user:pw@example.org/", "invalid_extract_request"),
        (&format!("{url}a"), "invalid_extract_request"),
        ("https://example.org/invalid", "invalid_extract_response"),
        ("https://example.org/empty", "invalid_extract_response"),
        ("https://example.org/missing", "http_status"),
    ] {
        let (code, frames, stdout, stderr) = stdio_call(
            "web.extract",
            json!({"endpoint":endpoint,"api_key":SECRET,"url":input}),
        )
        .await;
        assert_eq!(code, 1);
        assert_eq!(frames[1]["error"]["message"], expected);
        assert!(!stdout.contains("private detail") && !stderr.contains("private detail"));
    }
    assert_eq!(server.requests.lock().unwrap().len(), 4);
}

#[tokio::test]
async fn search_normalizes_sources_and_deduplicates_queries_and_urls() {
    let server = start_mock_server(|_| {
        let payload = serde_json::to_vec(&json!({
            "results": [
                {"url": "https://example.org/article?q=1", "title": "资料", "summary": "结论", "snippet": "", "date": null},
                {"url": "javascript:alert(1)", "title": "unsafe"},
                {"url": "https://example.org/article?q=1", "title": "duplicate"},
            ]
        }))
        .expect("serialize");
        (StatusCode::OK, vec![], payload)
    })
    .await;

    let (code, frames, stdout, stderr) = stdio_call(
        "web.search",
        json!({
            "endpoint": format!("{}/v1/tools/search", server.url),
            "api_key": SECRET,
            "queries": ["问题", "问题", "related"],
            "count": 3,
        }),
    )
    .await;
    assert_eq!(code, 0, "stdout: {stdout}");
    let recorded = server.requests.lock().expect("lock").clone();
    assert_eq!(recorded.len(), 2);
    assert!(
        recorded
            .iter()
            .all(|(_, _, auth)| auth.as_deref() == Some(&format!("Bearer {SECRET}")))
    );
    assert!(
        recorded
            .iter()
            .all(|(_, body, _)| body["need_content"] == Value::Bool(false))
    );
    let report = &frames.last().expect("result frame")["result"];
    assert_eq!(report["results"].as_array().expect("results").len(), 1);
    assert_eq!(report["results"][0]["title"], "资料");
    assert_eq!(report["results"][0]["publishedAt"], Value::Null);
    assert_eq!(report["untrusted"], Value::Bool(true));
    assert_eq!(report["truncated"], Value::Bool(true));
    assert_eq!(report["queries"], json!(["问题", "related"]));
    assert!(!stdout.contains(SECRET));
    assert!(!stderr.contains(SECRET));
}

#[tokio::test]
async fn search_result_limit_and_unicode_truncation() {
    let body = json!({
        "results": (0..4)
            .map(|i| json!({
                "url": format!("https://example.org/{i}"),
                "title": "长".repeat(400),
                "summary": "字".repeat(2000),
            }))
            .collect::<Vec<_>>()
    });
    let payload = serde_json::to_vec(&body).expect("serialize");
    let server = start_mock_server(move |_| (StatusCode::OK, vec![], payload.clone())).await;

    let (code, frames, _, _) = stdio_call(
        "web.search",
        json!({
            "endpoint": server.url,
            "api_key": SECRET,
            "queries": ["query"],
            "count": 2,
        }),
    )
    .await;
    assert_eq!(code, 0);
    let report = &frames.last().expect("result frame")["result"];
    assert_eq!(report["results"].as_array().expect("results").len(), 2);
    assert_eq!(
        report["results"][0]["summary"]
            .as_str()
            .expect("summary")
            .chars()
            .count(),
        1500
    );
    assert_eq!(
        report["results"][0]["title"]
            .as_str()
            .expect("title")
            .chars()
            .count(),
        300
    );
    assert_eq!(report["truncated"], Value::Bool(true));
}

#[tokio::test]
async fn multi_query_limit_preserves_sources_from_different_queries() {
    let server = start_mock_server(|body| {
        let query = body["query"].as_str().unwrap_or("");
        let payload = serde_json::to_vec(&json!({
            "results": (0..3)
                .map(|i| json!({"url": format!("https://example.org/{query}/{i}")}))
                .collect::<Vec<_>>()
        }))
        .expect("serialize");
        (StatusCode::OK, vec![], payload)
    })
    .await;

    let (code, frames, _, _) = stdio_call(
        "web.search",
        json!({
            "endpoint": server.url,
            "api_key": SECRET,
            "queries": ["first", "second"],
            "count": 2,
        }),
    )
    .await;
    assert_eq!(code, 0);
    assert_eq!(server.requests.lock().expect("lock").len(), 2);
    let report = &frames.last().expect("result frame")["result"];
    let urls: Vec<&str> = report["results"]
        .as_array()
        .expect("results")
        .iter()
        .map(|row| row["url"].as_str().expect("url"))
        .collect();
    assert_eq!(
        urls,
        vec![
            "https://example.org/first/0",
            "https://example.org/second/0"
        ]
    );
    assert_eq!(report["truncated"], Value::Bool(true));
}

#[tokio::test]
async fn empty_search_is_success_and_malformed_response_is_failure() {
    for (payload, success) in [
        (br#"{"results":[]}"#.to_vec(), true),
        (br#"{"results":{}}"#.to_vec(), false),
        (b"broken".to_vec(), false),
    ] {
        let server = start_mock_server(move |_| (StatusCode::OK, vec![], payload.clone())).await;
        let (code, frames, _, _) = stdio_call(
            "web.search",
            json!({
                "endpoint": server.url,
                "api_key": SECRET,
                "queries": ["query"],
            }),
        )
        .await;
        assert_eq!(code == 0, success);
        if success {
            assert_eq!(
                frames.last().expect("frame")["result"]["results"],
                json!([])
            );
        } else {
            assert_eq!(
                frames.last().expect("frame")["error"]["data"]["code"],
                "invalid_search_response"
            );
        }
    }
}

#[tokio::test]
async fn redirect_and_http_error_are_not_followed_or_echoed() {
    for status in [
        StatusCode::FOUND,
        StatusCode::UNAUTHORIZED,
        StatusCode::PAYMENT_REQUIRED,
        StatusCode::TOO_MANY_REQUESTS,
        StatusCode::INTERNAL_SERVER_ERROR,
    ] {
        let server = start_mock_server(move |_| {
            (
                status,
                vec![("location", "http://127.0.0.1:1/leak")],
                SECRET.as_bytes().to_vec(),
            )
        })
        .await;
        let (code, frames, stdout, stderr) = stdio_call(
            "web.search",
            json!({
                "endpoint": server.url,
                "api_key": SECRET,
                "queries": ["query"],
            }),
        )
        .await;
        assert_eq!(code, 1);
        assert_eq!(server.requests.lock().expect("lock").len(), 1);
        assert_eq!(
            frames.last().expect("frame")["error"]["data"]["http_status"],
            status.as_u16()
        );
        assert!(!stdout.contains(SECRET));
        assert!(!stderr.contains(SECRET));
    }
}

#[tokio::test]
async fn model_stream_is_forwarded_exactly_for_core_protocol_validation() {
    let data = b"data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hello\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n".to_vec();
    let expected = data.clone();
    let server = start_mock_server(move |_| {
        (
            StatusCode::OK,
            vec![("content-type", "text/event-stream")],
            data.clone(),
        )
    })
    .await;

    let (code, frames, stdout, _) = stdio_call(
        "provider.complete",
        json!({
            "endpoint": format!("{}/chat/completions", server.url),
            "api_key": SECRET,
            "body": {"model": "test", "stream": true, "messages": []},
        }),
    )
    .await;
    assert_eq!(code, 0, "stdout: {stdout}");
    assert!(frames[0]["result"].get("provider_version").is_none());
    let mut combined = Vec::new();
    for frame in &frames {
        if frame.get("method").and_then(Value::as_str) == Some("provider.stream") {
            let b64 = frame["params"]["data"].as_str().expect("base64 chunk");
            let decoded = base64::engine::general_purpose::STANDARD
                .decode(b64)
                .expect("valid base64");
            combined.extend_from_slice(&decoded);
        }
    }
    assert_eq!(combined, expected);
    assert_eq!(
        frames.last().expect("final frame")["result"]["stream_end"],
        Value::Bool(true)
    );
    assert_eq!(
        server.requests.lock().expect("lock")[0].0,
        "/chat/completions"
    );
}

async fn infer(versions: Value, params: Value) -> (i32, Vec<Value>, String, String) {
    run_stdio(&[
        json!({"jsonrpc":"2.0", "id":1, "method":"initialize",
            "params":{"protocol_version":1, "provider_versions":versions}}),
        json!({"jsonrpc":"2.0", "id":7, "method":"provider.infer", "params":params}),
    ])
    .await
}

#[tokio::test]
async fn inference_requires_an_agreed_version() {
    let (code, frames, _, _) = infer(json!([2]), json!({})).await;
    assert_eq!(code, 1);
    assert!(frames[0]["result"].get("provider_version").is_none());
    assert_eq!(
        frames[0]["result"]["capabilities"],
        json!(["provider.complete", "web.search", "web.extract"])
    );
    assert_eq!(frames[1]["error"]["message"], "unknown_method");
}

#[tokio::test]
async fn semantic_inference_projects_the_request_and_emits_ordered_events() {
    let delta = json!({
        "role":"assistant", "reasoning_content":"plan", "content":"checking",
        "tool_calls":[{"index":0, "id":"t1", "type":"function",
            "function":{"name":"lookup","arguments":"{}"}}]
    });
    let payload = format!(
        "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
        json!({"id":"r", "choices":[{"index":0,"delta":delta,"finish_reason":"tool_calls",
            "extra":"preserved"}],"usage":null}),
        json!({"choices":[],"usage":{"total_tokens":21}}),
    );
    let server =
        start_mock_server(move |_| (StatusCode::OK, vec![], payload.clone().into_bytes())).await;
    let messages = json!([{"role":"user","content":"hello"}]);
    let tools =
        json!([{"type":"function","function":{"name":"lookup","parameters":{"type":"object"}}}]);
    let (code, frames, stdout, stderr) = infer(
        json!([2, 1]),
        json!({
            "endpoint":server.url, "api_key":SECRET,
            "request":{"model":"deepseek-test", "messages":messages, "max_output_tokens":2048,
                "thinking":true, "reasoning_effort":"high", "tools":tools}
        }),
    )
    .await;
    assert_eq!(code, 0);
    assert!(!stdout.contains(SECRET) && !stderr.contains(SECRET));
    let requests = server.requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0].1,
        json!({
            "model":"deepseek-test","stream":true,"n":1,"stream_options":{"include_usage":true},
            "max_tokens":2048,"messages":messages, "tools":tools,"tool_choice":"auto",
            "thinking":{"type":"enabled"},"reasoning_effort":"high"
        })
    );
    assert_eq!(frames[0]["result"]["provider_version"], 1);
    assert!(
        frames[0]["result"]["capabilities"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v == "provider.infer")
    );
    let mut events = Vec::new();
    for frame in &frames[1..frames.len() - 1] {
        assert_eq!(frame["method"], "provider.event");
        assert_eq!(frame["params"]["request_id"], 7);
        let event = &frame["params"]["event"];
        if event["type"] != "progress" {
            events.push(event.clone());
        }
    }
    assert_eq!(
        Value::Array(events),
        json!([
            {"type":"metadata","response":{"id":"r"}},
            {"type":"usage","usage":null},
            {"type":"delta","delta":delta,"choice_metadata":{"extra":"preserved"}},
            {"type":"finish","reason":"tool_calls"},
            {"type":"usage","usage":{"total_tokens":21}}
        ])
    );
    assert_eq!(
        frames.last().unwrap(),
        &json!({"jsonrpc":"2.0","id":7,"result":{"stream_end":true}})
    );
}

#[tokio::test]
async fn semantic_inference_keeps_reasoning_and_never_resets_history_implicitly() {
    let server = start_mock_server(|_| {
        (
            StatusCode::OK,
            vec![],
            b"data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n".to_vec(),
        )
    })
    .await;
    let mut params = json!({
        "endpoint":server.url, "api_key":SECRET,
        "request":{
            "model":"deepseek-test", "max_output_tokens":2048,
            "tools":[{"type":"function","function":{"name":"lookup","parameters":{"type":"object"}}}],
            "messages":[
                {"role":"user","content":"first"},
                {"role":"assistant","content":"answer"},
                {"role":"user","content":"next"},
                {"role":"assistant","content":null,"reasoning_content":" \noriginal\t ",
                    "tool_calls":[{"id":"t1","type":"function","function":{"name":"lookup","arguments":"{}"}}]},
                {"role":"tool","tool_call_id":"t1","content":"result"}
            ]
        }
    });
    let (code, frames, stdout, _) = infer(json!([1]), params.clone()).await;
    assert_eq!(code, 1);
    assert_eq!(
        frames.last().unwrap()["error"]["data"]["code"],
        "incompatible_history_missing_reasoning"
    );
    assert!(!stdout.contains("original"));
    assert!(server.requests.lock().unwrap().is_empty());

    params["request"]["thinking"] = json!(false);
    assert_eq!(infer(json!([1]), params.clone()).await.0, 0);
    params["request"]["thinking"] = Value::Null;
    params["request"]["messages"][1]["reasoning_content"] = json!("");
    assert_eq!(infer(json!([1]), params.clone()).await.0, 0);

    let requests = server.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    let disabled = &requests[0].1;
    assert_eq!(disabled["thinking"]["type"], "disabled");
    assert!(disabled["messages"][1].get("reasoning_content").is_none());
    assert_eq!(
        disabled["messages"][3]["reasoning_content"],
        " \noriginal\t "
    );
    let reset = &requests[1].1;
    assert!(reset.get("thinking").is_none());
    assert_eq!(reset["messages"], params["request"]["messages"]);
}

#[tokio::test]
async fn semantic_inference_rejects_truncation_and_redacts_stream_errors() {
    for (payload, expected) in [
        (
            "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
            "missing_done",
        ),
        (
            "event: error\ndata: {\"code\":\"insufficient_quota\",\"message\":\"hidden detail\"}\n\n",
            "provider_error_event",
        ),
    ] {
        let server =
            start_mock_server(move |_| (StatusCode::OK, vec![], payload.as_bytes().to_vec())).await;
        let (code, frames, stdout, stderr) = infer(
            json!([1]),
            json!({
                "endpoint":server.url,"api_key":SECRET,
                "request":{"model":"test","messages":[],"tools":[],"max_output_tokens":50}
            }),
        )
        .await;
        assert_eq!(code, 1, "{stdout}");
        assert_eq!(frames.last().unwrap()["error"]["data"]["code"], expected);
        assert!(!stdout.contains("hidden detail") && !stderr.contains("hidden detail"));
        if expected == "provider_error_event" {
            assert!(frames.iter().any(|frame| frame["params"]["event"] == json!({"type":"error","kind":"quota"})));
        }
    }
}

#[tokio::test]
async fn invalid_queries_and_credential_fail_before_network() {
    let server =
        start_mock_server(|_| (StatusCode::OK, vec![], br#"{"results":[]}"#.to_vec())).await;
    let cases = [
        json!({"queries": []}),
        json!({"queries": [" "]}),
        json!({"queries": ["x".repeat(129)]}),
        json!({"queries": ["x"], "count": true}),
        json!({"queries": ["x"], "api_key": "bad\nkey"}),
    ];
    for case in cases {
        let mut params = json!({"endpoint": server.url, "api_key": SECRET});
        for (k, v) in case.as_object().expect("case object") {
            params[k] = v.clone();
        }
        let (code, frames, _, _) = stdio_call("web.search", params).await;
        assert_eq!(code, 1);
        assert!(frames.last().expect("error frame").get("error").is_some());
    }
    assert!(server.requests.lock().expect("lock").is_empty());
}

async fn stalled_response(
    status: &'static str,
) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind stalled server");
    let addr = listener.local_addr().expect("stalled server addr");
    let stalled = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept stalled client");
        // Consume the request before answering: a server that responds before
        // reading the request makes hyper fail with a transport error instead
        // of idling until the plugin's idle timeout.
        let mut head = Vec::new();
        let mut byte = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            if socket.read(&mut byte).await.expect("read stalled request") == 0 {
                return;
            }
            head.push(byte[0]);
        }
        let content_length = std::str::from_utf8(&head)
            .ok()
            .and_then(|text| {
                text.lines().find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.trim()
                        .eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().ok())
                        .flatten()
                })
            })
            .unwrap_or(0);
        if content_length > 0 {
            let mut body = vec![0u8; content_length];
            socket
                .read_exact(&mut body)
                .await
                .expect("read stalled request body");
        }
        socket
            .write_all(
                format!("HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: 1024\r\n\r\n").as_bytes(),
            )
            .await
            .expect("write stalled headers");
        socket.flush().await.expect("flush stalled headers");
        tokio::time::sleep(Duration::from_secs(10)).await;
    });
    (addr, stalled)
}

#[tokio::test]
async fn stalled_error_body_preserves_known_inference_status() {
    let (addr, stalled) = stalled_response("400 Bad Request").await;
    let (_, frames, _, _) = stdio_call(
        "provider.complete",
        json!({
            "endpoint":format!("http://{addr}/v1/chat/completions"),
            "api_key":SECRET, "idle_timeout_ms":500, "body":{"stream":true}
        }),
    )
    .await;
    stalled.abort();
    assert_eq!(frames.last().unwrap()["error"]["data"]["http_status"], 400);
}

#[tokio::test]
async fn stalled_server_response_fails_with_timeout_code() {
    let (addr, stalled) = stalled_response("200 OK").await;
    let (code, frames, stdout, stderr) = stdio_call(
        "web.search",
        json!({
            "endpoint": format!("http://{addr}/search"),
            "api_key": SECRET,
            "queries": ["stall"],
            "idle_timeout_ms": 250,
            "connect_timeout_ms": 500,
        }),
    )
    .await;
    stalled.abort();
    assert_eq!(code, 1, "stdout: {stdout}\nstderr: {stderr}");
    assert_eq!(
        frames.last().expect("error frame")["error"]["data"]["code"],
        "timeout"
    );
    assert!(!stdout.contains(SECRET));
    assert!(!stderr.contains(SECRET));
}

#[tokio::test]
async fn frame_exceeding_max_frame_is_rejected_without_crashing() {
    const MAX_FRAME: usize = 24 * 1024 * 1024;
    let mut input = vec![b'a'; MAX_FRAME + 1];
    input.push(b'\n');
    let (code, frames, stdout, stderr) = run_stdio_bytes(input).await;
    assert_eq!(code, 1, "stdout: {stdout}\nstderr: {stderr}");
    assert_eq!(
        frames.last().expect("error frame")["error"]["data"]["code"],
        "invalid_frame"
    );
    assert!(!stdout.contains(SECRET));
    assert!(!stderr.contains(SECRET));
}

#[tokio::test]
async fn invalid_or_forbidden_headers_are_rejected_before_network() {
    let server =
        start_mock_server(|_| (StatusCode::OK, vec![], br#"{"results":[]}"#.to_vec())).await;
    let mut too_many = serde_json::Map::new();
    for idx in 0..33 {
        too_many.insert(format!("x-header-{idx}"), json!("value"));
    }
    let cases = [
        json!({"authorization": "Bearer other"}),
        json!({"proxy-authorization": "Basic x"}),
        json!({"host": "evil.example"}),
        json!({"content-length": "1"}),
        json!({"x-test": "bad\r\nInjected: 1"}),
        json!({"bad name": "value"}),
        Value::Object(too_many),
    ];
    for headers in cases {
        let (code, frames, stdout, stderr) = stdio_call(
            "web.search",
            json!({
                "endpoint": server.url,
                "api_key": SECRET,
                "queries": ["query"],
                "headers": headers,
            }),
        )
        .await;
        assert_eq!(code, 1, "stdout: {stdout}\nstderr: {stderr}");
        assert_eq!(
            frames.last().expect("error frame")["error"]["data"]["code"],
            "invalid_transport"
        );
        assert!(!stdout.contains(SECRET));
        assert!(!stderr.contains(SECRET));
    }
    assert!(server.requests.lock().expect("lock").is_empty());
}

#[tokio::test]
async fn invalid_initialization_and_unknown_method_return_fixed_codes() {
    let (code, frames, _, _) = run_stdio(&[json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {"protocol_version": 9},
    })])
    .await;
    assert_eq!(code, 1);
    assert_eq!(frames[0]["error"]["message"], "protocol_version");

    let (code, frames, _, _) = stdio_call("unsupported", json!({})).await;
    assert_eq!(code, 1);
    assert_eq!(
        frames.last().expect("error frame")["error"]["message"],
        "unknown_method"
    );
}
