use super::*;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

#[test]
fn transport_sources_are_strict_pure_bounded_and_redacted() {
    let transport: TransportConfig = toml::from_str(
        r#"
[headers.x-client]
value_env = "FAKE_CLIENT_ENV"
[headers.x-api-key]
value_env = "FAKE_HEADER_ENV"
[proxy]
url_env = "FAKE_PROXY_ENV"
"#,
    )
    .unwrap();
    transport.validate().unwrap();
    let (headers, proxy) = transport
        .materialize(&|name| match name {
            "FAKE_CLIENT_ENV" => Some("private-client-value".into()),
            "FAKE_HEADER_ENV" => Some("private-env-value".into()),
            "FAKE_PROXY_ENV" => Some("http://private-user:private-pass@127.0.0.1:1234".into()),
            _ => panic!("unrequested environment lookup"),
        })
        .unwrap();
    assert!(proxy.is_some());
    assert_eq!(headers["x-client"], "private-client-value");
    assert_eq!(headers["x-api-key"], "private-env-value");
    assert!(headers.values().all(HeaderValue::is_sensitive));
    let safe = format!(
        "{transport:?} {:?} {:?} {}",
        transport.headers["x-client"],
        transport.proxy,
        transport.sanitized()
    );
    for secret in [
        "private-client-value",
        "private-env-value",
        "private-user",
        "private-pass",
    ] {
        assert!(!safe.contains(secret));
    }
    let error = transport.materialize(&|_| None).err().unwrap();
    assert_eq!(error.code(), "missing_transport_environment");
    assert!(!format!("{error:?}").contains("FAKE_HEADER_ENV"));
    for text in [
        "oops = true",
        "[headers.x]",
        "headers = { x = ['FAKE_CLIENT_ENV'] }",
        "[headers.x]\nvalue='private'",
        "[headers.x]\nvalue='private'\nvalue_env='ENV'",
        "[headers.x]\nvalue_env='ENV'\noops=true",
        "[proxy]\noops=true",
    ] {
        assert!(toml::from_str::<TransportConfig>(text).is_err());
    }
    for text in [
        "[headers.x]\nvalue_env='bad-env'",
        "[proxy]",
        "[proxy]\nurl='http://localhost'\nurl_env='ENV'",
        "[proxy]\nurl_env='1BAD'",
    ] {
        assert!(
            toml::from_str::<TransportConfig>(text)
                .unwrap()
                .validate()
                .is_err()
        );
    }
    let source: HeaderValueSource =
        serde_json::from_str(r#"{"value_env":"FAKE_CLIENT_ENV"}"#).unwrap();
    assert_eq!(
        serde_json::to_value(source).unwrap(),
        json!({"value_env":"FAKE_CLIENT_ENV"})
    );
    for bad in [
        r#"["FAKE_CLIENT_ENV"]"#,
        r#"{"value_env":"FIRST","value_env":"SECOND"}"#,
        r#"{"value_env":null}"#,
        r#"{"value_env":"ENV","other":null}"#,
    ] {
        assert!(serde_json::from_str::<HeaderValueSource>(bad).is_err());
    }
    // Plain-looking names must not provide a route for persisting a secret.
    for name in ["x-client", "x-api-key", "x-token", "x-SECRET"] {
        assert!(
            serde_json::from_value::<TransportConfig>(
                json!({"headers": {(name): {"value": "private"}}})
            )
            .is_err()
        );
    }
}

#[test]
fn controlled_duplicate_and_invalid_headers_are_rejected() {
    let source = HeaderValueSource {
        value_env: Some("HEADER_ENV".into()),
    };
    for name in [
        "Authorization",
        "Proxy-Authorization",
        "Cookie",
        "Host",
        "Content-Length",
        "Transfer-Encoding",
        "Connection",
        "Content-Type",
    ] {
        let config = TransportConfig {
            headers: BTreeMap::from([(name.into(), source.clone())]),
            proxy: None,
        };
        assert!(config.validate().is_err(), "{name}");
    }
    let env_header = TransportConfig {
        headers: BTreeMap::from([("x-token".into(), source.clone())]),
        proxy: None,
    };
    env_header.validate().unwrap();
    for value in [
        "private\r\nInjected: yes".into(),
        "private\ninjected".into(),
        "x".repeat(MAX_HEADER_VALUE_BYTES + 1),
    ] {
        let error = env_header
            .materialize(&|_| Some(value.clone()))
            .err()
            .unwrap();
        assert!(!format!("{error:?}").contains("private"));
    }
    let mut config = TransportConfig {
        headers: BTreeMap::from([
            ("X-Client".into(), source.clone()),
            ("x-client".into(), source.clone()),
        ]),
        proxy: None,
    };
    assert_eq!(
        config.validate().unwrap_err().code(),
        "duplicate_transport_header"
    );
    config.headers = (0..=MAX_TRANSPORT_HEADERS)
        .map(|n| (format!("x-{n}"), source.clone()))
        .collect();
    assert!(config.validate().is_err());
    config.headers = (0..5).map(|n| (format!("x-{n}"), source.clone())).collect();
    config.validate().unwrap(); // Value/total limits belong to materialization.
    let error = config
        .materialize(&|_| Some("x".repeat(MAX_HEADER_VALUE_BYTES)))
        .err()
        .unwrap();
    assert_eq!(error.code(), "transport_headers_too_large");
}

#[test]
fn proxy_syntax_and_errors_never_expose_credentials() {
    for url in [
        "http://user:private-password@localhost:1234",
        "http://@localhost",
        "socks5://localhost",
        "http://localhost/private-path",
        "http://localhost?private-query",
        " http://localhost",
        "http://localhost/#fragment",
    ] {
        let config = TransportConfig {
            headers: BTreeMap::new(),
            proxy: Some(ProxyConfig {
                url: Some(url.into()),
                url_env: None,
            }),
        };
        let error = config.validate().unwrap_err();
        assert!(!format!("{config:?} {error:?}").contains("private"));
    }
    let config = TransportConfig {
        headers: BTreeMap::new(),
        proxy: Some(ProxyConfig {
            url: None,
            url_env: Some("FAKE_PROXY".into()),
        }),
    };
    for value in [
        "http://user:private-password@localhost\r\n",
        "not-a-url-private-password",
    ] {
        let error = config.materialize(&|_| Some(value.into())).err().unwrap();
        assert!(!format!("{error} {error:?}").contains("private-password"));
    }
    TransportConfig::default()
        .materialize(&|_| panic!("default must not read env"))
        .unwrap();
}

async fn request_head(socket: &mut tokio::net::TcpStream) -> String {
    let mut bytes = Vec::new();
    let mut buf = [0u8; 1024];
    loop {
        let n = tokio::time::timeout(Duration::from_secs(2), socket.read(&mut buf))
            .await
            .unwrap()
            .unwrap();
        assert!(n > 0);
        bytes.extend_from_slice(&buf[..n]);
        assert!(bytes.len() < 65536);
        if bytes.windows(4).any(|w| w == b"\r\n\r\n") {
            return String::from_utf8(bytes).unwrap();
        }
    }
}

struct Counts {
    requests: AtomicUsize,
    completions: AtomicUsize,
}

async fn serve(
    status: u16,
    body: Vec<u8>,
    extra: String,
) -> (String, Arc<Counts>, tokio::task::JoinHandle<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let counts = Arc::new(Counts {
        requests: AtomicUsize::new(0),
        completions: AtomicUsize::new(0),
    });
    let captured = counts.clone();
    let server = tokio::spawn(async move {
        let (mut socket, _) = tokio::time::timeout(Duration::from_secs(2), listener.accept())
            .await
            .unwrap()
            .unwrap();
        let head = request_head(&mut socket).await;
        captured.requests.fetch_add(1, Ordering::SeqCst);
        if head.contains("/chat/completions ") {
            captured.completions.fetch_add(1, Ordering::SeqCst);
        }
        let response = format!(
            "HTTP/1.1 {status} Mock\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n{extra}\r\n",
            body.len()
        );
        socket.write_all(response.as_bytes()).await.unwrap();
        let _ = socket.write_all(&body).await;
        drop(socket);
        assert!(
            tokio::time::timeout(Duration::from_millis(30), listener.accept())
                .await
                .is_err(),
            "unexpected retry"
        );
        head
    });
    (base, counts, server)
}

fn client(base: String) -> ChatClient {
    ChatClient::new(
        ProviderConfig {
            base_url: base,
            connect_timeout_ms: 1000,
            idle_timeout_ms: 1000,
            total_timeout_ms: 2000,
            ..ProviderConfig::default()
        },
        "fake-probe-key".into(),
    )
    .unwrap()
}

#[tokio::test]
async fn probe_get_models_paths_and_custom_headers_without_inference() {
    for suffix in ["", "/", "/chat/completions", "/chat/completions/"] {
        let (base, counts, server) = serve(
            200,
            br#"{"data":[{"id":"first-model"},{"id":"vendor/second:v2"}]}"#.to_vec(),
            String::new(),
        )
        .await;
        let transport: TransportConfig = toml::from_str(
            r#"
[headers.x-client]
value_env = "FIXTURE_CLIENT"
[headers.x-api-key]
value_env = "FIXTURE_KEY"
"#,
        )
        .unwrap();
        let adapter = ChatClient::new_with_transport_lookup(
            ProviderConfig {
                base_url: format!("{base}{suffix}"),
                ..ProviderConfig::default()
            },
            "fake-probe-key".into(),
            transport,
            &|name| match name {
                "FIXTURE_KEY" => Some("fake-header-secret".into()),
                "FIXTURE_CLIENT" => Some("manual-catalog".into()),
                _ => panic!("unexpected environment reference"),
            },
        )
        .unwrap();
        let report = adapter.probe(CancellationToken::new()).await.unwrap();
        assert!(report.reachable && !report.inference_called);
        assert_eq!(report.http_status, 200);
        assert_eq!(report.model_endpoint, ModelEndpointSupport::Supported);
        assert_eq!(
            report.authentication,
            ProbeAuthentication::AcceptedOrNotRequired
        );
        assert_eq!(report.model_ids, ["first-model", "vendor/second:v2"]);
        let head = server.await.unwrap();
        assert!(head.starts_with("GET /v1/models HTTP/1.1\r\n"));
        assert!(
            head.to_ascii_lowercase()
                .contains("x-api-key: fake-header-secret\r\n")
        );
        assert!(
            head.to_ascii_lowercase()
                .contains("x-client: manual-catalog\r\n")
        );
        assert!(!format!("{report:?}").contains("fake-header-secret"));
        assert_eq!(counts.requests.load(Ordering::SeqCst), 1);
        assert_eq!(counts.completions.load(Ordering::SeqCst), 0);
    }
}

#[tokio::test]
async fn probe_http_diagnostics_do_not_claim_chat_failure_or_follow_redirect() {
    for status in [401, 403, 404, 405, 302, 307, 500] {
        let other = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let extra = format!(
            "Location: http://{}/steal-key\r\n",
            other.local_addr().unwrap()
        );
        let (base, counts, server) =
            serve(status, b"fake-probe-key private-response".to_vec(), extra).await;
        let report = client(base).probe(CancellationToken::new()).await.unwrap();
        assert!(report.reachable && !report.inference_called);
        assert_eq!(report.http_status, status);
        if status == 401 {
            assert_eq!(report.authentication, ProbeAuthentication::Failed);
        }
        if status == 404 || status == 405 {
            assert_eq!(report.model_endpoint, ModelEndpointSupport::Unsupported);
            assert_eq!(
                report.diagnostic,
                Some("models_endpoint_unsupported_chat_not_tested")
            );
        }
        assert!(report.model_ids.is_empty());
        assert!(!format!("{report:?}").contains("private-response"));
        assert!(
            !serde_json::to_string(&report)
                .unwrap()
                .contains("fake-probe-key")
        );
        server.await.unwrap();
        assert_eq!(counts.requests.load(Ordering::SeqCst), 1);
        assert_eq!(counts.completions.load(Ordering::SeqCst), 0);
        assert!(
            tokio::time::timeout(Duration::from_millis(20), other.accept())
                .await
                .is_err()
        );
    }
}

#[tokio::test]
async fn probe_json_shape_errors_are_diagnostics_not_fake_success() {
    for body in [
        "private-not-json",
        "{}",
        "[]",
        r#"{"data":{}}"#,
        r#"{"data":[{"id":null}]}"#,
        r#"{"data":[{"id":"bad model"}]}"#,
    ] {
        let (base, _, server) = serve(200, body.as_bytes().to_vec(), String::new()).await;
        let report = client(base).probe(CancellationToken::new()).await.unwrap();
        assert_eq!(report.model_endpoint, ModelEndpointSupport::Unknown);
        assert!(report.diagnostic.is_some() && report.model_ids.is_empty());
        assert!(!format!("{report:?}").contains("private-not-json"));
        server.await.unwrap();
    }
}

#[tokio::test]
async fn probe_large_response_and_model_count_are_bounded() {
    for (body, code) in [
        (vec![b'x'; MAX_PROBE_BYTES + 1], "probe_response_too_large"),
        (
            serde_json::to_vec(&json!({"data": vec![json!({"id":"model"}); MAX_PROBE_MODELS + 1]}))
                .unwrap(),
            "too_many_probe_models",
        ),
    ] {
        let (base, _, server) = serve(200, body, String::new()).await;
        let error = client(base)
            .probe(CancellationToken::new())
            .await
            .unwrap_err();
        assert_eq!(error.code(), code);
        server.await.unwrap();
    }
    // No Content-Length: exercise the incremental cap, not only preflight.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let adapter = client(format!("http://{}", listener.local_addr().unwrap()));
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        request_head(&mut socket).await;
        socket
            .write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        let _ = socket.write_all(&vec![b'x'; MAX_PROBE_BYTES + 1]).await;
    });
    assert_eq!(
        adapter
            .probe(CancellationToken::new())
            .await
            .unwrap_err()
            .code(),
        "probe_response_too_large"
    );
    server.await.unwrap();
}

