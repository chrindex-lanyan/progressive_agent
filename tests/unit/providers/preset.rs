use super::*;
use crate::providers::search::{DeepSeekSearch, SearchProvider, SearchRequest};
use axum::{Json, Router, extract::State, http::HeaderMap, response::IntoResponse, routing::post};
use std::sync::{Arc, Mutex};

type Captured = Arc<Mutex<Vec<(String, Value)>>>;

#[tokio::test]
async fn session_history_preset_rechecks_admission_after_async_handshake() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = plugin(format!("http://{}/v1", listener.local_addr().unwrap()));
    let body = client
        .build_request(&[json!({"role":"user","content":"private source"})], &[])
        .unwrap();
    let allowed = AtomicBool::new(true);
    let called = AtomicBool::new(false);
    let gate = || {
        called.store(true, Ordering::SeqCst);
        if allowed.load(Ordering::SeqCst) {
            Ok(())
        } else {
            Err(ProviderError::admission_refused())
        }
    };
    let call = client.complete_with_admission(body, CancellationToken::new(), None, Some(&gate));
    tokio::pin!(call);
    // Poll once to start the child and send initialize. The handshake needs
    // async I/O, so revocation here must precede sensitive request dispatch.
    assert!(futures_util::poll!(&mut call).is_pending());
    allowed.store(false, Ordering::SeqCst);
    let error = call.await.err().unwrap();
    assert!(called.load(Ordering::SeqCst));
    assert_eq!(error.code(), "model_admission_refused");
    assert!(
        tokio::time::timeout(Duration::from_millis(30), listener.accept())
            .await
            .is_err()
    );
}

