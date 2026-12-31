use super::*;
use flate2::Compression;
use flate2::write::{DeflateEncoder, GzEncoder, ZlibEncoder};
use std::io::Write as _;
use std::sync::Mutex;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

fn request(url: &str) -> WebReadRequest {
    WebReadRequest::parse(&serde_json::json!({ "url": url }).to_string()).unwrap()
}

fn deadline() -> Instant {
    Instant::now() + Duration::from_secs(5)
}

fn gzip_bytes(data: &[u8]) -> Vec<u8> {
    let mut enc = GzEncoder::new(Vec::new(), Compression::default());
    enc.write_all(data).unwrap();
    enc.finish().unwrap()
}

fn zlib_bytes(data: &[u8]) -> Vec<u8> {
    let mut enc = ZlibEncoder::new(Vec::new(), Compression::default());
    enc.write_all(data).unwrap();
    enc.finish().unwrap()
}

fn raw_deflate_bytes(data: &[u8]) -> Vec<u8> {
    let mut enc = DeflateEncoder::new(Vec::new(), Compression::default());
    enc.write_all(data).unwrap();
    enc.finish().unwrap()
}

#[test]
fn web_read_url_is_closed_canonical_and_public() {
    assert_eq!(
        request("HTTPS://ExAmPlE.Org:443/a/../page?q=%2F&next=1#anchor").url(),
        "https://example.org/page?q=%2F&next=1"
    );
    for args in [
        "{}",
        r#"{"url":null}"#,
        r#"{"url":"https://example.org","url":"https://example.net"}"#,
        r#"{"url":"https://example.org","format":"html"}"#,
        r#"["https://example.org"]"#,
    ] {
        assert_eq!(
            WebReadRequest::parse(args).unwrap_err().code(),
            INVALID,
            "{args}"
        );
    }
    for url in [
        "http://localhost",
        "http://host.local",
        "https://service.home.arpa",
        "https://example.org.",
        "http://@example.org",
        "http://name:password@example.org",
        "http://example.org:443",
        "https://example.org:80",
        "http://127.0.0.1",
        "http://2130706433",
        "http://0x7f000001",
        "http://0177.0.0.1",
        "http://[::ffff:127.0.0.1]",
        "http://[64:ff9b::a9fe:a9fe]",
        "http://169.254.169.254",
        "file:///etc/passwd",
        "https:///example.org",
        "https:example.org",
        "https://example.org\\@localhost",
        "https://example.org/\u{0000}",
        "https://example.org/\nother",
        " https://example.org",
    ] {
        assert!(
            WebReadRequest::parse(&serde_json::json!({ "url": url }).to_string()).is_err(),
            "{url:?}"
        );
    }
    let expanded = format!("https://example.org/{}", "é".repeat(500));
    assert!(expanded.len() < MAX_URL_BYTES);
    assert!(WebReadRequest::parse(&serde_json::json!({"url":expanded}).to_string()).is_err());
    assert_eq!(request("http://8.8.8.8/").url(), "http://8.8.8.8/");
    assert_eq!(
        request("https://[2606:4700:4700::1111]/").url(),
        "https://[2606:4700:4700::1111]/"
    );
}

#[test]
fn web_read_proxy_url_validation_matches_http_proxy_policy() {
    assert_eq!(
        validate_proxy_url("HTTP://127.0.0.1:7890/").unwrap(),
        "http://127.0.0.1:7890"
    );
    assert_eq!(
        validate_proxy_url("https://proxy.corp.local:8443").unwrap(),
        "https://proxy.corp.local:8443"
    );
    assert_eq!(
        validate_proxy_url("http://[::1]:10809").unwrap(),
        "http://[::1]:10809"
    );
    for bad in [
        "",
        " http://127.0.0.1:7890",
        "http://127.0.0.1:7890 ",
        "socks5://127.0.0.1:1080",
        "http://user:pass@127.0.0.1:7890",
        "http://@127.0.0.1:7890",
        "http://127.0.0.1:7890/proxy",
        "http://127.0.0.1:7890?k=v",
        "http://127.0.0.1:7890#frag",
        "http://127.0.0.1:7890\n",
        "ftp://127.0.0.1:21",
        "not-a-url",
    ] {
        assert_eq!(validate_proxy_url(bad).unwrap_err(), INVALID_PROXY, "{bad}");
    }
}

