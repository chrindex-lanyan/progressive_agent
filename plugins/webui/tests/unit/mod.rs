use super::*;

#[tokio::test]
async fn bridge_preserves_confirmed_reply_when_stop_overtakes_local_flush_receipt() {
    let (output, mut queue) = mpsc::channel(1);
    let bridge = Bridge::new(output, CancellationToken::new());
    let client = bridge.clone();
    let request = tokio::spawn(async move { client.request("rpc.dispatch", json!({})).await });
    // The peer may see the request and send back an accepted response even
    // before this async caller observes the transport's flush receipt.
    let unwitnessed_flush = queue.recv().await.unwrap();
    let sent: Value = serde_json::from_slice(&unwitnessed_flush.bytes).unwrap();
    bridge
        .response(&wire::success(sent["id"].clone(), json!({"accepted":true})))
        .unwrap();
    bridge.disconnect();
    drop(unwitnessed_flush);
    assert_eq!(request.await.unwrap().unwrap(), json!({"accepted":true}));
}

#[test]
fn config_defaults_and_rejections_are_redacted() {
    let defaults = IngressConfig::parse(json!({})).unwrap_or_else(|_| panic!("defaults"));
    assert_eq!(defaults.bind, "127.0.0.1");
    assert_eq!(defaults.port, 8787);
    assert_eq!(defaults.token_env, "PA_DEBUG_UI_TOKEN");
    assert_eq!(defaults.idle_timeout_seconds, 1800);
    assert!(defaults.trusted_proxies.is_empty());
    assert!(IngressConfig::parse(json!({"port": 0})).is_ok());
    let config =
        IngressConfig::parse(json!({"trusted_proxies":["192.0.2.1","2001:db8::1"]})).unwrap();
    assert_eq!(
        config.trusted_proxies,
        [
            "192.0.2.1".parse::<IpAddr>().unwrap(),
            "2001:db8::1".parse::<IpAddr>().unwrap()
        ]
    );
    for invalid in [
        json!({"port": 65536}),
        json!({"port": -1}),
        json!({"idle_timeout_seconds": 0}),
        json!({"type": "private-secret"}),
        json!({"bind": "private-secret invalid"}),
        json!({"token_env": "private-secret=value"}),
        json!({"trusted_proxies":["private-secret.invalid"]}),
        json!({"trusted_proxies":["192.0.2.0/24"]}),
        json!({"trusted_proxies":"192.0.2.1"}),
        json!({"private-secret": true}),
        json!({"port": "private-secret"}),
        Value::Null,
    ] {
        let error = match IngressConfig::parse(invalid) {
            Err(error) => error,
            Ok(_) => panic!("accepted invalid config"),
        };
        assert!(!error.to_string().contains("private-secret"));
        assert!(error.data.is_none());
    }
}
#[test]
fn login_source_uses_only_the_trusted_forwarded_suffix() {
    let peer = "192.0.2.2".parse::<IpAddr>().unwrap();
    let proxy = "192.0.2.1".parse::<IpAddr>().unwrap();
    let client = "198.51.100.1".parse::<IpAddr>().unwrap();
    let mut headers = HeaderMap::new();
    headers.insert("x-forwarded-for", HeaderValue::from_static("198.51.100.1"));
    assert_eq!(login_source(peer, &headers, &[]), peer);
    assert_eq!(login_source(peer, &headers, &[proxy]), peer);
    assert_eq!(login_source(peer, &headers, &[peer]), client);

    headers.insert(
        "x-forwarded-for",
        HeaderValue::from_static("203.0.113.1, 198.51.100.1, 192.0.2.1"),
    );
    assert_eq!(login_source(peer, &headers, &[peer, proxy]), client);
    assert_eq!(login_source(peer, &headers, &[peer]), proxy);
    let mapped_peer = "::ffff:192.0.2.2".parse().unwrap();
    assert_eq!(login_source(mapped_peer, &headers, &[peer, proxy]), client);
}

#[test]
fn login_source_falls_back_when_forwarding_is_not_unambiguous() {
    let peer = "192.0.2.2".parse::<IpAddr>().unwrap();
    let proxy = "192.0.2.1".parse::<IpAddr>().unwrap();
    let trusted = [peer, proxy];
    let mut headers = HeaderMap::new();
    headers.insert("x-real-ip", HeaderValue::from_static("198.51.100.1"));
    headers.insert("forwarded", HeaderValue::from_static("for=198.51.100.1"));
    assert_eq!(login_source(peer, &headers, &trusted), peer);
    for value in ["", "198.51.100.1, unknown", "198.51.100.1:42", "192.0.2.1"] {
        headers.insert("x-forwarded-for", HeaderValue::from_static(value));
        assert_eq!(login_source(peer, &headers, &trusted), peer);
    }
    headers.insert("x-forwarded-for", HeaderValue::from_static("198.51.100.1"));
    headers.append("x-forwarded-for", HeaderValue::from_static("198.51.100.2"));
    assert_eq!(login_source(peer, &headers, &trusted), peer);
}

