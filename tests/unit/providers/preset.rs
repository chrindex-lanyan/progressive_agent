use super::*;
use crate::providers::search::{PluginSearch, SearchProvider, SearchRequest};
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
async fn slow_headers_do_not_hide_a_chunked_quota_error() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let preset = plugin(format!("http://{}/v1", listener.local_addr().unwrap()));
    let app = Router::new().route(
        "/v1/chat/completions",
        post(|| async {
            // The gateway queues our request longer than the optional body probe.
            tokio::time::sleep(Duration::from_millis(1100)).await;
            let body = axum::body::Body::from_stream(futures_util::stream::once(async {
                tokio::time::sleep(Duration::from_millis(80)).await;
                Ok::<_, std::io::Error>(r#"{"error":{"code":"insufficient_quota"}}"#)
            }));
            (axum::http::StatusCode::TOO_MANY_REQUESTS, body)
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    for client in [preset.clone().use_deepseek_plugin(false).unwrap(), preset] {
        let request = client
            .build_request(&[json!({"role":"user","content":"hello"})], &[])
            .unwrap();
        let err = client
            .complete(request, CancellationToken::new(), None)
            .await
            .err()
            .unwrap();
        assert_eq!(err.http_status(), Some(429));
        assert_eq!(err.retry_policy(), RetryPolicy::Never);
    }
    server.abort();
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
    let client = PluginSearch::new(plugin(format!(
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
    use RetryPolicy::{Bounded, Never};

    let limited = r#"{"error":{"type":"rate_limit_error","message":"private"}}"#;
    for (status, body, header, retry, seconds, code) in [
        (429, limited, None, Bounded, None, "http_status"),
        (429, limited, Some("12"), Bounded, Some(12), "http_status"),
        // A valid legacy HTTP date previously understood only by the preset.
        (
            429,
            limited,
            Some("Sun Nov  6 08:49:37 1994"),
            Bounded,
            Some(0),
            "http_status",
        ),
        (
            429,
            r#"{"error":{"code":"insufficient_quota","message":"private"}}"#,
            Some("12"),
            Never,
            Some(12),
            "http_status",
        ),
        (
            429,
            r#"{"type":"quota_exceeded"}"#,
            None,
            Never,
            None,
            "http_status",
        ),
        (
            429,
            "private, not json",
            Some("12"),
            Bounded,
            Some(12),
            "http_status",
        ),
        (
            429,
            r#"{"error":{"code":"other","message":"private insufficient_quota"}}"#,
            Some("invalid"),
            Bounded,
            None,
            "http_status",
        ),
        (
            503,
            r#"{"error":{"code":"insufficient_quota"}}"#,
            Some("999"),
            Bounded,
            Some(60),
            "http_status",
        ),
        (
            413,
            r#"{"error":{"code":"context_length_exceeded"}}"#,
            Some("12"),
            Never,
            None,
            "context_window_exceeded",
        ),
        (
            400,
            r#"{"error":{"type":"model_context_window_exceeded"}}"#,
            None,
            Never,
            None,
            "context_window_exceeded",
        ),
        (
            400,
            r#"{"error":{"code":"other","message":"private context_length_exceeded"}}"#,
            None,
            Never,
            None,
            "http_status",
        ),
    ] {
        let app = Router::new().route(
            "/v1/chat/completions",
            post(move || async move {
                let status = axum::http::StatusCode::from_u16(status).unwrap();
                let mut response = (status, body).into_response();
                if let Some(value) = header {
                    response
                        .headers_mut()
                        .insert("retry-after", value.parse().unwrap());
                }
                response
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let preset = plugin(format!("http://{}/v1", listener.local_addr().unwrap()));
        let builtin = preset.clone().use_deepseek_plugin(false).unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        for (route, client) in [("built-in", builtin), ("preset", preset)] {
            let req = client
                .build_request(&[json!({"role":"user","content":"hello"})], &[])
                .unwrap();
            let error = client
                .complete(req, CancellationToken::new(), None)
                .await
                .err()
                .unwrap();
            assert_eq!(error.http_status(), Some(status), "{route}");
            assert_eq!(error.retry_policy(), retry, "{route} {body}");
            assert_eq!(error.is_retryable(), retry == Bounded, "{route} {body}");
            assert_eq!(error.code(), code, "{route} {body}");
            assert_eq!(
                error.retry_after(),
                seconds.map(Duration::from_secs),
                "{route} {body}"
            );
            assert!(!format!("{error:?}").contains("private"));
            assert!(error.partial().is_none());
        }
        server.abort();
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
async fn preset_rejects_credentialed_https_proxy_for_both_routes_before_network() {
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
    let error = PluginSearch::new(make())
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

fn installed_semantic_provider() -> (
    tempfile::TempDir,
    crate::plugin_registry::PluginRegistry,
    crate::providers::registry::ProviderRegistry,
    crate::journal::ModelSelection,
) {
    use crate::plugin_registry::{PluginRegistry, RuntimeSnapshot};
    use crate::providers::{
        catalog::{ModelDefinition, ProviderCatalog, ProviderDefinition},
        registry::ProviderRegistry,
    };
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("fixture");
    std::fs::create_dir(&dir).unwrap();
    std::fs::write(
        dir.join("provider.mjs"),
        include_str!("fixture-provider.mjs"),
    )
    .unwrap();
    let manifest = json!({
        "id":"fixture", "name":"fixture", "kind":"provider", "version":"1.0.0",
        "command":crate::providers::subscription_fixture::node_command(),
        "args":["provider.mjs"], "lifecycle":"oneshot",
        "capabilities":["provider.infer","web.search","web.extract"],
        "provides":{"providers":[{"id":"fixture","protocol":"open_ai",
            "default_base_url":"https://example.org/api","thinking_levels":["medium"],
            "supports_web_search":true,"supports_web_extract":true}]}
    });
    std::fs::write(dir.join("plugin.json"), manifest.to_string()).unwrap();
    let plugins = PluginRegistry::new(tmp.path().join("state"));
    plugins
        .dispatch_rpc(
            "plugin.install",
            json!({"path":dir,"enabled":true}),
            &RuntimeSnapshot::default(),
        )
        .unwrap();
    let mut catalog = ProviderCatalog::default();
    let selection = crate::journal::ModelSelection {
        provider_id: "alias".into(),
        model_id: "model".into(),
    };
    let model = ModelDefinition {
        wire_model: "alpha".into(),
        thinking: true,
        thinking_levels: vec!["medium".into()],
        default_thinking_level: Some("medium".into()),
        ..Default::default()
    };
    catalog.providers.insert(
        "alias".into(),
        ProviderDefinition {
            profile: Profile::OpenAi,
            base_url: "https://example.org/api".into(),
            plugin: Some("fixture".into()),
            web_search: true,
            models: BTreeMap::from([("model".into(), model)]),
            ..Default::default()
        },
    );
    let registry =
        ProviderRegistry::with_test_lookup(catalog, Arc::new(|_| Some("test-only".into())))
            .unwrap();
    let rows = plugins.enabled_provider_plugins();
    assert_eq!(rows.len(), 1);
    registry
        .validate_plugin_changes(&ProviderCatalog::default(), &rows)
        .unwrap();
    registry.set_provider_plugins(&rows);
    (tmp, plugins, registry, selection)
}

#[test]
fn semantic_route_tracks_enabled_manifest_and_does_not_fall_back_to_http() {
    let (_tmp, plugins, registry, selection) = installed_semantic_provider();
    let enabled = plugins.enabled_provider_plugins();
    let client = registry.resolve(&selection).unwrap().client;
    assert_eq!(client.plugin.as_ref().unwrap().id(), "fixture");
    assert_eq!(registry.search_provider(), Some("alias"));
    assert!(registry.extract_available());
    assert!(registry.search_policy_review().is_none());
    assert!(
        registry
            .resolve_with_thinking(&selection, Some("high"))
            .is_err()
    );
    registry.set_provider_plugins(&[]);
    assert!(registry.resolve(&selection).is_err());
    assert!(registry.search_provider().is_none());
    assert!(!registry.extract_available());
    registry.set_provider_plugins(&enabled);
    assert!(registry.resolve(&selection).is_ok());
}

#[tokio::test]
#[ignore = "requires Node.js for the independent stdio test provider"]
async fn installed_provider_roundtrip() {
    let (_tmp, _plugins, registry, selection) = installed_semantic_provider();
    let client = registry.resolve(&selection).unwrap().client;
    let mut messages = vec![json!({"role":"user","content":"read"})];
    let tools =
        [json!({"type":"function","function":{"name":"read","parameters":{"type":"object"}}})];
    let request = client.build_request(&messages, &tools).unwrap();
    let first = client
        .complete(request, CancellationToken::new(), None)
        .await
        .unwrap();
    assert_eq!(first.message["tool_calls"][0]["id"], "call1");
    messages.push(first.message);
    messages.push(json!({"role":"tool","tool_call_id":"call1","content":"file data"}));
    let request = client.build_request(&messages, &tools).unwrap();
    let second = client
        .complete(request, CancellationToken::new(), None)
        .await
        .unwrap();
    assert_eq!(second.message["content"], "received");
    let service = registry.resolve_search("alias").unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    let request = SearchRequest::parse(json!({"queries":["query"],"count":1})).unwrap();
    let search = service
        .search(&request, CancellationToken::new(), deadline)
        .await
        .unwrap();
    assert_eq!(json!(search)["provider"], "fixture");
    let page = service
        .extract("https://example.org/", CancellationToken::new(), deadline)
        .await
        .unwrap();
    assert_eq!(page["content"], "example");
}