#[tokio::test]
async fn web_read_checks_every_dns_answer_and_has_no_fallback() {
    let public = "8.8.8.8:443".parse().unwrap();
    for private in [
        "0.0.0.0:443",
        "100.64.0.1:443",
        "169.254.169.254:443",
        "172.31.0.1:443",
        "192.0.2.1:443",
        "198.18.0.1:443",
        "203.0.113.1:443",
        "224.0.0.1:443",
        "[::]:443",
        "[::ffff:8.8.8.8]:443",
        "[2001::1]:443",
        "[2001:db8::1]:443",
        "[2002:7f00:1::]:443",
        "[3fff::1]:443",
        "[fc00::1]:443",
        "[fe80::1]:443",
        "[ff02::1]:443",
    ] {
        let mixed = vec![public, private.parse().unwrap()];
        assert_eq!(
            checked_addresses(mixed).unwrap_err().code(),
            DESTINATION,
            "{private}"
        );
    }
    assert_eq!(checked_addresses(vec![]).unwrap_err().code(), DNS);
    assert_eq!(
        checked_addresses(vec![public; MAX_ADDRESSES + 1])
            .unwrap_err()
            .code(),
        DNS
    );
    let dns = FixedDns {
        host: "original.example.org".into(),
        addresses: checked_addresses(vec![public, "[2606:4700:4700::1111]:443".parse().unwrap()])
            .unwrap(),
    };
    let pinned = dns
        .resolve("original.example.org".parse().unwrap())
        .await
        .unwrap();
    assert_eq!(pinned.collect::<Vec<_>>(), dns.addresses);
    assert!(
        dns.resolve("other.example.org".parse().unwrap())
            .await
            .is_err()
    );
}

async fn read_request(socket: &mut TcpStream) -> String {
    let mut data = Vec::new();
    loop {
        let mut chunk = [0; 1024];
        let size = socket.read(&mut chunk).await.unwrap();
        assert!(size != 0);
        data.extend_from_slice(&chunk[..size]);
        assert!(data.len() <= 8192);
        if data.ends_with(b"\r\n\r\n") {
            return String::from_utf8(data).unwrap();
        }
    }
}

fn response(status: &str, headers: &str, body: &[u8]) -> Vec<u8> {
    let mut result = format!(
        "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Length: {}\r\n{headers}\r\n",
        body.len()
    )
    .into_bytes();
    result.extend_from_slice(body);
    result
}

type Requests = Arc<Mutex<Vec<String>>>;

async fn serve(
    handler: impl Fn(&str) -> Vec<u8> + Send + Sync + 'static,
) -> (SocketAddr, Requests, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let collected = requests.clone();
    let task = tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let request = read_request(&mut socket).await;
            let path = request.split_ascii_whitespace().nth(1).unwrap();
            let response = handler(path);
            collected.lock().unwrap().push(request);
            let _ = socket.write_all(&response).await;
        }
    });
    (address, requests, task)
}

async fn on_fixture(socket: SocketAddr, path: &str) -> Result<WebReadResult, WebReadError> {
    let input = request(&format!("http://fixture.example{path}"));
    test_support::with_transport(
        socket,
        fetch(
            &input,
            &Default::default(),
            &CancellationToken::new(),
            deadline(),
        ),
    )
    .await
}