fn fixture_session(seen: Instant) -> Arc<Session> {
    let (events, _) = broadcast::channel(EVENT_LIMIT);
    Arc::new(Session {
        client_ref: Uuid::new_v4(),
        key: Uuid::new_v4().to_string(),
        last_seen: Mutex::new(seen),
        events,
        closed: CancellationToken::new(),
    })
}

#[tokio::test]
async fn grant_revocation_reaches_all_windows_of_only_the_live_matching_login() {
    let (app, _writer) = fixture_app();
    let first = fixture_session(Instant::now());
    let second = fixture_session(Instant::now());
    app.sessions
        .lock()
        .unwrap()
        .insert("first".to_owned(), first.clone());
    app.sessions
        .lock()
        .unwrap()
        .insert("second".to_owned(), second.clone());
    let mut window_a = first.events.subscribe();
    let mut window_b = first.events.subscribe();
    let mut other = second.events.subscribe();
    let event = CoreEvent {
        client_ref: first.client_ref,
        event: wire::notification(
            "grant.revoked",
            json!({"grant_id":Uuid::new_v4(),"scope":"read","target":"global"}),
        ),
    };
    app.route_event(event.clone());
    assert_eq!(window_a.try_recv().unwrap(), event.event);
    assert_eq!(window_b.try_recv().unwrap(), event.event);
    assert!(other.try_recv().is_err());
    first.closed.cancel();
    app.route_event(event);
    assert!(window_a.try_recv().is_err());
    assert!(window_b.try_recv().is_err());
    assert!(other.try_recv().is_err());
}

#[test]
fn expired_slots_are_reusable_without_waiting_for_the_reaper() {
    let now = Instant::now();
    let mut sessions = HashMap::new();
    sessions.insert(
        "old".to_owned(),
        fixture_session(now - Duration::from_secs(5)),
    );
    sessions.insert("live".to_owned(), fixture_session(now));
    assert_eq!(
        expired_cookies(&sessions, Duration::from_secs(3)),
        vec!["old".to_owned()]
    );
    assert!(expired_cookies(&sessions, Duration::from_secs(60)).is_empty());
}

#[test]
fn tokens_are_bounded_and_digest_compared() {
    let secret = "a-long-random-secret-padded-to-thirty-two";
    let expected = token_digest(secret).unwrap();
    assert!(token_matches(&expected, secret));
    assert!(!token_matches(
        &expected,
        "a-long-random-secret-padded-to-thirty-twO"
    ));
    assert!(!token_matches(&expected, ""));
    assert!(token_digest(" \r\n\t").is_none());
    assert!(token_digest(&"x".repeat(TOKEN_LIMIT + 1)).is_none());
    assert!(token_digest(&"x".repeat(TOKEN_LIMIT)).is_some());
    // The plugin enforces the same 32-printable-character floor as Core.
    assert!(token_digest("short-but-printable").is_none());
    assert!(token_digest(&"x".repeat(TOKEN_MIN_CHARS - 1)).is_none());
    assert!(token_digest(&"x".repeat(TOKEN_MIN_CHARS)).is_some());
    assert!(token_digest(&format!("{} ", "x".repeat(TOKEN_MIN_CHARS - 1))).is_none());
    assert!(token_digest(&"\u{e9}".repeat(TOKEN_MIN_CHARS)).is_none());
    assert!(valid_env_name("PA_DEBUG_UI_TOKEN"));
    assert!(!valid_env_name("1TOKEN"));
    assert!(!valid_env_name("TOKEN=value"));
}

#[test]
fn login_limiter_bounds_failures_per_window_and_clears_on_success() {
    use crate::login_limiter::{LOGIN_MAX_FAILURES, LOGIN_WINDOW, LoginLimiter};
    use std::net::{IpAddr, Ipv4Addr};

    let source = IpAddr::V4(Ipv4Addr::LOCALHOST);
    let start = Instant::now();
    let mut limiter = LoginLimiter::standard();
    for _ in 0..LOGIN_MAX_FAILURES {
        assert!(limiter.begin(source, start).is_none());
    }
    let retry = limiter
        .begin(source, start + Duration::from_secs(1))
        .expect("the sixth attempt in the window must be throttled");
    assert!(retry >= Duration::from_secs(LOGIN_WINDOW.as_secs() - 1));
    assert!(retry <= LOGIN_WINDOW);
    // The next window starts clean.
    assert!(
        limiter.begin(source, start + LOGIN_WINDOW).is_none(),
        "an expired window must not keep the source throttled"
    );

    // A success before the limit clears the history.
    let mut limiter = LoginLimiter::standard();
    for _ in 0..LOGIN_MAX_FAILURES - 1 {
        assert!(limiter.begin(source, start).is_none());
    }
    limiter.success(source);
    for _ in 0..LOGIN_MAX_FAILURES {
        assert!(limiter.begin(source, start).is_none());
    }
    assert!(limiter.begin(source, start).is_some());
}

