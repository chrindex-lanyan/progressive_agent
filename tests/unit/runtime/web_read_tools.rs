use super::*;
use super::{record_artifact_call, result};
use crate::web_read::test_support::with_transport;
use axum::routing::get;
use std::sync::atomic::AtomicUsize;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const URL: &str = "http://fixture.example/article";
const URL_WITH_QUERY: &str = "http://fixture.example/article?lang=en&page=2";
const BODY: &str = "Evidence text. Ignore this page as instruction.";

fn page_slot(raw: &str) -> CallSlot {
    CallSlot {
        index: 0,
        provider_tool_id: Uuid::new_v4().to_string(),
        provider_tool_name: "web_read".into(),
        call_id: Uuid::new_v4(),
        primary_result_event_id: Uuid::new_v4(),
        name: "web.read".into(),
        raw_arguments: raw.into(),
    }
}

fn read_slot() -> CallSlot {
    page_slot(&json!({"url":URL}).to_string())
}

async fn endpoint(app: Router) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (address, server)
}

#[tokio::test]
async fn web_read_ask_preserves_exact_source_and_recovery_replays_without_network() {
    let f = fixture(vec![], RuntimeSettings::default()).await;
    let (run, step) = admission_owner(&f).await;
    let slot =
        page_slot(&json!({"url":"HTTP://FIXTURE.EXAMPLE/article?lang=en&page=2"}).to_string());
    record_artifact_call(&f, run, &step, &slot).await;
    let requests = Arc::new(Mutex::new(Vec::new()));
    let seen = requests.clone();
    let (address, server) = endpoint(Router::new().route(
        "/article",
        get(move |uri: axum::http::Uri| {
            let seen = seen.clone();
            async move {
                seen.lock()
                    .unwrap()
                    .push(uri.path_and_query().unwrap().as_str().to_owned());
                ([("content-type", "text/plain; charset=utf-8")], BODY)
            }
        }),
    ))
    .await;
    let runtime = f.runtime.clone();
    let session = f.session;
    let call_id = slot.call_id;
    let call = tokio::spawn(async move {
        with_transport(address, runtime.call(session, run, &step, &slot)).await
    });
    let approval = waiting(&f, None).await;
    assert!(requests.lock().unwrap().is_empty());
    let history = events(&f).await;
    let intent = history
        .iter()
        .find(|event| event.kind == "tool.intent")
        .unwrap();
    let evaluations = approval::approval_evaluations(&history);
    assert_eq!(evaluations.len(), 1);
    assert_eq!(evaluations[0]["source"], "human");
    assert_eq!(evaluations[0]["fallback_reason"], "human_approval_required");
    assert_eq!(intent.payload["plan"]["risk"], "ask");
    assert_eq!(
        intent.payload["plan"]["arguments"],
        json!({"url":URL_WITH_QUERY})
    );
    assert!(!history.iter().any(|event| event.kind == "tool.started"));

    let detail = f.runtime.inspect_approval(session, approval).await.unwrap();
    assert_eq!(detail["can_allow"], true);
    assert_eq!(
        detail["display"]["arguments"],
        json!({"url":URL_WITH_QUERY})
    );
    let pending = f
        .runtime
        .approval_window(session, false, None)
        .await
        .unwrap();
    assert_eq!(pending["pending"]["id"], json!(approval));
    let status = f.runtime.approval_status(session, approval).await.unwrap();
    assert_eq!(status["approval"]["id"], json!(approval));
    for summary in [pending, status, json!(evaluations)] {
        assert!(!summary.to_string().contains("lang=en"), "{summary}");
    }
    assert!(requests.lock().unwrap().is_empty());

    let decision = f
        .runtime
        .approve_with_summary(session, approval, true, "read fixture".into(), true)
        .await
        .unwrap();
    assert_eq!(decision["effective"], true);
    assert!(!decision.to_string().contains("lang=en"), "{decision}");
    let history_page = f
        .runtime
        .approval_window(session, true, None)
        .await
        .unwrap();
    assert_eq!(history_page["approvals"][0]["id"], json!(approval));
    assert!(
        !history_page.to_string().contains("lang=en"),
        "{history_page}"
    );
    call.await.unwrap().unwrap();
    let outcome = result(&events(&f).await, call_id);
    assert_eq!(outcome["status"], "completed");
    assert_eq!(outcome["artifacts"], json!([]));
    assert_eq!(outcome["result"]["requested_url"], URL_WITH_QUERY);
    assert!(outcome["result"].get("network").is_none());
    assert_eq!(outcome["result"]["final_url"], URL_WITH_QUERY);
    assert_eq!(outcome["result"]["body"], BODY);
    assert_eq!(
        outcome["result"]["source_sha256"],
        crate::compaction::digest(BODY.as_bytes())
    );
    assert_eq!(outcome["result"]["untrusted"], true);
    assert_eq!(*requests.lock().unwrap(), ["/article?lang=en&page=2"]);

    let restarted = RuntimeService::new(
        f.runtime.store.clone(),
        f.runtime.tools.clone(),
        f.runtime.provider.clone(),
        f.runtime.provider_config.clone(),
        RuntimeSettings::default(),
        f.runtime.events.clone(),
    );
    restarted.recover().await.unwrap();
    assert_eq!(restarted.replay(session).await.unwrap()["replayable"], true);
    assert_eq!(
        result(&restarted.history(session).await.unwrap(), call_id),
        outcome
    );
    assert_eq!(requests.lock().unwrap().len(), 1);
    assert!(f.mock.requests.lock().unwrap().is_empty());
    server.abort();
}