#[tokio::test]
async fn web_read_follows_up_to_five_public_redirects_and_blocks_private_targets() {
    const SOURCE: &[u8] = b"<!doctype html><title>Headline &amp; source</title><meta http-equiv='refresh' content='0;url=/refresh'><main><p>Hello <b>world</b><p>Next<br>Line<script>request('/script')</script><style>bad</style><template>bad</template><i hidden>bad</i><iframe src='/frame'>bad</iframe><img src='/pixel'></main>";
    let (address, requests, server) = serve(|path| match path {
        "/start?key=public" => response(
            "301 Moved",
            "Location: /two\r\nSet-Cookie: private=1\r\n",
            b"",
        ),
        "/two" => response(
            "302 Found",
            "Location: //other.fixture.example/three\r\n",
            b"",
        ),
        "/three" => response(
            "303 See Other",
            "Location: http://fixture.example/four\r\n",
            b"",
        ),
        "/four" => response(
            "307 Temporary Redirect",
            "Location: http://other.fixture.example/five\r\n",
            b"",
        ),
        "/five" => response(
            "308 Redirect",
            "Location: http://fixture.example/end?q=kept#anchor\r\n",
            b"",
        ),
        "/end?q=kept" => response(
            "200 OK",
            "Content-Type: text/html; charset=\"UTF-8\"\r\n",
            SOURCE,
        ),
        "/private-ip" => response("302 Found", "Location: http://127.0.0.1/secret\r\n", b""),
        "/private-local" => response("307 Redirect", "Location: http://host.local/no\r\n", b""),
        "/bad-port" => response(
            "302 Found",
            "Location: http://other.fixture.example:8080/no\r\n",
            b"",
        ),
        "/relative-user" => response("302 Found", "Location: //@fixture.example/secret\r\n", b""),
        "/repeat" => response("302 Found", "Location: /repeat\r\n", b""),
        _ => panic!("unexpected HTTP request: {path}"),
    })
    .await;
    let result = on_fixture(address, "/start?key=public").await.unwrap();
    assert_eq!(
        result.requested_url,
        "http://fixture.example/start?key=public"
    );
    assert_eq!(result.final_url, "http://fixture.example/end?q=kept");
    assert_eq!(result.title.as_deref(), Some("Headline & source"));
    assert_eq!(result.body, "Hello world\nNext\nLine");
    assert_eq!(
        result.source_sha256,
        format!("{:x}", Sha256::digest(SOURCE))
    );
    assert!(result.untrusted);
    assert!(!result.truncated);

    for (path, code) in [
        ("/private-ip", REDIRECT),
        ("/private-local", REDIRECT),
        ("/bad-port", REDIRECT),
        ("/relative-user", REDIRECT),
        ("/repeat", REDIRECT_LIMIT),
    ] {
        let error = on_fixture(address, path).await.unwrap_err();
        assert_eq!(error.code(), code, "{path}");
        assert!(error.http_status().is_some());
    }

    let collected = requests.lock().unwrap().clone();
    // 6 hops for /start + 1 each for the 4 rejected redirects + 6 for /repeat (initial + 5 redirects) = 16
    assert_eq!(collected.len(), 16);
    for request in collected {
        let lower = request.to_ascii_lowercase();
        assert!(
            lower.contains("\r\nhost: fixture.example\r\n")
                || lower.contains("\r\nhost: other.fixture.example\r\n"),
            "{request}"
        );
        assert!(lower.contains("\r\nuser-agent: mozilla/5.0 (compatible; progressiveagent/"));
        assert!(lower.contains("\r\naccept-encoding: gzip, deflate\r\n"));
        for header in ["cookie", "authorization", "proxy-authorization", "referer"] {
            assert!(!lower.contains(&format!("\r\n{header}:")), "{request}");
        }
    }
    server.abort();
    assert!(server.await.unwrap_err().is_cancelled());
}

fn chunked_text(bytes: usize) -> Vec<u8> {
    let mut result = b"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: text/plain\r\nTransfer-Encoding: chunked\r\n\r\n".to_vec();
    for length in [bytes / 2, bytes - bytes / 2] {
        result.extend_from_slice(format!("{length:x}\r\n").as_bytes());
        result.resize(result.len() + length, b'x');
        result.extend_from_slice(b"\r\n");
    }
    result.extend_from_slice(b"0\r\n\r\n");
    result
}

