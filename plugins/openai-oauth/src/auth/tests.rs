use super::*;
use axum::{Form, Json, Router, routing::post};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

fn tokens(user: &str) -> Value {
    let payload = json!({"https://api.openai.com/auth":{
        "chatgpt_account_id":"workspace", "chatgpt_user_id":user
    }});
    let jwt = format!("header.{}.sig", URL_SAFE_NO_PAD.encode(payload.to_string()));
    json!({"id_token":jwt, "access_token":"first", "refresh_token":"r1","expires_in":3600})
}

async fn server(app: Router) -> String {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    url
}

#[tokio::test]
async fn device_login_begin_keeps_http_status_without_leaking_response_data() {
    let dir = tempfile::tempdir().unwrap();
    let client = Client::builder().no_proxy().build().unwrap();
    for (status, body, code) in [
        (
            StatusCode::FORBIDDEN,
            r#"{"error":{"code":"unsupported_country_region_territory","message":"private"}}"#,
            "oauth_unsupported_region",
        ),
        (
            StatusCode::FORBIDDEN,
            r#"{"error":{"type":"unsupported_country_region_territory"}}"#,
            "oauth_unsupported_region",
        ),
        (
            StatusCode::FORBIDDEN,
            r#"{"error":{"message":"unsupported_country_region_territory"}}"#,
            "oauth_forbidden",
        ),
        (
            StatusCode::FORBIDDEN,
            "untrusted private server message",
            "oauth_forbidden",
        ),
        (StatusCode::NOT_FOUND, "private", "oauth_request"),
        (StatusCode::TOO_MANY_REQUESTS, "private", "oauth_rate_limit"),
        (StatusCode::BAD_GATEWAY, "private", "oauth_server"),
    ] {
        let issuer = server(Router::new().route(
            "/api/accounts/deviceauth/usercode",
            post(move || async move { (status, body) }),
        ))
        .await;
        let flow = OAuth {
            dir: dir.path(),
            client: &client,
            issuer: &issuer,
        };
        let failure = flow.action(&json!({"action":"begin"})).await.unwrap_err();
        assert_eq!(failure.code, code);
        assert_eq!(failure.http_status, Some(status.as_u16()));
        assert!(!serde_json::to_string(&failure).unwrap().contains("private"));
    }
}

#[tokio::test]
async fn device_poll_distinguishes_pending_from_explicit_region_denial() {
    let dir = tempfile::tempdir().unwrap();
    let client = Client::builder().no_proxy().build().unwrap();
    let polls = Arc::new(AtomicUsize::new(0));
    let issuer = server(
        Router::new()
            .route(
                "/api/accounts/deviceauth/usercode",
                post(|| async { Json(json!({"device_auth_id":"private","usercode":"mock-code"})) }),
            )
            .route(
                "/api/accounts/deviceauth/token",
                post(move || {
                    let i = polls.fetch_add(1, Ordering::SeqCst);
                    async move {
                        let code = if i == 0 {
                            "authorization_pending"
                        } else {
                            "unsupported_country_region_territory"
                        };
                        (
                            StatusCode::FORBIDDEN,
                            Json(json!({"error":{"code":code,"message":"private"}})),
                        )
                    }
                }),
            ),
    )
    .await;
    let flow = OAuth {
        dir: dir.path(),
        client: &client,
        issuer: &issuer,
    };
    let start = flow.action(&json!({"action":"begin"})).await.unwrap();
    let poll = json!({"action":"poll","login_id":start["login_id"]});
    assert_eq!(flow.action(&poll).await.unwrap()["state"], "pending");
    let denied = flow.action(&poll).await.unwrap_err();
    assert_eq!(denied.code, "oauth_unsupported_region");
    assert!(!serde_json::to_string(&denied).unwrap().contains("private"));
}