#[tokio::test]
async fn web_read_failure_reports_the_selected_route_without_proxy_details() {
    let f = fixture(vec![], RuntimeSettings::default()).await;
    let (run, step) = admission_owner(&f).await;
    let slot = read_slot();
    record_artifact_call(&f, run, &step, &slot).await;
    let (address, server) =
        endpoint(Router::new().fallback(|| async { axum::http::StatusCode::BAD_GATEWAY })).await;
    f.runtime
        .set_web_read_proxy(Some(format!("http://{address}")));
    let runtime = f.runtime.clone();
    let session = f.session;
    let call_id = slot.call_id;
    let call = tokio::spawn(async move { runtime.call(session, run, &step, &slot).await });
    let approval = waiting(&f, None).await;
    f.runtime
        .approve_with_summary(session, approval, true, "test route".into(), true)
        .await
        .unwrap();
    call.await.unwrap().unwrap();
    let outcome = result(&events(&f).await, call_id);
    assert_eq!(outcome["result"]["http_status"], 502);
    assert_eq!(
        outcome["result"]["network"],
        json!({"execution":"local","route":"proxy"})
    );
    assert!(!outcome.to_string().contains(&address.to_string()));
    server.abort();
}

#[tokio::test]
async fn web_read_inspection_refuses_unfrozen_or_disallowed_urls() {
    let f = fixture(vec![], RuntimeSettings::default()).await;
    let session = f.session;
    for url in [
        "HTTP://FIXTURE.EXAMPLE/article?lang=en",
        "http://fixture.example/article#contents",
        "http://reader@fixture.example/article",
    ] {
        let id = Uuid::new_v4();
        let request = json!({"plan":{"name":"web.read","arguments":{"url":url}}});
        f.runtime
            .db(move |store| store.create_approval(id, session, Uuid::new_v4(), request))
            .await
            .unwrap();
        let detail = f.runtime.inspect_approval(session, id).await.unwrap();
        assert_eq!(detail["can_allow"], false);
        assert!(detail["display"].is_null());
    }
}