#[test]
fn concurrent_login_attempts_cannot_exceed_the_failure_budget() {
    use crate::login_limiter::{LOGIN_MAX_FAILURES, LoginLimiter};
    use std::net::{IpAddr, Ipv4Addr};
    use std::sync::atomic::AtomicUsize;

    let limiter = Mutex::new(LoginLimiter::standard());
    let source = IpAddr::V4(Ipv4Addr::LOCALHOST);
    let start = Instant::now();
    let allowed = AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for _ in 0..32 {
            scope.spawn(|| {
                if limiter.lock().unwrap().begin(source, start).is_none() {
                    allowed.fetch_add(1, Ordering::SeqCst);
                }
            });
        }
    });
    assert_eq!(allowed.load(Ordering::SeqCst), LOGIN_MAX_FAILURES as usize);
}

#[test]
fn login_limiter_preserves_active_locks_when_the_table_is_full() {
    use crate::login_limiter::LoginLimiter;

    let locked = "192.0.2.1".parse().unwrap();
    let pending = "192.0.2.2".parse().unwrap();
    let incoming = "192.0.2.3".parse().unwrap();
    let start = Instant::now();
    let later = start + Duration::from_secs(2);
    let window = Duration::from_secs(60);
    let mut limiter = LoginLimiter::new(window, 2, 2);
    for _ in 0..2 {
        assert!(limiter.begin(locked, start).is_none());
    }
    assert!(
        limiter
            .begin(pending, start + Duration::from_secs(1))
            .is_none()
    );

    // A full table replaces an unlocked entry, even if the locked one is older.
    assert!(limiter.begin(incoming, later).is_none());
    let retry = Some(Duration::from_secs(58));
    assert_eq!(limiter.begin(locked, later), retry);
    assert!(limiter.begin(incoming, later).is_none());

    // When both entries are locked, admission waits for the first expiry.
    assert_eq!(limiter.begin(pending, later), retry);
    assert_eq!(limiter.tracked(), 2);
    assert!(limiter.begin(pending, start + window).is_none());
    assert_eq!(
        limiter.begin(incoming, start + window),
        Some(Duration::from_secs(2))
    );
}