#[tokio::test]
async fn login_rotate_once_across_clients_and_expire() {
    let polls = Arc::new(AtomicUsize::new(0));
    let refreshes = Arc::new(AtomicUsize::new(0));
    let count = refreshes.clone();
    let app = Router::new()
        .route(
            "/api/accounts/deviceauth/usercode",
            post(|Json(data): Json<Value>| async move {
                assert_eq!(data, json!({"client_id":CLIENT_ID}));
                Json(json!({"device_auth_id":"private", "usercode":"A-1","interval":"3"}))
            }),
        )
        .route(
            "/api/accounts/deviceauth/token",
            post(move |Json(data): Json<Value>| {
                let index = polls.fetch_add(1, Ordering::SeqCst);
                async move {
                    assert_eq!(data, json!({"device_auth_id":"private","user_code":"A-1"}));
                    match index {
                        0 => (StatusCode::NOT_FOUND, Json(Value::Null)),
                        1 => (
                            StatusCode::BAD_REQUEST,
                            Json(json!({"error":{"code":"authorization_pending"}})),
                        ),
                        2 => (StatusCode::SERVICE_UNAVAILABLE, Json(Value::Null)),
                        _ => (
                            StatusCode::OK,
                            Json(json!({"authorization_code":"once", "code_verifier":"verifier"})),
                        ),
                    }
                }
            }),
        )
        .route(
            "/oauth/token",
            post(move |Form(data): Form<BTreeMap<String, String>>| {
                let count = count.clone();
                async move {
                    assert_eq!(data["client_id"], CLIENT_ID);
                    match data["grant_type"].as_str() {
                        "authorization_code" => {
                            assert_eq!(data["code"], "once");
                            assert_eq!(data["code_verifier"], "verifier");
                            assert_eq!(
                                data["redirect_uri"],
                                "https://auth.openai.com/deviceauth/callback"
                            );
                            (StatusCode::OK, Json(tokens("one")))
                        }
                        "refresh_token" => match count.fetch_add(1, Ordering::SeqCst) {
                            0 => {
                                assert_eq!(data["refresh_token"], "r1");
                                (
                                    StatusCode::OK,
                                    Json(json!({"access_token":"second","refresh_token":"r2"})),
                                )
                            }
                            1 => (StatusCode::SERVICE_UNAVAILABLE, Json(Value::Null)),
                            _ => {
                                assert_eq!(data["refresh_token"], "r2");
                                (
                                    StatusCode::BAD_REQUEST,
                                    Json(json!({"error":"invalid_grant"})),
                                )
                            }
                        },
                        _ => panic!(),
                    }
                }
            }),
        );
    let dir = tempfile::tempdir().unwrap();
    let client = Client::builder().no_proxy().build().unwrap();
    let issuer = server(app).await;
    let flow = OAuth {
        dir: dir.path(),
        client: &client,
        issuer: &issuer,
    };
    let start = flow.action(&json!({"action":"begin"})).await.unwrap();
    let id = start["login_id"].as_str().unwrap();
    assert_eq!(
        start,
        json!({"state":"pending","login_id":id,"user_code":"A-1","interval_seconds":3,
        "verification_url":"https://auth.openai.com/codex/device"})
    );
    let poll = json!({"action":"poll","login_id":id});
    for _ in 0..2 {
        assert_eq!(
            flow.action(&poll).await.unwrap(),
            json!({"state":"pending","interval_seconds":3})
        );
    }
    assert_eq!(flow.action(&poll).await.unwrap_err().code, NETWORK);
    let view = flow.action(&poll).await.unwrap();
    let account_ref = view["account_ref"].as_str().unwrap();
    assert_eq!(
        view,
        connected(
            &Account::from_tokens(&tokens("one"), None)
                .unwrap()
                .reference()
        )
    );
    assert!(!account_ref.contains("workspace"));
    assert_eq!(flow.action(&poll).await.unwrap_err().code, LOGIN_EXPIRED);
    let status = json!({"action":"status"});
    assert_eq!(flow.action(&status).await.unwrap(), view);
    assert_eq!(
        flow.credentials(account_ref, None)
            .await
            .unwrap()
            .access_token,
        "first"
    );
    save_lite_models(dir.path(), account_ref, BTreeSet::from(["lite".into()]))
        .await
        .unwrap();
    let (a, b) = tokio::join!(
        flow.credentials(account_ref, Some("first")),
        flow.credentials(account_ref, Some("first"))
    );
    for result in [a, b] {
        let credentials = result.unwrap();
        assert_eq!(credentials.access_token, "second");
        assert_eq!(credentials.account_id, "workspace");
        assert!(credentials.lite_models.contains("lite"));
    }
    assert_eq!(refreshes.load(Ordering::SeqCst), 1);
    assert!(
        !expire_rejected(dir.path(), account_ref, "first")
            .await
            .unwrap()
    );
    assert_eq!(flow.action(&status).await.unwrap(), view);
    assert_eq!(
        flow.credentials(account_ref, Some("second")).await.err(),
        Some(NETWORK)
    );
    assert_eq!(flow.action(&status).await.unwrap(), view);
    assert_eq!(
        flow.credentials(account_ref, Some("second")).await.err(),
        Some(EXPIRED)
    );
    assert_eq!(flow.action(&status).await.unwrap(), disconnected());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(dir.path().join("auth.json"))
                .unwrap()
                .permissions()
                .mode()
                & 0o077,
            0
        );
    }
}