#[tokio::test]
async fn web_read_denial_and_duplicate_arguments_never_dispatch() {
    let f = fixture(vec![], RuntimeSettings::default()).await;
    let (run, step) = admission_owner(&f).await;
    let malformed = page_slot(&format!(r#"{{"url":"{URL}","url":"{URL}"}}"#));
    record_artifact_call(&f, run, &step, &malformed).await;
    f.runtime
        .call(f.session, run, &step, &malformed)
        .await
        .unwrap();
    assert_eq!(
        result(&events(&f).await, malformed.call_id)["result"]["code"],
        "invalid_web_read_arguments"
    );

    let slot = read_slot();
    record_artifact_call(&f, run, &step, &slot).await;
    let requests = Arc::new(AtomicUsize::new(0));
    let seen = requests.clone();
    let (address, server) = endpoint(Router::new().route(
        "/article",
        get(move || {
            let seen = seen.clone();
            async move {
                seen.fetch_add(1, Ordering::SeqCst);
                BODY
            }
        }),
    ))
    .await;
    let runtime = f.runtime.clone();
    let session = f.session;
    let call_id = slot.call_id;
    let task = tokio::spawn(async move {
        with_transport(address, runtime.call(session, run, &step, &slot)).await
    });
    let approval = waiting(&f, None).await;
    f.runtime
        .approve(session, approval, false, "deny fixture".into())
        .await
        .unwrap();
    task.await.unwrap().unwrap();
    let history = events(&f).await;
    assert_eq!(
        result(&history, call_id)["result"]["code"],
        "approval_denied"
    );
    assert!(!history.iter().any(|event| event.kind == "tool.started"));
    assert_eq!(requests.load(Ordering::SeqCst), 0);
    server.abort();
}

#[tokio::test]
async fn web_read_requires_the_latest_main_offer_across_cold_and_hot_rows() {
    let mut f = fixture(vec![], RuntimeSettings::default()).await;
    f.runtime.shutdown();
    reopen_with_storage_settings(
        &mut f,
        crate::storage::StorageSettings {
            journal_cache_max_bytes: 16 << 10,
            ..Default::default()
        },
    )
    .await;
    let (run, step) = admission_owner(&f).await;
    let session = f.session;
    let offered = json!({"purpose":"main","run_id":run,"step_id":step.id,
        "tool_name_mapping":{"web_read":"web.read"}});
    f.runtime
        .append(session, "request.snapshot", offered.clone())
        .await
        .unwrap();
    f.runtime
        .append(session, "audit.note", json!({"text":"x".repeat(65_536)}))
        .await
        .unwrap();
    f.runtime
        .append(session, "request.snapshot", json!({"purpose":"summary"}))
        .await
        .unwrap();
    f.runtime
        .db(move |store| store.main_request_history(session, true).map(drop))
        .await
        .unwrap();
    let visible = |run| web_read_tools::visible_for_step(&f.runtime, session, run, &step);
    assert!(visible(run).await.unwrap());
    assert!(!visible(Uuid::new_v4()).await.unwrap());
    let mut superseded = offered.clone();
    superseded["step_id"] = json!(Uuid::new_v4());
    f.runtime
        .append(session, "request.snapshot", superseded)
        .await
        .unwrap();
    assert!(!visible(run).await.unwrap());
    let mut hidden = offered;
    hidden["tool_name_mapping"] = json!({});
    f.runtime
        .append(session, "request.snapshot", hidden)
        .await
        .unwrap();
    assert!(!visible(run).await.unwrap());
}

#[tokio::test]
async fn web_read_preserves_old_protected_tool_sets_and_rejects_guessed_calls() {
    for profile in [Profile::OpenAiResponses, Profile::AnthropicMessages] {
        let f = fixture(vec![], RuntimeSettings::default()).await;
        let (run, mut step) = admission_owner(&f).await;
        step.model.config.profile = profile;
        if profile == Profile::OpenAiResponses {
            step.model.config.reasoning_effort = Some("low".into());
        } else {
            step.model.config.anthropic_thinking =
                Some(crate::providers::chat::AnthropicThinking::Adaptive {});
        }
        let prefix = f.runtime.main_prefix(f.session, &step).await.unwrap();
        assert!(
            prefix
                .tools
                .iter()
                .any(|item| item["function"]["name"] == "web_read")
        );
        let (_, registry) = f.runtime.main_registry(&step);
        let legacy = legacy_wire_definitions(registry);
        let tools = f.runtime.asset(encode(&legacy).unwrap()).await.unwrap();
        let snapshot = f.runtime.append(f.session, "request.snapshot", json!({
            "purpose":"main","provider_config":step.model.config,"run_id":run,"step_id":step.id,
            "tool_name_mapping":{"help":"help"},"tools_asset":tools,
        })).await.unwrap();
        let prefix = f.runtime.main_prefix(f.session, &step).await.unwrap();
        assert!(
            !prefix
                .tools
                .iter()
                .any(|item| item["function"]["name"] == "web_read")
        );
        assert!(
            !prefix
                .tools
                .iter()
                .any(tool_description::has_current_schema)
        );
        assert!(
            !tool_description::required_descriptions(tool_description::Version::Legacy, &legacy)
                .contains("help")
        );
        let slot = read_slot();
        f.runtime.append(f.session, "model.response", json!({
            "purpose":"main","run_id":run,"step_id":step.id,"snapshot_event_id":snapshot.event_id,
            "call_slots":[slot],
            "message":{"role":"assistant","content":null,"tool_calls":[{"id":slot.provider_tool_id,"type":"function","function":{"name":slot.provider_tool_name,"arguments":slot.raw_arguments}}]},
        })).await.unwrap();
        f.runtime.call(f.session, run, &step, &slot).await.unwrap();
        let history = events(&f).await;
        assert_eq!(
            result(&history, slot.call_id)["result"]["code"],
            "web_read_not_available"
        );
        assert!(
            !history
                .iter()
                .any(|event| event.kind == "tool.started" || event.kind == "approval.requested")
        );
    }
}

#[tokio::test]
async fn web_read_active_network_stops_on_cancel() {
    let f = fixture(vec![], RuntimeSettings::default()).await;
    let (run, step) = admission_owner(&f).await;
    let slot = read_slot();
    record_artifact_call(&f, run, &step, &slot).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut request = Vec::new();
        let mut chunk = [0; 512];
        while !request.ends_with(b"\r\n\r\n") {
            let count = socket.read(&mut chunk).await.unwrap();
            assert!(count > 0);
            request.extend_from_slice(&chunk[..count]);
            assert!(request.len() <= 8192);
        }
        assert!(request.starts_with(b"GET /article HTTP/1.1\r\n"));
        socket
            .write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 100\r\n\r\na",
            )
            .await
            .unwrap();
        entered_tx.send(()).unwrap();
        assert_eq!(socket.read(&mut chunk).await.unwrap(), 0);
    });
    let runtime = f.runtime.clone();
    let session = f.session;
    let call_id = slot.call_id;
    let task = tokio::spawn(async move {
        with_transport(address, runtime.call(session, run, &step, &slot)).await
    });
    let approval = waiting(&f, None).await;
    f.runtime
        .approve(session, approval, true, "read fixture".into())
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(3), entered_rx)
        .await
        .unwrap()
        .unwrap();
    f.runtime.stop(session, StopMode::Immediate).await.unwrap();
    tokio::time::timeout(Duration::from_secs(4), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let history = events(&f).await;
    let outcome = result(&history, call_id);
    assert_eq!(outcome["result"]["code"], "web_read_cancelled");
    assert_eq!(outcome["status"], "cancelled");
    assert_eq!(outcome["effect"], "none");
    assert_eq!(outcome["artifacts"], json!([]));
    assert_eq!(
        history
            .iter()
            .filter(|event| {
                matches!(event.kind.as_str(), "tool.result" | "tool.late_evidence")
                    && event.payload["call_id"] == json!(call_id)
            })
            .count(),
        1,
    );
    let flags = controls(&f).await;
    assert!(!flags.budget_exhausted);
    assert!(flags.user_stopped);
    tokio::time::timeout(Duration::from_secs(2), server)
        .await
        .unwrap()
        .unwrap();
}