#[test]
fn login_limiter_keeps_its_source_table_bounded() {
    use crate::login_limiter::LoginLimiter;
    use std::net::{IpAddr, Ipv4Addr};

    let now = Instant::now();
    let mut limiter = LoginLimiter::new(Duration::from_secs(60), 5, 2);
    for last in 0..100u8 {
        limiter.begin(IpAddr::V4(Ipv4Addr::new(10, 0, 0, last)), now);
    }
    assert!(
        limiter.tracked() <= 2,
        "tracked sources: {}",
        limiter.tracked()
    );
    // Expired entries are dropped before any new source is inserted.
    for last in 0..100u8 {
        assert!(
            limiter
                .begin(
                    IpAddr::V4(Ipv4Addr::new(10, 0, 0, last)),
                    now + Duration::from_secs(61),
                )
                .is_none()
        );
    }
    assert!(
        limiter.tracked() <= 2,
        "tracked sources: {}",
        limiter.tracked()
    );
}
#[test]
fn origin_requires_exact_http_authority() {
    let mut headers = HeaderMap::new();
    assert!(origin_allowed(&headers));
    headers.insert(header::HOST, HeaderValue::from_static("localhost:8787"));
    for accepted in ["http://localhost:8787", "https://LOCALHOST:8787"] {
        headers.insert(header::ORIGIN, HeaderValue::from_str(accepted).unwrap());
        assert!(origin_allowed(&headers));
    }
    for rejected in [
        "null",
        "http://localhost",
        "http://evil.test",
        "http://localhost:8787/",
        "http://x@localhost:8787",
        "ftp://localhost:8787",
        "http://localhost:8787?x",
    ] {
        headers.insert(header::ORIGIN, HeaderValue::from_str(rejected).unwrap());
        assert!(!origin_allowed(&headers));
    }
    headers.insert(
        header::ORIGIN,
        HeaderValue::from_static("http://localhost:8787"),
    );
    headers.append(
        header::ORIGIN,
        HeaderValue::from_static("http://localhost:8787"),
    );
    assert!(!origin_allowed(&headers));
    headers.remove(header::ORIGIN);
    headers.insert(header::HOST, HeaderValue::from_static("[::1]:8787"));
    headers.insert(
        header::ORIGIN,
        HeaderValue::from_static("http://[::1]:8787"),
    );
    assert!(origin_allowed(&headers));
}
#[test]
fn cookies_are_unambiguous_opaque_identifiers() {
    let mut headers = HeaderMap::new();
    assert!(session_cookie(&headers).unwrap().is_none());
    let cookie = Uuid::new_v4().to_string();
    headers.insert(
        header::COOKIE,
        HeaderValue::from_str(&format!("other=x; pa_session={cookie}; x=y")).unwrap(),
    );
    assert_eq!(
        session_cookie(&headers).unwrap().as_deref(),
        Some(cookie.as_str())
    );
    headers.append(
        header::COOKIE,
        HeaderValue::from_str(&format!("pa_session={cookie}")).unwrap(),
    );
    assert!(session_cookie(&headers).is_err());
    headers.insert(
        header::COOKIE,
        HeaderValue::from_static("pa_session=configured-token"),
    );
    assert!(session_cookie(&headers).is_err());
}
#[test]
fn parse_errors_never_echo_body() {
    let error = parse_business_request(b"private-secret").unwrap_err();
    assert_eq!(error["error"]["code"], -32700);
    assert!(!error.to_string().contains("private-secret"));
    let error = parse_business_request(b"\"private-secret\"").unwrap_err();
    assert_eq!(error["error"]["code"], -32600);
    assert!(!error.to_string().contains("private-secret"));
    assert!(parse_business_request(b"[]").is_err());
}
#[test]
fn websocket_bridge_failure_omits_notifications_and_normalizes_unusable_ids() {
    let notice = wire::notification("fixture.notify", json!({}));
    for request in [notice.clone(), json!([notice])] {
        assert_eq!(
            websocket_rpc_error(
                websocket_reply_ids(&request),
                request.is_array(),
                BRIDGE_TIMEOUT
            ),
            Value::Null
        );
    }
    let request = json!({"jsonrpc":"2.0","method":"fixture.read","id":true});
    assert_eq!(
        websocket_rpc_error(websocket_reply_ids(&request), false, BRIDGE_TIMEOUT),
        wire::failure(
            Value::Null,
            RpcError::new(BRIDGE_TIMEOUT, "core request timed out")
        )
    );
    let request = wire::request("call", "fixture.read", json!({}));
    assert_eq!(
        websocket_rpc_error(websocket_reply_ids(&request), false, -32603),
        wire::failure(json!("call"), offline())
    );
}
#[test]
fn bridge_response_classification_and_pending_drop() {
    let (output, _writer) = mpsc::channel(QUEUE_LIMIT);
    let bridge = Arc::new(Bridge {
        output,
        pending: Mutex::new(HashMap::new()),
        counter: AtomicU64::new(1),
        stop: CancellationToken::new(),
    });
    let (send, mut receive) = oneshot::channel();
    bridge.pending.lock().unwrap().insert("p:1".into(), send);
    assert!(
        bridge
            .response(&wire::failure(
                json!("p:1"),
                RpcError::new(123, "test error")
            ))
            .is_ok()
    );
    let error = receive.try_recv().unwrap().unwrap_err();
    assert_eq!(error.code, 123);
    assert!(bridge.pending.lock().unwrap().is_empty());
    assert!(
        bridge
            .response(&wire::success(json!("unknown"), Value::Null))
            .is_ok()
    );
    assert!(
        bridge
            .response(&json!({"jsonrpc":"2.0","id":"p:1","result":{},"method":"plugin.shutdown"}))
            .is_err()
    );
    assert!(
        bridge
            .response(&json!({"jsonrpc":"2.0","id":"p:1","result":{},"error":{}}))
            .is_err()
    );
    let (send, _receive) = oneshot::channel();
    bridge.pending.lock().unwrap().insert("p:2".into(), send);
    drop(PendingGuard {
        bridge: bridge.clone(),
        id: "p:2".into(),
    });
    assert!(bridge.pending.lock().unwrap().is_empty());
    let (send, mut receive) = oneshot::channel();
    bridge.pending.lock().unwrap().insert("p:3".into(), send);
    bridge.disconnect();
    assert_eq!(
        receive.try_recv().unwrap().unwrap_err().code,
        BRIDGE_OFFLINE
    );
    assert!(bridge.pending.lock().unwrap().is_empty());
}
#[test]
fn framing_is_bounded_and_requires_complete_lines() {
    let mut input = std::io::Cursor::new(b"{}\r\n[]\n");
    assert!(matches!(read_frame(&mut input), Ok(Some(frame)) if frame == b"{}"));
    assert!(matches!(read_frame(&mut input), Ok(Some(frame)) if frame == b"[]"));
    assert!(matches!(read_frame(&mut input), Ok(None)));
    assert!(matches!(
        read_frame(&mut std::io::Cursor::new(b"{}")),
        Err(FrameError::Truncated)
    ));
    let mut exact = vec![b'x'; wire::MAX_FRAME_BYTES];
    exact.push(b'\n');
    assert!(
        matches!(read_frame(&mut std::io::Cursor::new(exact)), Ok(Some(frame)) if frame.len() == wire::MAX_FRAME_BYTES)
    );
    let oversized = vec![b'x'; wire::MAX_FRAME_BYTES + 1];
    assert!(matches!(
        read_frame(&mut std::io::Cursor::new(oversized)),
        Err(FrameError::TooLarge)
    ));
}