#[tokio::test]
async fn probe_precancelled_never_connects() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let adapter = client(format!("http://{}", listener.local_addr().unwrap()));
    let cancel = CancellationToken::new();
    cancel.cancel();
    assert_eq!(adapter.probe(cancel).await.unwrap_err().kind(), "cancelled");
    assert!(
        tokio::time::timeout(Duration::from_millis(20), listener.accept())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn probe_cancellation_idle_and_total_timeout_drop_socket() {
    for mode in ["cancel", "idle", "total"] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let adapter = ChatClient::new(
            ProviderConfig {
                base_url: format!("http://{}", listener.local_addr().unwrap()),
                idle_timeout_ms: if mode == "idle" { 50 } else { 2000 },
                total_timeout_ms: if mode == "total" { 50 } else { 2000 },
                ..ProviderConfig::default()
            },
            "fake-probe-key".into(),
        )
        .unwrap();
        let cancel = CancellationToken::new();
        let server_cancel = cancel.clone();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            request_head(&mut socket).await;
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{\"data\":[")
                .await
                .unwrap();
            if mode == "cancel" {
                server_cancel.cancel();
            }
            let mut byte = [0; 1];
            let read = tokio::time::timeout(Duration::from_secs(3), socket.read(&mut byte))
                .await
                .unwrap();
            assert!(matches!(read, Ok(0) | Err(_)));
        });
        let error = adapter.probe(cancel).await.unwrap_err();
        assert_eq!(
            error.kind(),
            if mode == "cancel" {
                "cancelled"
            } else {
                "timeout"
            }
        );
        server.await.unwrap();
    }
}