async fn search(
    State(seen): State<Captured>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> impl IntoResponse {
    seen.lock()
        .unwrap()
        .push((headers["authorization"].to_str().unwrap().into(), body));
    Json(
        json!({"results":[{"url":"https://example.org/source","title":"source","snippet":"evidence"}]}),
    )
}

async fn stream(Json(body): Json<Value>) -> impl IntoResponse {
    assert_eq!(body["stream"], true);
    let event = json!({"id":"preset-fixture","model":"test-model","choices":[{"index":0,"delta":{"role":"assistant","content":"回答"},"finish_reason":"stop"}],"usage":{"prompt_tokens":2,"completion_tokens":1,"total_tokens":3}});
    (
        [("content-type", "text/event-stream")],
        format!("data: {event}\n\ndata: [DONE]\n\n"),
    )
}

async fn server() -> (String, Captured, tokio::task::JoinHandle<()>) {
    let seen = Captured::default();
    let app = Router::new()
        .route("/v1/tools/search", post(search))
        .route("/v1/chat/completions", post(stream))
        .with_state(seen.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let task = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (base, seen, task)
}

fn plugin(base: String) -> ChatClient {
    ChatClient::new(
        ProviderConfig {
            profile: Profile::DeepSeek,
            base_url: base,
            model: "test-model".into(),
            ..ProviderConfig::default()
        },
        "preset-fake-key".into(),
    )
    .unwrap()
    .use_deepseek_plugin(true)
    .unwrap()
}

#[tokio::test]
async fn preset_model_uses_core_projection_stream_validation_and_usage() {
    let (base, _, task) = server().await;
    let client = plugin(base);
    let body = client
        .build_request(&[json!({"role":"user","content":"hello"})], &[])
        .unwrap();
    let result = client
        .complete(body, CancellationToken::new(), None)
        .await
        .unwrap();
    assert_eq!(result.message["content"], "回答");
    assert_eq!(result.usage.unwrap()["total_tokens"], 3);
    task.abort();
}

#[tokio::test]
async fn preset_search_does_not_require_models_or_invoke_inference() {
    use crate::providers::{
        catalog::{ProviderCatalog, ProviderDefinition},
        registry::ProviderRegistry,
    };
    let (base, seen, task) = server().await;
    let mut catalog = ProviderCatalog::default();
    catalog.providers.insert(
        "search".into(),
        ProviderDefinition {
            profile: Profile::DeepSeek,
            base_url: base,
            web_search: true,
            models: BTreeMap::new(),
            ..ProviderDefinition::default()
        },
    );
    let registry =
        ProviderRegistry::with_test_lookup(catalog, Arc::new(|_| Some("preset-fake-key".into())))
            .unwrap();
    assert_eq!(registry.search_provider(), Some("search"));
    let client = registry.resolve_search("search").unwrap();
    let result = client
        .search(
            &SearchRequest::parse(json!({"queries":["site:example.org evidence"],"count":3}))
                .unwrap(),
            CancellationToken::new(),
            Instant::now() + Duration::from_secs(5),
        )
        .await
        .unwrap();
    assert_eq!(
        json!(result),
        json!({
            "queries":["site:example.org evidence"], "provider":"deepseek", "untrusted":true, "truncated":false,
            "results":[{"url":"https://example.org/source","title":"source","snippet":"evidence","summary":"","publishedAt":null}]
        })
    );
    assert_eq!(
        *seen.lock().unwrap(),
        vec![(
            "Bearer preset-fake-key".into(),
            json!({"query":"site:example.org evidence","count":3,"need_content":false})
        )]
    );
    task.abort();
}

#[tokio::test]
async fn preset_search_cancel_closes_inflight_socket() {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = DeepSeekSearch::new(plugin(format!(
        "http://{}/v1",
        listener.local_addr().unwrap()
    )));
    let (entered, ready) = tokio::sync::oneshot::channel();
    let peer = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut socket = BufReader::new(socket);
        let mut request_line = String::new();
        socket.read_line(&mut request_line).await.unwrap();
        assert_eq!(request_line, "POST /v1/tools/search HTTP/1.1\r\n");
        entered.send(()).unwrap();
        // Keep the upstream response open until the actual worker closes it.
        // Windows reports ConnectionReset when a peer drops a socket mid-request.
        match socket.read_to_end(&mut Vec::new()).await {
            Ok(_) => {}
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::ConnectionAborted
                ) => {}
            Err(err) => panic!("unexpected peer read error: {err}"),
        }
    });

    let cancel = CancellationToken::new();
    let token = cancel.clone();
    let call = tokio::spawn(async move {
        let request = SearchRequest::parse(json!({"queries":["wait"]})).unwrap();
        client
            .search(&request, token, Instant::now() + Duration::from_secs(5))
            .await
    });
    tokio::time::timeout(Duration::from_secs(3), ready)
        .await
        .unwrap()
        .unwrap();
    cancel.cancel();
    let error = tokio::time::timeout(Duration::from_secs(3), call)
        .await
        .unwrap()
        .unwrap()
        .err()
        .unwrap();
    assert_eq!(error.kind(), "cancelled");
    assert_eq!(error.code(), "cancelled");
    tokio::time::timeout(Duration::from_secs(3), peer)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn preset_cancel_reaps_child_and_closes_inflight_socket() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = plugin(format!("http://{}/v1", listener.local_addr().unwrap()));
    let (entered, ready) = tokio::sync::oneshot::channel();
    let peer = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut bytes = [0; 65536];
        let _ = socket.read(&mut bytes).await.unwrap();
        socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n").await.unwrap();
        entered.send(()).unwrap();
        loop {
            if socket.read(&mut bytes).await.unwrap_or(0) == 0 {
                break;
            }
        }
    });
    let cancel = CancellationToken::new();
    let token = cancel.clone();
    let call = tokio::spawn(async move {
        let body = client
            .build_request(&[json!({"role":"user","content":"wait"})], &[])
            .unwrap();
        client.complete(body, token, None).await
    });
    tokio::time::timeout(Duration::from_secs(5), ready)
        .await
        .unwrap()
        .unwrap();
    cancel.cancel();
    let error = tokio::time::timeout(Duration::from_secs(3), call)
        .await
        .unwrap()
        .unwrap()
        .err()
        .unwrap();
    assert_eq!(error.kind(), "cancelled");
    tokio::time::timeout(Duration::from_secs(3), peer)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn preset_inference_preserves_only_actionable_http_hints() {
    for (status, body, retry, code) in [
        (
            429,
            r#"{"error":{"type":"rate_limit_error","message":"private"}}"#,
            true,
            "http_status",
        ),
        (
            429,
            r#"{"error":{"code":"insufficient_quota","message":"private"}}"#,
            false,
            "http_status",
        ),
        (429, "private, not json", true, "http_status"),
        (
            413,
            r#"{"error":{"code":"context_length_exceeded"}}"#,
            false,
            "context_window_exceeded",
        ),
    ] {
        let app = Router::new().route(
            "/v1/chat/completions",
            post(move || async move {
                (
                    axum::http::StatusCode::from_u16(status).unwrap(),
                    [("retry-after", "12")],
                    body,
                )
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = plugin(format!("http://{}/v1", listener.local_addr().unwrap()));
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let req = client
            .build_request(&[json!({"role":"user","content":"hello"})], &[])
            .unwrap();
        let error = client
            .complete(req, CancellationToken::new(), None)
            .await
            .err()
            .unwrap();
        server.abort();
        assert_eq!(error.http_status(), Some(status));
        assert_eq!(error.is_retryable(), retry);
        assert_eq!(error.code(), code);
        if retry {
            assert_eq!(error.retry_after(), Some(Duration::from_secs(12)));
        }
        assert!(!format!("{error:?}").contains("private"));
    }
}

#[tokio::test]
async fn preset_http_errors_never_echo_supplier_body() {
    let app = Router::new().route(
        "/v1/chat/completions",
        post(|| async {
            (
                axum::http::StatusCode::UNAUTHORIZED,
                "preset-fake-key private upstream body",
            )
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = plugin(format!("http://{}/v1", listener.local_addr().unwrap()));
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let body = client
        .build_request(&[json!({"role":"user","content":"hello"})], &[])
        .unwrap();
    let error = client
        .complete(body, CancellationToken::new(), None)
        .await
        .err()
        .unwrap();
    assert_eq!(error.http_status(), Some(401));
    assert!(!format!("{error:?}").contains("preset-fake-key"));
    assert!(!format!("{error:?}").contains("upstream body"));
    server.abort();
}

#[tokio::test]
async fn preset_https_proxy_is_rejected_for_both_routes_before_network() {
    let transport = TransportConfig {
        proxy: Some(ProxyConfig {
            url: None,
            url_env: Some("FAKE_PROXY_ENV".into()),
        }),
        ..TransportConfig::default()
    };
    let make = || {
        ChatClient::new_with_transport_lookup(
            ProviderConfig::default(),
            "fake-key".into(),
            transport.clone(),
            &|_| Some("https://fake-user:fake-password@127.0.0.1:1".into()),
        )
        .unwrap()
    };
    assert_eq!(
        make().use_deepseek_plugin(true).err().unwrap().code(),
        "preset_proxy_scheme"
    );
    let error = DeepSeekSearch::new(make())
        .search(
            &SearchRequest::parse(json!({"queries":["evidence"]})).unwrap(),
            CancellationToken::new(),
            Instant::now() + Duration::from_secs(1),
        )
        .await
        .err()
        .unwrap();
    assert_eq!(error.code(), "preset_proxy_scheme");
    assert!(make().use_deepseek_plugin(false).is_ok());
}