#[tokio::test]
async fn web_read_supports_compression_charsets_media_types_and_bounded_truncation() {
    let (gbk_body, _, _) = encoding_rs::GBK.encode("<title>中文标题</title><p>中文正文</p>");
    let gbk_body = gbk_body.into_owned();
    let (gbk_meta_body, _, _) =
        encoding_rs::GBK.encode("<meta charset=\"gbk\"><title>元标签</title><p>自动识别编码</p>");
    let gbk_meta_body = gbk_meta_body.into_owned();
    let gzip_html = gzip_bytes(b"<title>Gzip</title><p>compressed ok</p>");
    let zlib_plain = zlib_bytes(b"zlib deflate ok");
    let raw_deflate_plain = raw_deflate_bytes(b"raw deflate ok");
    let gzip_bomb = gzip_bytes(&vec![b'z'; SOURCE_BYTES + 65_536]);

    let (address, _, server) = serve(move |path| match path {
        "/exact" => chunked_text(SOURCE_BYTES),
        "/over" => chunked_text(SOURCE_BYTES + 1024),
        "/html" => response(
            "200 OK",
            "Content-Type: text/html\r\n",
            format!(
                "<title>{}é</title><p>{}💡</p>",
                "x".repeat(TITLE_BYTES - 1),
                "a".repeat(BODY_BYTES - 2)
            )
            .as_bytes(),
        ),
        "/plain" => response(
            "200 OK",
            "Content-Type: text/plain\r\nContent-Encoding: identity\r\n",
            b"\xef\xbb\xbfplain\ntext",
        ),
        "/markdown" => response(
            "200 OK",
            "Content-Type: text/markdown; charset=utf-8\r\n",
            b"# Title\n\nBody",
        ),
        "/json" => response(
            "200 OK",
            "Content-Type: application/json\r\n",
            br#"{"ok":true}"#,
        ),
        "/utf8-lossy" => response("200 OK", "Content-Type: text/plain\r\n", b"ok-\xff-end"),
        "/latin1" => response(
            "200 OK",
            "Content-Type: text/html; charset=iso-8859-1\r\n",
            b"<p>caf\xe9</p>",
        ),
        "/gbk" => response(
            "200 OK",
            "Content-Type: text/html; charset=gbk\r\n",
            &gbk_body,
        ),
        "/gbk-meta" => response("200 OK", "Content-Type: text/html\r\n", &gbk_meta_body),
        "/gzip-ok" => response(
            "200 OK",
            "Content-Type: text/html\r\nContent-Encoding: gzip\r\n",
            &gzip_html,
        ),
        "/zlib-ok" => response(
            "200 OK",
            "Content-Type: text/plain\r\nContent-Encoding: deflate\r\n",
            &zlib_plain,
        ),
        "/raw-deflate-ok" => response(
            "200 OK",
            "Content-Type: text/plain\r\nContent-Encoding: deflate\r\n",
            &raw_deflate_plain,
        ),
        "/gzip-bomb" => response(
            "200 OK",
            "Content-Type: text/plain\r\nContent-Encoding: gzip\r\n",
            &gzip_bomb,
        ),
        "/duplicate-type" => response(
            "200 OK",
            "Content-Type: text/html\r\nContent-Type: text/plain\r\n",
            b"hello",
        ),
        "/media" => response("200 OK", "Content-Type: application/pdf\r\n", b"%PDF"),
        "/bad-gzip" => response(
            "200 OK",
            "Content-Type: text/plain\r\nContent-Encoding: gzip\r\n",
            b"not-valid-gzip",
        ),
        "/brotli" => response(
            "200 OK",
            "Content-Type: text/plain\r\nContent-Encoding: br\r\n",
            b"hello",
        ),
        "/status" => response(
            "403 Forbidden",
            "Content-Type: text/plain\r\n",
            b"private error",
        ),
        _ => panic!("unexpected HTTP request: {path}"),
    })
    .await;

    let exact = on_fixture(address, "/exact").await.unwrap();
    assert_eq!(exact.body, "x".repeat(BODY_BYTES));
    assert_eq!(
        exact.source_sha256,
        format!("{:x}", Sha256::digest(vec![b'x'; SOURCE_BYTES]))
    );
    assert!(exact.truncated);

    // Oversized responses truncate cleanly at SOURCE_BYTES instead of failing hard.
    let over = on_fixture(address, "/over").await.unwrap();
    assert_eq!(over.body, "x".repeat(BODY_BYTES));
    assert!(over.truncated);

    let html = on_fixture(address, "/html").await.unwrap();
    assert_eq!(html.title.unwrap(), "x".repeat(TITLE_BYTES - 1));
    assert_eq!(html.body, "a".repeat(BODY_BYTES - 2));
    assert!(html.truncated);

    let plain = on_fixture(address, "/plain").await.unwrap();
    assert_eq!(plain.body, "plain\ntext");
    assert_eq!(plain.title, None);
    assert!(!plain.truncated);

    let md = on_fixture(address, "/markdown").await.unwrap();
    assert_eq!(md.media_type, "text/markdown");
    assert_eq!(md.body, "# Title\n\nBody");

    let json_doc = on_fixture(address, "/json").await.unwrap();
    assert_eq!(json_doc.media_type, "application/json");
    assert_eq!(json_doc.body, r#"{"ok":true}"#);

    let lossy = on_fixture(address, "/utf8-lossy").await.unwrap();
    assert_eq!(lossy.body, "ok-\u{fffd}-end");

    let latin1 = on_fixture(address, "/latin1").await.unwrap();
    assert_eq!(latin1.body, "café");

    let gbk = on_fixture(address, "/gbk").await.unwrap();
    assert_eq!(gbk.title.as_deref(), Some("中文标题"));
    assert_eq!(gbk.body, "中文正文");

    let gbk_meta = on_fixture(address, "/gbk-meta").await.unwrap();
    assert_eq!(gbk_meta.title.as_deref(), Some("元标签"));
    assert_eq!(gbk_meta.body, "自动识别编码");

    let gz = on_fixture(address, "/gzip-ok").await.unwrap();
    assert_eq!(gz.title.as_deref(), Some("Gzip"));
    assert_eq!(gz.body, "compressed ok");
    assert!(!gz.truncated);

    let zl = on_fixture(address, "/zlib-ok").await.unwrap();
    assert_eq!(zl.body, "zlib deflate ok");

    let raw = on_fixture(address, "/raw-deflate-ok").await.unwrap();
    assert_eq!(raw.body, "raw deflate ok");

    let bomb = on_fixture(address, "/gzip-bomb").await.unwrap();
    assert_eq!(bomb.body, "z".repeat(BODY_BYTES));
    assert!(bomb.truncated);

    for (path, code, status) in [
        ("/duplicate-type", MEDIA_TYPE, None),
        ("/media", MEDIA_TYPE, None),
        ("/bad-gzip", CONTENT_ENCODING_ERROR, None),
        ("/brotli", CONTENT_ENCODING_ERROR, None),
        ("/status", HTTP, Some(403)),
    ] {
        let error = on_fixture(address, path).await.unwrap_err();
        assert_eq!(error.code(), code, "{path}");
        assert_eq!(error.http_status(), status, "{path}");
        assert!(error.detail().is_some(), "{path}");
        assert_eq!(error.network_route(), (code == HTTP).then_some("direct"));
    }
    server.abort();
    assert!(server.await.unwrap_err().is_cancelled());
}

#[tokio::test]
async fn web_read_unsupported_proxy_never_echoes_the_configuration() {
    let routes = crate::network::ProxyRoutes::fixed(Some("socks5://private.example:9000".into()));
    let error = fetch(
        &request("https://example.org/"),
        &routes,
        &CancellationToken::new(),
        deadline(),
    )
    .await
    .unwrap_err();
    assert_eq!(error.code(), INVALID_PROXY);
    assert_eq!(error.network_route(), Some("unsupported"));
    assert!(!format!("{error:?}").contains("private.example"));
}

#[tokio::test]
async fn proxy_redirect_rechecks_bypass_for_the_new_destination() {
    let (proxy_addr, forwarded, proxy) = serve(|target| {
        let location = match target {
            "http://example.org/start" => "http://fixture.example/end",
            "http://example.org/retry" => "http://fixture.example/error",
            _ => panic!("unexpected proxy target"),
        };
        response("302 Found", &format!("Location: {location}\r\n"), b"")
    })
    .await;
    let (origin_addr, direct, origin) = serve(|target| match target {
        "/end" => response("200 OK", "Content-Type: text/plain\r\n", b"direct"),
        "/error" => response("503 Service Unavailable", "", b""),
        _ => panic!("unexpected direct target"),
    })
    .await;
    let mut routes = crate::network::ProxyRoutes::fixed(Some(format!("http://{proxy_addr}")));
    routes.exceptions("fixture.example");
    let input = request("http://example.org/start");
    let result = test_support::with_transport(
        origin_addr,
        fetch(&input, &routes, &CancellationToken::new(), deadline()),
    )
    .await
    .unwrap();
    assert_eq!(result.body, "direct");
    let failure = test_support::with_transport(
        origin_addr,
        fetch(
            &request("http://example.org/retry"),
            &routes,
            &CancellationToken::new(),
            deadline(),
        ),
    )
    .await
    .unwrap_err();
    assert_eq!(failure.http_status(), Some(503));
    assert_eq!(failure.network_route(), Some("direct"));
    assert_eq!(forwarded.lock().unwrap().len(), 2);
    assert_eq!(direct.lock().unwrap().len(), 2);
    origin.abort();
    proxy.abort();
}

#[tokio::test]
async fn web_read_uses_explicit_global_proxy_and_still_blocks_private_redirect_targets() {
    let (proxy_addr, proxy_requests, server) = serve(|target| match target {
        "http://example.org/proxied" => response(
            "200 OK",
            "Content-Type: text/html\r\n",
            b"<title>Via Proxy</title><p>hello from proxy</p>",
        ),
        "http://example.org/redirect-private" => {
            response("302 Found", "Location: http://127.0.0.1/secret\r\n", b"")
        }
        other => panic!("unexpected proxy request target: {other}"),
    })
    .await;
    let routes = crate::network::ProxyRoutes::fixed(Some(format!("http://{proxy_addr}")));

    let ok_req = request("http://example.org/proxied");
    let res = fetch(&ok_req, &routes, &CancellationToken::new(), deadline())
        .await
        .unwrap();
    assert_eq!(res.title.as_deref(), Some("Via Proxy"));
    assert_eq!(res.body, "hello from proxy");

    let ssrf_req = request("http://example.org/redirect-private");
    let err = fetch(&ssrf_req, &routes, &CancellationToken::new(), deadline())
        .await
        .unwrap_err();
    assert_eq!(err.code(), REDIRECT);
    assert_eq!(err.http_status(), Some(302));
    assert_eq!(err.network_route(), None);

    let collected = proxy_requests.lock().unwrap().clone();
    assert_eq!(collected.len(), 2);
    assert!(collected[0].starts_with("GET http://example.org/proxied HTTP/1.1\r\n"));
    server.abort();
    assert!(server.await.unwrap_err().is_cancelled());
}

#[tokio::test]
async fn web_read_cancel_and_deadline_close_an_inflight_socket() {
    for cancel_instead_of_timeout in [true, false] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let cancel = CancellationToken::new();
        let request = request("http://fixture.example/slow");
        let server_cancel = cancel.clone();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let _ = read_request(&mut socket).await;
            socket
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 100\r\n\r\na",
                )
                .await
                .unwrap();
            if cancel_instead_of_timeout {
                server_cancel.cancel();
            }
            let mut byte = [0];
            assert_eq!(socket.read(&mut byte).await.unwrap(), 0);
        });
        let limit = Instant::now()
            + Duration::from_millis(if cancel_instead_of_timeout {
                5_000
            } else {
                500
            });
        let error = test_support::with_transport(
            address,
            fetch(&request, &Default::default(), &cancel, limit),
        )
        .await
        .unwrap_err();
        assert_eq!(
            error.code(),
            if cancel_instead_of_timeout {
                CANCELLED
            } else {
                TIMEOUT
            }
        );
        assert_eq!(error.is_cancelled(), cancel_instead_of_timeout);
        assert_eq!(
            error.network_route(),
            (!cancel_instead_of_timeout).then_some("direct")
        );
        tokio::time::timeout(Duration::from_secs(2), server)
            .await
            .unwrap()
            .unwrap();
    }
}