#[tokio::test]
async fn rejected_current_token_disconnects_only_its_account() {
    let dir = tempfile::tempdir().unwrap();
    let first = Account::from_tokens(&tokens("one"), None).unwrap();
    let second = Account::from_tokens(&tokens("two"), None).unwrap();
    let a = first.reference();
    let b = second.reference();
    Store {
        accounts: BTreeMap::from([(a.clone(), first), (b.clone(), second)]),
        recent: Some(a.clone()),
        ..Store::default()
    }
    .save(dir.path())
    .unwrap();
    assert!(expire_rejected(dir.path(), &a, "first").await.unwrap());
    let store = Store::load(dir.path()).unwrap();
    assert!(store.recent.is_none());
    assert!(!store.accounts.contains_key(&a));
    assert!(store.accounts.contains_key(&b));
}

#[tokio::test]
async fn delayed_device_code_cannot_replace_a_newer_login_or_undo_cancellation() {
    let dir = tempfile::tempdir().unwrap();
    let client = Client::builder().no_proxy().build().unwrap();
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let slow = server(Router::new().route(
        "/api/accounts/deviceauth/usercode",
        post({
            let entered = entered.clone();
            let release = release.clone();
            move || async move {
                entered.notify_one();
                release.notified().await;
                Json(json!({"device_auth_id":"slow","user_code":"OLD"}))
            }
        }),
    ))
    .await;
    let fast = server(Router::new().route(
        "/api/accounts/deviceauth/usercode",
        post(|| async { Json(json!({"device_auth_id":"fast","user_code":"NEW"})) }),
    ))
    .await;
    let slow_login = OAuth {
        dir: dir.path(),
        client: &client,
        issuer: &slow,
    };
    let fast_login = OAuth {
        issuer: &fast,
        ..slow_login
    };
    for cancel in [false, true] {
        let stale = fast_login.begin().await.unwrap();
        let (late, current) = tokio::join!(slow_login.begin(), async {
            entered.notified().await;
            let active = fast_login.begin().await.unwrap();
            fast_login
                .action(&json!({"action":"cancel","login_id":stale["login_id"]}))
                .await
                .unwrap();
            if cancel {
                fast_login
                    .action(&json!({"action":"cancel","login_id":active["login_id"]}))
                    .await
                    .unwrap();
            }
            release.notify_one();
            active
        });
        assert_eq!(late.unwrap_err().code, LOGIN_EXPIRED);
        let store = Store::load(dir.path()).unwrap();
        if cancel {
            assert!(store.pending.is_none());
        } else {
            assert_eq!(
                store
                    .grant(current["login_id"].as_str().unwrap())
                    .unwrap()
                    .user_code,
                "NEW"
            );
        }
    }
}

#[tokio::test]
async fn cancellation_during_exchange_does_not_reconnect() {
    let dir = tempfile::tempdir().unwrap();
    let client = Client::builder().no_proxy().build().unwrap();
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let issuer = server(
        Router::new()
            .route(
                "/api/accounts/deviceauth/usercode",
                post(|| async { Json(json!({"device_auth_id":"private","user_code":"A-1"})) }),
            )
            .route(
                "/api/accounts/deviceauth/token",
                post(|| async {
                    Json(json!({"authorization_code":"once","code_verifier":"verifier"}))
                }),
            )
            .route(
                "/oauth/token",
                post({
                    let entered = entered.clone();
                    let release = release.clone();
                    move || async move {
                        entered.notify_one();
                        release.notified().await;
                        Json(tokens("one"))
                    }
                }),
            ),
    )
    .await;
    let flow = OAuth {
        dir: dir.path(),
        client: &client,
        issuer: &issuer,
    };
    let start = flow.begin().await.unwrap();
    let id = start["login_id"].as_str().unwrap();
    let (exchange, ()) = tokio::join!(flow.poll(id), async {
        entered.notified().await;
        // Another poll must not start a second exchange even if the first response was lost.
        assert_eq!(flow.poll(id).await.unwrap_err(), LOGIN_EXPIRED);
        flow.action(&json!({"action":"cancel","login_id":id}))
            .await
            .unwrap();
        release.notify_one();
    });
    assert_eq!(exchange.unwrap_err(), LOGIN_EXPIRED);
    assert!(Store::load(dir.path()).unwrap().accounts.is_empty());
}