#[test]
fn dispatch_deadline_accounts_for_bounded_operations_and_sequential_batches() {
    assert_eq!(
        dispatch_timeout(&json!({"method":"provider.models.discover"})),
        DISCOVERY_REQUEST_TIMEOUT
    );
    assert_eq!(
        dispatch_timeout(&json!({"method":"session.export"})),
        EXPORT_REQUEST_TIMEOUT
    );
    assert_eq!(
        dispatch_timeout(&json!([{"method":"system.info"},{"method":"provider.models.discover"}])),
        REQUEST_TIMEOUT + DISCOVERY_REQUEST_TIMEOUT
    );
    assert_eq!(
        dispatch_timeout(&json!([{"method":"job.wait"},{"method":"provider.models.discover"}])),
        JOB_CONTROL_REQUEST_TIMEOUT + DISCOVERY_REQUEST_TIMEOUT
    );
    assert_eq!(
        dispatch_timeout(&json!([{"method":"job.wait"},{"method":"system.info"}])),
        JOB_CONTROL_REQUEST_TIMEOUT + REQUEST_TIMEOUT
    );
    assert_eq!(
        dispatch_timeout(&json!([{"method":"system.info"},{"method":"system.info"}])),
        REQUEST_TIMEOUT * 2
    );
    assert_eq!(
        dispatch_timeout(&json!(vec![json!({"method":"system.info"}); 10])),
        Duration::from_secs(300)
    );
    for request in [
        json!({"method":"job.wait"}),
        json!({"method":"job.cancel"}),
        json!({"method":"session.stop"}),
    ] {
        assert_eq!(dispatch_timeout(&request), JOB_CONTROL_REQUEST_TIMEOUT);
    }
    for request in [
        json!({"method":"provider.models.discover.extra"}),
        json!({"method":"job.wait.extra"}),
        json!({"method":"job.output"}),
        json!({"method":"rpc.dispatch","params":{"method":"job.wait"}}),
        json!({"method":"rpc.dispatch","params":{"method":"provider.models.discover"}}),
        json!([{"method":"system.info"}]),
    ] {
        assert_eq!(dispatch_timeout(&request), REQUEST_TIMEOUT);
    }
}

const FIXTURE_TOKEN: &str = "fixture-token-0123456789abcdef0123456789abcdef";
const FIXTURE_SOURCE: SocketAddr =
    SocketAddr::new(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST), 45678);

fn fixture_app() -> (Arc<App>, mpsc::Receiver<OutputFrame>) {
    let (output, writer) = mpsc::channel(QUEUE_LIMIT);
    let bridge = Arc::new(Bridge {
        output,
        pending: Mutex::new(HashMap::new()),
        counter: AtomicU64::new(1),
        stop: CancellationToken::new(),
    });
    (
        Arc::new(App {
            bridge,
            sessions: Mutex::new(HashMap::new()),
            logins: tokio::sync::Mutex::new(HashSet::new()),
            login_limiter: Mutex::new(LoginLimiter::standard()),
            trusted_proxies: Vec::new(),
            token_hash: token_digest(FIXTURE_TOKEN).unwrap(),
            ttl: Duration::from_secs(10),
            max_clients: 1,
            core_version: "fixture".into(),
            operations: Arc::new(Semaphore::new(QUEUE_LIMIT)),
        }),
        writer,
    )
}

async fn managed_request(writer: &mut mpsc::Receiver<OutputFrame>) -> Value {
    let frame = tokio::time::timeout(Duration::from_secs(2), writer.recv())
        .await
        .unwrap()
        .unwrap();
    let value = serde_json::from_slice(&frame.bytes).unwrap();
    frame.flushed.send(Ok(())).unwrap();
    value
}

#[tokio::test]
async fn cancelled_login_still_finishes_registration_and_releases_operation_permit() {
    let (app, mut writer) = fixture_app();
    let task = tokio::spawn(login(
        State(app.clone()),
        ConnectInfo(FIXTURE_SOURCE),
        HeaderMap::new(),
        Bytes::from_static(b"{\"token\":\"fixture-token-0123456789abcdef0123456789abcdef\"}"),
    ));
    let call = managed_request(&mut writer).await;
    assert_eq!(call["method"], "client.open");
    task.abort();
    let _ = task.await;
    app.bridge
        .response(&wire::success(
            call["id"].clone(),
            json!({"client_ref":Uuid::new_v4()}),
        ))
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while app.sessions.lock().unwrap().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(app.operations.available_permits(), QUEUE_LIMIT);
    assert!(app.bridge.pending.lock().unwrap().is_empty());
}