#[tokio::test]
async fn proxy_disconnect_errors_do_not_retain_secret_url_or_headers() {
    let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!(
        "http://fake-user:fake-password@{}",
        proxy.local_addr().unwrap()
    );
    let transport = TransportConfig {
        headers: BTreeMap::new(),
        proxy: Some(ProxyConfig {
            url: None,
            url_env: Some("FAKE_PROXY_ENV".into()),
        }),
    };
    let adapter = ChatClient::new_with_transport_lookup(
        ProviderConfig {
            base_url: "http://127.0.0.1:1/v1".into(),
            total_timeout_ms: 2000,
            ..ProviderConfig::default()
        },
        "fake-probe-key".into(),
        transport,
        &|_| Some(url.clone()),
    )
    .unwrap();
    let server = tokio::spawn(async move {
        let (mut socket, _) = proxy.accept().await.unwrap();
        request_head(&mut socket).await;
        // Drop without headers: the resulting reqwest error must be discarded.
    });
    let error = adapter.probe(CancellationToken::new()).await.unwrap_err();
    server.await.unwrap();
    assert_eq!(error.kind(), "transport");
    assert!(error.partial().is_none());
    for secret in ["fake-user", "fake-password", "fake-probe-key", "127.0.0.1"] {
        assert!(!format!("{error} {error:?}").contains(secret));
    }
}