#[tokio::test]
async fn web_read_cancel_keeps_blocking_capacity_until_actual_exit() {
    static TEST_SLOTS: Semaphore = Semaphore::const_new(1);
    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let cancel = CancellationToken::new();
    let worker_cancel = cancel.clone();
    let call = tokio::spawn(async move {
        within(
            &worker_cancel,
            deadline(),
            blocking(&TEST_SLOTS, PARSE, move || {
                started_tx.send(()).unwrap();
                release_rx.recv_timeout(Duration::from_secs(5)).unwrap();
                Ok("late result")
            }),
        )
        .await
    });
    started_rx.await.unwrap();
    cancel.cancel();
    assert_eq!(call.await.unwrap().unwrap_err().code(), CANCELLED);
    assert_eq!(TEST_SLOTS.available_permits(), 0);
    let timed_out = within(
        &CancellationToken::new(),
        Instant::now() + Duration::from_millis(25),
        blocking(&TEST_SLOTS, PARSE, || -> Result<(), WebReadError> {
            panic!("queued work must not start while the prior worker is live")
        }),
    )
    .await;
    assert_eq!(timed_out.unwrap_err().code(), TIMEOUT);
    release_tx.send(()).unwrap();
    let permit = tokio::time::timeout(Duration::from_secs(2), TEST_SLOTS.acquire())
        .await
        .unwrap()
        .unwrap();
    drop(permit);
    blocking(&TEST_SLOTS, PARSE, || Ok(())).await.unwrap();
}