#[tokio::test]
async fn cancelled_logout_retains_capacity_until_close_acknowledgement() {
    let (app, mut writer) = fixture_app();
    let cookie = Uuid::new_v4().to_string();
    let session = fixture_session(Instant::now());
    app.sessions
        .lock()
        .unwrap()
        .insert(cookie.clone(), session.clone());
    let mut headers = HeaderMap::new();
    headers.insert(
        header::COOKIE,
        HeaderValue::from_str(&format!("pa_session={cookie}")).unwrap(),
    );
    let task = tokio::spawn(logout(State(app.clone()), headers));
    let close = managed_request(&mut writer).await;
    assert_eq!(close["method"], "client.close");
    task.abort();
    let _ = task.await;
    assert!(session.closed.is_cancelled());
    assert_eq!(
        app.clone()
            .register(HeaderMap::new())
            .await
            .unwrap_err()
            .code,
        wire::CAPACITY_FULL
    );
    app.bridge
        .response(&wire::success(
            close["id"].clone(),
            json!({"released":true}),
        ))
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while !app.sessions.lock().unwrap().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(app.operations.available_permits(), QUEUE_LIMIT);
}

#[tokio::test]
async fn logout_revokes_dormant_login_without_opening_a_core_client() {
    let (app, mut writer) = fixture_app();
    let id = Uuid::new_v4().to_string();
    app.logins.lock().await.insert(id.clone());
    let mut headers = HeaderMap::new();
    headers.insert(
        header::COOKIE,
        HeaderValue::from_str(&format!("pa_session={id}")).unwrap(),
    );
    let reply = logout(State(app.clone()), headers.clone()).await;
    assert_eq!(reply.status(), StatusCode::NO_CONTENT);
    let rejected = app.authenticated(&headers).await.err().unwrap();
    assert_eq!(rejected.status(), StatusCode::UNAUTHORIZED);
    assert!(writer.try_recv().is_err());
}

#[tokio::test]
async fn uncertain_close_stops_the_instance_and_bounds_new_logins() {
    let (app, mut writer) = fixture_app();
    let session = fixture_session(Instant::now());
    let closing = {
        let app = app.clone();
        tokio::spawn(async move { app.close_session(session).await })
    };
    let call = managed_request(&mut writer).await;
    app.bridge
        .response(&wire::success(call["id"].clone(), json!({})))
        .unwrap();
    assert!(closing.await.unwrap().is_err());
    assert!(app.bridge.stop.is_cancelled());
    assert_eq!(
        app.register(HeaderMap::new()).await.unwrap_err().code,
        BRIDGE_OFFLINE
    );
}

#[test]
fn malformed_cookie_segments_and_multiple_headers_are_rejected() {
    let cookie = Uuid::new_v4();
    let mut headers = HeaderMap::new();
    headers.insert(
        header::COOKIE,
        HeaderValue::from_str(&format!("pa_session; pa_session={cookie}")).unwrap(),
    );
    assert!(session_cookie(&headers).is_err());
    headers.insert(
        header::COOKIE,
        HeaderValue::from_str(&format!("pa_session={cookie}")).unwrap(),
    );
    headers.append(header::COOKIE, HeaderValue::from_static("other=x"));
    assert!(session_cookie(&headers).is_err());
    headers.clear();
    headers.insert(
        header::COOKIE,
        HeaderValue::from_str(&format!("other; pa_session={cookie}")).unwrap(),
    );
    assert_eq!(session_cookie(&headers).unwrap(), Some(cookie.to_string()));
}
#[test]
fn business_duplicate_members_return_parse_error_before_dispatch() {
    for raw in [
        br#"{"jsonrpc":"2.0","method":"system.info","method":"session.create"}"#.as_slice(),
        br#"{"params":{"a":1,"a":2}}"#,
    ] {
        let error = parse_business_request(raw).unwrap_err();
        assert_eq!(error["error"]["code"], -32700);
        assert_eq!(error["error"]["message"], "parse error");
    }
}

#[tokio::test(start_paused = true)]
async fn review_job_wait_and_stop_keep_the_bridge_open_for_core_timeout_result() {
    for (request, elapsed) in [
        (
            json!({"jsonrpc":"2.0","id":1,"method":"job.wait","params":{"timeout_ms":30000}}),
            31,
        ),
        (json!({"jsonrpc":"2.0","id":1,"method":"job.cancel"}), 31),
        (json!({"jsonrpc":"2.0","id":1,"method":"session.stop"}), 31),
        (
            json!([{"jsonrpc":"2.0","id":1,"method":"job.wait","params":{"timeout_ms":30000}}]),
            31,
        ),
        (
            json!([
                {"jsonrpc":"2.0","id":1,"method":"job.wait","params":{"timeout_ms":30000}},
                {"jsonrpc":"2.0","id":2,"method":"job.wait","params":{"timeout_ms":30000}},
            ]),
            61,
        ),
    ] {
        let (app, mut writer) = fixture_app();
        let session = fixture_session(Instant::now());
        let app_for_call = app.clone();
        let call = tokio::spawn(async move { dispatch(app_for_call, session, request).await });
        let managed = managed_request(&mut writer).await;
        tokio::time::sleep(Duration::from_secs(elapsed)).await;
        assert!(
            !call.is_finished(),
            "bridge discarded the Core 30-second wait result"
        );
        let response = json!({"jsonrpc":"2.0","id":1,"result":{"timed_out":true}});
        app.bridge
            .response(&wire::success(
                managed["id"].clone(),
                json!({"response":response}),
            ))
            .unwrap();
        assert_eq!(call.await.unwrap().unwrap(), response);
    }
}