#[tokio::test]
async fn expiring_session_rejects_a_different_subject_on_refresh() {
    fn grant(sub: &str) -> Value {
        let claims = json!({"chatgpt_account_id":"workspace","sub":sub});
        let access = format!("header.{}.sig", URL_SAFE_NO_PAD.encode(claims.to_string()));
        json!({"access_token":access, "expires_in":30, "refresh_token":"r1"})
    }
    let dir = tempfile::tempdir().unwrap();
    let account = Account::from_tokens(&grant("before"), None).unwrap();
    let key = account.reference();
    Store {
        accounts: BTreeMap::from([(key.clone(), account)]),
        recent: Some(key.clone()),
        ..Store::default()
    }
    .save(dir.path())
    .unwrap();
    let issuer =
        server(Router::new().route("/oauth/token", post(|| async { Json(grant("after")) }))).await;
    let client = Client::builder().no_proxy().build().unwrap();
    let flow = OAuth {
        dir: dir.path(),
        client: &client,
        issuer: &issuer,
    };
    assert_eq!(flow.credentials(&key, None).await.err(), Some(EXPIRED));
    assert_eq!(
        flow.action(&json!({"action":"status"})).await.unwrap(),
        disconnected()
    );
}

#[tokio::test]
async fn distinct_workspace_members_logout_and_expired_grants() {
    let dir = tempfile::tempdir().unwrap();
    let client = Client::builder().no_proxy().build().unwrap();
    let flow = OAuth {
        dir: dir.path(),
        client: &client,
        issuer: "",
    };
    let first = Account::from_tokens(&tokens("one"), None).unwrap();
    let second = Account::from_tokens(&tokens("two"), None).unwrap();
    let a = first.reference();
    let b = second.reference();
    assert_ne!(a, b);
    Store {
        accounts: BTreeMap::from([(a.clone(), first), (b.clone(), second)]),
        recent: Some(b.clone()),
        starting: None,
        pending: Some(Grant {
            exchanging: false,
            login_id: "old".into(),
            device_auth_id: "device".into(),
            user_code: "code".into(),
            interval: 5,
            expires_at: 1,
        }),
    }
    .save(dir.path())
    .unwrap();
    assert_eq!(flow.poll("old").await.unwrap_err(), LOGIN_EXPIRED);
    save_lite_models(dir.path(), &a, BTreeSet::from(["lite".into()]))
        .await
        .unwrap();
    assert!(
        flow.credentials(&a, None)
            .await
            .unwrap()
            .lite_models
            .contains("lite")
    );
    assert!(
        flow.credentials(&b, None)
            .await
            .unwrap()
            .lite_models
            .is_empty()
    );
    save_lite_models(dir.path(), &a, BTreeSet::new())
        .await
        .unwrap();
    assert!(
        flow.credentials(&a, None)
            .await
            .unwrap()
            .lite_models
            .is_empty()
    );
    assert_eq!(
        flow.action(&json!({"action":"logout","account_ref":a}))
            .await
            .unwrap(),
        disconnected()
    );
    assert_eq!(flow.credentials(&a, None).await.err(), Some(EXPIRED));
    assert_eq!(
        save_lite_models(dir.path(), &a, BTreeSet::new()).await,
        Err(EXPIRED)
    );
    assert_eq!(
        flow.action(&json!({"action":"status","account_ref":a}))
            .await
            .unwrap(),
        disconnected()
    );
    assert_eq!(
        flow.action(&json!({"action":"status"})).await.unwrap(),
        connected(&b)
    );
}

#[test]
fn organization_is_a_fallback_only_for_initial_login() {
    let mut response = tokens("member");
    for claims in [
        json!({"sub":"member","organizations":[{"id":"org"}]}),
        json!({"sub":"member","https://api.openai.com/auth":{"organizations":[{"id":"org"}]}}),
    ] {
        response["id_token"] =
            format!("header.{}.sig", URL_SAFE_NO_PAD.encode(claims.to_string())).into();
        let account = Account::from_tokens(&response, None).unwrap();
        assert_eq!(account.account_id, "org");
        let existing = Account::from_tokens(&tokens("member"), None).unwrap();
        let refreshed = Account::from_tokens(&response, Some(&existing)).unwrap();
        assert_eq!(refreshed.reference(), existing.reference());
    }
}