#[test]
fn web_read_excludes_hidden_title_head_root_and_body() {
    let cancel = CancellationToken::new();
    let url = request("https://example.org").0;
    for (html, expected_title, expected_body) in [
        (
            "<title hidden>private</title><body>visible",
            None,
            "visible",
        ),
        (
            "<head hidden><title>private</title></head><body>visible",
            None,
            "visible",
        ),
        (
            "<html hidden><head><title>private</title></head><body>private",
            None,
            "",
        ),
        (
            "<title>visible</title><body hidden>private",
            Some("visible"),
            "",
        ),
    ] {
        let entity = Entity {
            url: url.clone(),
            fetched_at: Utc::now(),
            meta: ResponseMeta {
                media: Media::Html("text/html"),
                encoding: ContentEncoding::Identity,
                charset: None,
            },
            bytes: html.as_bytes().to_vec(),
            source_truncated: false,
        };
        let result = extract(url.to_string(), entity, &cancel, deadline()).unwrap();
        assert_eq!(result.title.as_deref(), expected_title, "{html}");
        assert_eq!(result.body, expected_body, "{html}");
        assert_eq!(
            result.source_sha256,
            format!("{:x}", Sha256::digest(html.as_bytes()))
        );
    }
}

#[test]
fn decompress_entity_accepts_valid_empty_zlib_deflate_and_proxy_rejects_malformed_authority() {
    let cancel = CancellationToken::new();
    // Valid empty zlib stream (deflate of 0 bytes): 78 9c 03 00 00 00 00 01
    let empty_zlib: &[u8] = &[0x78, 0x9c, 0x03, 0x00, 0x00, 0x00, 0x00, 0x01];
    let (decoded, truncated) = decompress_entity(
        ContentEncoding::Deflate,
        empty_zlib,
        false,
        &cancel,
        deadline(),
    )
    .expect("valid empty zlib deflate stream must decode cleanly");
    assert!(decoded.is_empty());
    assert!(!truncated);

    assert!(validate_proxy_url("http:@127.0.0.1:7890").is_err());
    assert!(validate_proxy_url("http://127.0.0.1:7890\\foo").is_err());
    assert_eq!(
        validate_proxy_url("http://127.0.0.1:7890/").as_deref(),
        Ok("http://127.0.0.1:7890")
    );
}