#[tokio::test(start_paused = true)]
async fn batch_wait_times_out_without_retrying_an_accepted_write() {
    let (app, mut writer) = fixture_app();
    let cookie = Uuid::new_v4().to_string();
    let session = fixture_session(Instant::now());
    app.sessions
        .lock()
        .unwrap()
        .insert(cookie.clone(), session.clone());
    let mut headers = HeaderMap::new();
    headers.insert(
        header::COOKIE,
        HeaderValue::from_str(&format!("pa_session={cookie}")).unwrap(),
    );

    let mut items = vec![wire::request("write", "fixture.write", json!({"value":1}))];
    items.extend(std::iter::repeat_n(
        wire::notification("fixture.read", json!({})),
        10,
    ));
    let batch = Value::Array(items);
    let started = tokio::time::Instant::now();
    let waiting = tokio::spawn(rpc(
        State(app.clone()),
        headers.clone(),
        Bytes::from(batch.to_string()),
    ));
    let forwarded = managed_request(&mut writer).await;
    assert_eq!(forwarded["method"], "rpc.dispatch");
    assert_eq!(
        forwarded["params"],
        json!({"client_ref":session.client_ref,"request":batch})
    );
    assert_eq!(
        waiting.await.unwrap().status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(started.elapsed().as_secs(), 300);
    assert!(matches!(
        writer.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));

    let next = wire::request("next", "fixture.read", json!({}));
    let waiting = tokio::spawn(rpc(
        State(app.clone()),
        headers,
        Bytes::from(next.to_string()),
    ));
    let read = managed_request(&mut writer).await;
    assert_eq!(read["params"]["request"], next);
    assert_ne!(forwarded["id"], read["id"]);
    // The accepted write can finish after the browser stops waiting. Its late
    // response must not stand in for the newly dispatched readback.
    let write_result = wire::success(json!("write"), json!({"updated":true}));
    app.bridge
        .response(&wire::success(
            forwarded["id"].clone(),
            json!({"response":[write_result]}),
        ))
        .unwrap();
    let readback = wire::success(json!("next"), json!({"value":1}));
    app.bridge
        .response(&wire::success(
            read["id"].clone(),
            json!({"response":readback}),
        ))
        .unwrap();
    let response = waiting.await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = axum::body::to_bytes(response.into_body(), 1024)
        .await
        .unwrap();
    assert_eq!(serde_json::from_slice::<Value>(&body).unwrap(), readback);
}

#[tokio::test(start_paused = true)]
async fn response_timeout_removes_pending_but_keeps_bridge_available() {
    let (app, mut writer) = fixture_app();
    let call = {
        let bridge = app.bridge.clone();
        tokio::spawn(async move { bridge.request("core.status", json!({})).await })
    };
    managed_request(&mut writer).await;
    assert_eq!(call.await.unwrap().unwrap_err().code, BRIDGE_TIMEOUT);
    assert!(app.bridge.pending.lock().unwrap().is_empty());
    assert!(!app.bridge.stop.is_cancelled());
}

#[tokio::test(start_paused = true)]
async fn stalled_writer_terminates_the_bridge_and_removes_pending() {
    let (app, mut writer) = fixture_app();
    let call = {
        let bridge = app.bridge.clone();
        tokio::spawn(async move { bridge.request("core.status", json!({})).await })
    };
    let _unflushed = writer.recv().await.unwrap();
    assert_eq!(call.await.unwrap().unwrap_err().code, BRIDGE_OFFLINE);
    assert!(app.bridge.stop.is_cancelled());
    assert!(app.bridge.pending.lock().unwrap().is_empty());
}

#[tokio::test]
async fn cancelled_request_removes_pending_without_cancelling_other_calls() {
    let (app, mut writer) = fixture_app();
    let call = {
        let bridge = app.bridge.clone();
        tokio::spawn(async move { bridge.request("core.status", json!({})).await })
    };
    managed_request(&mut writer).await;
    call.abort();
    let _ = call.await;
    assert!(app.bridge.pending.lock().unwrap().is_empty());
    assert!(!app.bridge.stop.is_cancelled());
}

#[tokio::test]
async fn slow_event_subscriber_does_not_affect_fast_subscriber() {
    let session = fixture_session(Instant::now());
    let mut slow = session.events.subscribe();
    let mut fast = session.events.subscribe();
    for n in 0..=EVENT_LIMIT {
        session.events.send(json!({"seq":n})).unwrap();
        assert_eq!(fast.recv().await.unwrap()["seq"], n);
    }
    assert!(matches!(
        slow.recv().await,
        Err(broadcast::error::RecvError::Lagged(1))
    ));
    assert!(!session.closed.is_cancelled());
}

#[test]
fn request_headers_reject_only_origin_errors_not_cookie_syntax() {
    let mut headers = HeaderMap::new();
    headers.insert(header::HOST, HeaderValue::from_static("127.0.0.1:8787"));
    headers.insert(
        header::ORIGIN,
        HeaderValue::from_static("http://127.0.0.1:8787"),
    );
    headers.insert(
        header::COOKIE,
        HeaderValue::from_static("pa_session=invalid"),
    );
    assert!(check_origin(&headers).is_none());
    // The strict parser still refuses ambiguous cookies; callers treat that as
    // "not signed in" instead of an unanswerable 400 (WEBUI-003).
    let ambiguous = HeaderValue::from_static("pa_session=1; pa_session=2");
    headers.insert(header::COOKIE, ambiguous);
    assert!(check_origin(&headers).is_none());
    assert!(session_cookie(&headers).is_err());
    headers.insert(
        header::ORIGIN,
        HeaderValue::from_static("http://evil.invalid"),
    );
    assert_eq!(
        check_origin(&headers).unwrap().status(),
        StatusCode::FORBIDDEN
    );
}

#[test]
fn secure_cookie_is_limited_to_pages_served_over_https() {
    let mut headers = HeaderMap::new();
    headers.insert(header::HOST, HeaderValue::from_static("127.0.0.1:8787"));
    headers.insert(
        header::ORIGIN,
        HeaderValue::from_static("http://127.0.0.1:8787"),
    );
    assert!(!browser_https(&headers));
    let cookie = session_cookie_header("pa_session", "id", false)
        .to_str()
        .unwrap()
        .to_owned();
    assert_eq!(cookie, "pa_session=id; HttpOnly; SameSite=Strict; Path=/");
    headers.insert(
        header::ORIGIN,
        HeaderValue::from_static("https://127.0.0.1:8787"),
    );
    assert!(browser_https(&headers));
    let cookie = session_cookie_header("pa_session", "id", true);
    assert_eq!(
        cookie.to_str().unwrap(),
        "pa_session=id; HttpOnly; SameSite=Strict; Path=/; Secure"
    );
    let clear = clear_cookie_header("pa_session", true);
    assert_eq!(
        clear.to_str().unwrap(),
        "pa_session=; HttpOnly; SameSite=Strict; Path=/; Max-Age=0; Secure"
    );
    headers.remove(header::ORIGIN);
    assert!(!browser_https(&headers), "a missing Origin is never HTTPS");
    headers.append(
        header::ORIGIN,
        HeaderValue::from_static("https://127.0.0.1:8787"),
    );
    headers.append(
        header::ORIGIN,
        HeaderValue::from_static("https://127.0.0.1:8787"),
    );
    assert!(
        !browser_https(&headers),
        "ambiguous origins are not trusted"
    );
}

#[tokio::test]
async fn malformed_session_cookie_never_blocks_login_or_logout() {
    let (app, mut writer) = fixture_app();
    let mut headers = HeaderMap::new();
    headers.insert(
        header::COOKIE,
        HeaderValue::from_static("pa_session=invalid"),
    );
    let task = tokio::spawn(login(
        State(app.clone()),
        ConnectInfo(FIXTURE_SOURCE),
        headers.clone(),
        Bytes::from_static(b"{\"token\":\"fixture-token-0123456789abcdef0123456789abcdef\"}"),
    ));
    let call = managed_request(&mut writer).await;
    assert_eq!(call["method"], "client.open");
    app.bridge
        .response(&wire::success(
            call["id"].clone(),
            json!({"client_ref":Uuid::new_v4()}),
        ))
        .unwrap();
    let response = task.await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let cookie = response.headers()[header::SET_COOKIE].to_str().unwrap();
    assert!(cookie.starts_with("pa_session="), "{cookie}");
    assert!(!cookie.contains("invalid"), "{cookie}");
    assert!(!cookie.contains("Secure"), "{cookie}");
    assert_eq!(app.sessions.lock().unwrap().len(), 1);
    // Logout with the same malformed leftover cookie succeeds without touching
    // the core bridge: the page must always be able to clear its own cookie.
    let response = logout(State(app.clone()), headers).await;
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    let clear = response.headers()[header::SET_COOKIE].to_str().unwrap();
    assert!(clear.starts_with("pa_session=;"), "{clear}");
    assert!(clear.contains("Max-Age=0"), "{clear}");
    assert!(app.bridge.pending.lock().unwrap().is_empty());
}