#[tokio::test]
async fn explicitly_configured_fake_proxy_is_used_and_never_leaks_diagnostics() {
    // Both the proxy and target are loopback; target must see no connection.
    let target = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_url = format!(
        "http://fake-user:fake-password@{}",
        proxy.local_addr().unwrap()
    );
    let transport = TransportConfig {
        headers: BTreeMap::new(),
        proxy: Some(ProxyConfig {
            url: None,
            url_env: Some("FAKE_PROXY_ENV".into()),
        }),
    };
    let safe = format!("{transport:?}");
    let adapter = ChatClient::new_with_transport_lookup(
        ProviderConfig {
            base_url: format!("http://{}/v1", target.local_addr().unwrap()),
            ..ProviderConfig::default()
        },
        "fake-probe-key".into(),
        transport,
        &|_| Some(proxy_url.clone()),
    )
    .unwrap();
    let server = tokio::spawn(async move {
        let (mut socket, _) = proxy.accept().await.unwrap();
        let head = request_head(&mut socket).await;
        assert!(head.starts_with("GET http://127.0.0.1:"));
        assert!(head.contains("/v1/models HTTP/1.1"));
        assert!(
            head.to_ascii_lowercase()
                .contains("proxy-authorization: basic ")
        );
        socket
            .write_all(
                b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            )
            .await
            .unwrap();
    });
    let report = adapter.probe(CancellationToken::new()).await.unwrap();
    assert_eq!(report.http_status, 502);
    server.await.unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(20), target.accept())
            .await
            .is_err()
    );
    for secret in ["fake-user", "fake-password", "fake-probe-key"] {
        assert!(!format!("{safe} {report:?}").contains(secret));
    }
}
