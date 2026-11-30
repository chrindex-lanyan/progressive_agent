use super::*;

fn limited(requests: u64) -> RuntimeSettings {
    RuntimeSettings {
        cumulative: crate::budget::BudgetSettings {
            max_requests: Some(requests),
            ..Default::default()
        },
        ..Default::default()
    }
}

#[tokio::test]
async fn cumulative_member_send_refuses_a_poisoned_coordinator_before_network() {
    let f = fixture(Vec::new(), RuntimeSettings::default()).await;
    let runtime = f.runtime.clone();
    assert!(
        std::thread::spawn(move || {
            let _guard = runtime.coord.lock().unwrap();
            panic!("test coordinator poison");
        })
        .join()
        .is_err()
    );
    let result = f
        .runtime
        .member_turn_with_cancel(
            f.session,
            Uuid::new_v4(),
            &f.runtime.default_selection().unwrap(),
            &[json!({"role":"user","content":"no send"})],
            CancellationToken::new(),
        )
        .await;
    assert!(result.is_err());
    assert!(f.mock.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn cumulative_main_resume_and_process_recovery_cannot_reset_limit() {
    let mut f = fixture(vec![text("first"), text("must not send")], limited(1)).await;
    let (run, step) = admission_owner(&f).await;
    let snapshot = f
        .runtime
        .snapshot(f.session, run, &step, "main", Vec::new(), None)
        .await
        .unwrap();
    f.runtime
        .model(f.session, run, &step, &snapshot)
        .await
        .unwrap();
    assert_eq!(f.mock.requests.lock().unwrap().len(), 1);
    f.runtime.lock().sessions.get_mut(&f.session).unwrap().owner = None;
    f.runtime.ready.store(false, Ordering::SeqCst);
    f.runtime.resume(f.session, true).await.unwrap();
    let standby = fixture(Vec::new(), RuntimeSettings::default()).await;
    let previous = std::mem::replace(&mut f.runtime, standby.runtime.clone());
    let (tools, provider, config, events) = (
        previous.tools.clone(),
        previous.provider.clone(),
        previous.provider_config.clone(),
        previous.events.clone(),
    );
    previous.shutdown();
    drop(previous);
    // Reopen the on-disk journal/SQLite after releasing the original instance lock.
    let store = Storage::open(&f._temp.path().join("data"), &f.workspace).unwrap();
    let runtime = RuntimeService::new(
        Arc::new(Mutex::new(store)),
        tools,
        provider,
        config,
        limited(1),
        events,
    );
    runtime.recover().await.unwrap();
    f.runtime = runtime;
    let (run, step) = admission_owner(&f).await;
    let snapshot = f
        .runtime
        .snapshot(f.session, run, &step, "main", Vec::new(), None)
        .await
        .unwrap();
    assert!(
        f.runtime
            .model(f.session, run, &step, &snapshot)
            .await
            .is_err()
    );
    assert_eq!(f.mock.requests.lock().unwrap().len(), 1);
    let state = f.runtime.state(f.session).await.unwrap();
    assert_eq!(state["usage"]["cumulative"]["requests"], 1);
    assert_eq!(state["usage"]["cumulative"]["reported_tokens"], 2);
    assert_eq!(state["controls"]["budget_exhausted"], true);
    let built = crate::bundle::build_export(
        &f.runtime.store.lock().unwrap(),
        f.session,
        crate::bundle::ExportOptions::default(),
        &CancellationToken::new(),
    )
    .unwrap();
    assert_eq!(
        crate::bundle::verify_bundle(&built.bytes).unwrap()["verified"],
        true
    );
}

#[tokio::test]
async fn cumulative_concurrent_members_share_one_remaining_request() {
    let f = fixture(vec![text("member")], limited(1)).await;
    let selection = f.runtime.default_selection().unwrap();
    let messages = vec![json!({"role":"user","content":"work"})];
    let a = f.runtime.member_turn_with_cancel(
        f.session,
        Uuid::new_v4(),
        &selection,
        &messages,
        CancellationToken::new(),
    );
    let b = f.runtime.member_turn_with_cancel(
        f.session,
        Uuid::new_v4(),
        &selection,
        &messages,
        CancellationToken::new(),
    );
    let (a, b) = tokio::join!(a, b);
    assert_eq!(usize::from(a.is_ok()) + usize::from(b.is_ok()), 1);
    assert_eq!(f.mock.requests.lock().unwrap().len(), 1);
    let state = f.runtime.state(f.session).await.unwrap();
    assert_eq!(state["usage"]["cumulative"]["by_purpose"]["member"], 1);
    assert_eq!(state["usage"]["cumulative"]["requests"], 1);
}

#[tokio::test]
async fn cumulative_retry_consumes_cap_and_leaves_unknown_cost() {
    let f = fixture(vec![(500, Value::Null), text("must not retry")], limited(1)).await;
    let (run, step) = admission_owner(&f).await;
    let snapshot = f
        .runtime
        .snapshot(f.session, run, &step, "main", Vec::new(), None)
        .await
        .unwrap();
    assert!(
        f.runtime
            .model(f.session, run, &step, &snapshot)
            .await
            .is_err()
    );
    assert_eq!(f.mock.requests.lock().unwrap().len(), 1);
    let state = f.runtime.state(f.session).await.unwrap();
    let budget = &state["usage"]["cumulative"];
    assert_eq!(budget["failed_requests"], 1);
    assert_eq!(budget["unknown_usage_requests"], 1);
    assert_eq!(budget["cost_status"], "unknown");
    assert!(budget["charged_tokens"].as_u64().unwrap() > 0);
}

#[tokio::test]
async fn cumulative_token_reservation_refuses_without_network() {
    let mut settings = RuntimeSettings::default();
    settings.cumulative.max_tokens = Some(1);
    let f = fixture(vec![], settings).await;
    let (run, step) = admission_owner(&f).await;
    let snapshot = f
        .runtime
        .snapshot(f.session, run, &step, "main", Vec::new(), None)
        .await
        .unwrap();
    assert!(
        f.runtime
            .model(f.session, run, &step, &snapshot)
            .await
            .is_err()
    );
    assert!(f.mock.requests.lock().unwrap().is_empty());
    assert!(
        !f.runtime
            .history(f.session)
            .await
            .unwrap()
            .iter()
            .any(|e| e.kind == "budget.admitted")
    );
}

#[tokio::test]
async fn cumulative_stop_after_admission_records_not_sent_and_no_cost() {
    let f = fixture(vec![], limited(1)).await;
    let (run, step) = admission_owner(&f).await;
    let snapshot = f
        .runtime
        .snapshot(f.session, run, &step, "main", Vec::new(), None)
        .await
        .unwrap();
    let gate = Arc::new(ModelAdmissionGate {
        entered: Notify::new(),
        release: Notify::new(),
    });
    *f.runtime.model_admission_gate.lock().unwrap() = Some(gate.clone());
    let rt = f.runtime.clone();
    let session = f.session;
    let send = tokio::spawn(async move { rt.model(session, run, &step, &snapshot).await });
    gate.entered.notified().await;
    f.runtime
        .stop(f.session, StopMode::Immediate)
        .await
        .unwrap();
    gate.release.notify_one();
    assert!(send.await.unwrap().is_err());
    assert!(f.mock.requests.lock().unwrap().is_empty());
    let state = f.runtime.state(f.session).await.unwrap();
    assert_eq!(state["usage"]["cumulative"]["not_sent_requests"], 1);
    assert_eq!(state["usage"]["cumulative"]["charged_tokens"], 0);
}

#[tokio::test]
async fn cumulative_legacy_unknown_history_blocks_token_cap_after_upgrade() {
    let mut f = fixture(vec![], RuntimeSettings::default()).await;
    f.runtime
        .append(
            f.session,
            "model.request.started",
            json!({"snapshot_event_id":Uuid::new_v4()}),
        )
        .await
        .unwrap();
    let mut settings = RuntimeSettings::default();
    settings.cumulative.max_tokens = Some(1_000_000);
    let runtime = RuntimeService::new(
        f.runtime.store.clone(),
        f.runtime.tools.clone(),
        f.runtime.provider.clone(),
        f.runtime.provider_config.clone(),
        settings,
        f.runtime.events.clone(),
    );
    runtime.recover().await.unwrap();
    f.runtime = runtime;
    let (run, step) = admission_owner(&f).await;
    let snapshot = f
        .runtime
        .snapshot(f.session, run, &step, "main", Vec::new(), None)
        .await
        .unwrap();
    assert!(
        f.runtime
            .model(f.session, run, &step, &snapshot)
            .await
            .is_err()
    );
    assert!(f.mock.requests.lock().unwrap().is_empty());
    let state = f.runtime.state(f.session).await.unwrap();
    assert_eq!(state["usage"]["cumulative"]["legacy_requests"], 1);
    assert_eq!(
        state["usage"]["cumulative"]["legacy_unknown_usage_requests"],
        1
    );
    assert!(state["usage"]["cumulative"]["remaining_tokens"].is_null());
}
