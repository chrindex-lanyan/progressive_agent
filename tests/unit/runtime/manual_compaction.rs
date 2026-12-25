use super::*;

async fn with_history(replies: Vec<(u16, Value)>) -> Fixture {
    let f = fixture(
        replies,
        RuntimeSettings {
            context_budget_tokens: Some(60000),
            compaction: crate::compaction::CompactionSettings {
                l1_keep_recent_messages: 2,
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .await;
    f.runtime.hydrate(f.session).await.unwrap();
    f.runtime.bind_session_model(f.session).await.unwrap();
    for i in 0..4 {
        f.runtime
            .append(
                f.session,
                "user.message",
                old_user_payload(format!("old-{i}-{}", "past ".repeat(900))),
            )
            .await
            .unwrap();
    }
    f.runtime.activate();
    f
}

fn hold_first(f: &Fixture) -> Arc<ModelAdmissionGate> {
    let gate = Arc::new(ModelAdmissionGate {
        entered: Notify::new(),
        release: Notify::new(),
    });
    *f.mock.hold_reply.lock().unwrap() = Some((1, gate.clone()));
    gate
}

async fn entered(gate: &ModelAdmissionGate) {
    tokio::time::timeout(Duration::from_secs(5), gate.entered.notified())
        .await
        .unwrap();
}

async fn paused_at_context_limit(replies: Vec<(u16, Value)>) -> Fixture {
    let f = with_history(replies).await;
    let settings = f.runtime.live_settings();
    let mut restricted = settings.clone();
    restricted.context_budget_tokens = Some(32);
    restricted.compaction.enabled = false;
    f.runtime.install_runtime_settings(restricted);
    f.runtime
        .submit(f.session, Uuid::new_v4(), "blocked input".into())
        .await
        .unwrap();
    done(&f).await;
    assert!(controls(&f).await.budget_exhausted);
    assert!(f.mock.requests.lock().unwrap().is_empty());
    f.runtime.install_runtime_settings(settings);
    f
}

#[tokio::test]
async fn context_paused_compaction_wakes_a_concurrent_submit_once() {
    let f = paused_at_context_limit(vec![l2_reply("retained summary"), text("done")]).await;
    let gate = hold_first(&f);
    f.runtime.request_compact(f.session).await.unwrap();
    entered(&gate).await;
    let duplicate = f.runtime.request_compact(f.session).await.unwrap();
    assert_eq!(duplicate["already_queued"], true);
    assert_eq!(duplicate["running"], true);
    let input = f
        .runtime
        .submit(f.session, Uuid::new_v4(), "new input during summary".into())
        .await
        .unwrap();
    assert!(controls(&f).await.budget_exhausted);
    gate.release.notify_one();
    done(&f).await;
    assert!(!controls(&f).await.budget_exhausted);
    let history = events(&f).await;
    let resumes: Vec<_> = history
        .iter()
        .filter(|e| e.kind == "control.resume")
        .collect();
    assert_eq!(resumes.len(), 1);
    assert_eq!(
        resumes[0].payload["context_retry_input_id"],
        input["input"]["id"]
    );
    let requests = f.mock.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert!(requests[1].to_string().contains("retained summary"));
    assert!(requests[1].to_string().contains("new input during summary"));
}

#[tokio::test]
async fn context_paused_compaction_reports_its_own_failure() {
    let f = paused_at_context_limit(vec![l2_reply("cancel me")]).await;
    let gate = hold_first(&f);
    f.runtime.request_compact(f.session).await.unwrap();
    entered(&gate).await;
    f.runtime
        .submit(f.session, Uuid::new_v4(), "stay queued on stop".into())
        .await
        .unwrap();
    f.runtime
        .stop(f.session, StopMode::Immediate)
        .await
        .unwrap();
    gate.release.notify_one();
    done(&f).await;
    let state = f.runtime.state_window(f.session).await.unwrap();
    assert_eq!(
        state["usage"]["compaction"]["history"][0]["reason"],
        "cancelled"
    );
    assert_eq!(state["controls"]["user_stopped"], true);
    assert_eq!(state["controls"]["budget_exhausted"], true);
    assert_eq!(f.mock.requests.lock().unwrap().len(), 1);

    f.runtime.install_catalog(
        Arc::new(ProviderRegistry::from_legacy(None, None)),
        CatalogSource::Config,
    );
    f.runtime.request_compact(f.session).await.unwrap();
    done(&f).await;
    let state = f.runtime.state_window(f.session).await.unwrap();
    assert_eq!(
        state["usage"]["compaction"]["history"][0]["reason"],
        "manual_compact_error"
    );
    assert_eq!(state["controls"]["budget_exhausted"], true);
}

#[tokio::test]
async fn stopped_compaction_preserves_input_and_survives_restart_and_two_turns() {
    let mut f = with_history(vec![
        l2_reply("durable summary"),
        text("answer"),
        text("done"),
    ])
    .await;
    f.runtime
        .stop(f.session, StopMode::Immediate)
        .await
        .unwrap();
    f.runtime
        .submit(f.session, Uuid::new_v4(), "queued message".into())
        .await
        .unwrap();
    let gate = hold_first(&f);
    assert_eq!(
        f.runtime.request_compact(f.session).await.unwrap()["running"],
        true
    );
    entered(&gate).await;
    assert_eq!(
        f.runtime.request_compact(f.session).await.unwrap()["already_queued"],
        true
    );
    assert_eq!(
        f.runtime.state(f.session).await.unwrap()["usage"]["compaction"]["manual_running"],
        true
    );
    gate.release.notify_one();
    done(&f).await;
    let h = events(&f).await;
    assert_eq!(f.mock.requests.lock().unwrap().len(), 1);
    assert!(
        !f.mock.requests.lock().unwrap()[0]
            .to_string()
            .contains("queued message")
    );
    assert!(!h.iter().any(|e| e.kind == "run.started"
        || e.kind == "model.response"
        || e.payload["purpose"] == "main" && e.kind == "request.snapshot"));
    assert!(
        h.iter()
            .any(|e| e.kind == crate::projection::CHECKPOINT_KIND)
    );
    assert!(controls(&f).await.user_stopped);
    let state = f.runtime.state_window(f.session).await.unwrap();
    let comp = &state["usage"]["compaction"];
    assert_eq!(comp["last_summary"]["mode"], "manual", "{comp}");
    assert_eq!(comp["manual_running"], false);
    assert!(
        comp["last_summary"]["before_estimate_tokens"].as_u64()
            > comp["last_summary"]["after_estimate_tokens"].as_u64()
    );
    reopen_fixture(&mut f).await;
    f.runtime.activate();
    assert!(controls(&f).await.user_stopped);
    f.runtime.resume(f.session, false).await.unwrap();
    done(&f).await;
    f.runtime
        .submit(f.session, Uuid::new_v4(), "follow up".into())
        .await
        .unwrap();
    done(&f).await;
    {
        let reqs = f.mock.requests.lock().unwrap();
        assert_eq!(reqs.len(), 3);
        for req in &reqs[1..] {
            let body = req.to_string();
            assert!(body.contains("durable summary"));
            assert!(!body.contains("old-0-"));
            assert!(body.contains("old-3-"));
            assert!(body.contains("queued message"));
        }
    }
    let replay = f.runtime.replay(f.session).await.unwrap();
    assert_eq!(replay["replayable"], true, "{replay}");
}

#[tokio::test]
async fn idle_compaction_does_not_lose_a_concurrent_submit() {
    let f = with_history(vec![l2_reply("idle summary"), text("done")]).await;
    let gate = hold_first(&f);
    f.runtime.request_compact(f.session).await.unwrap();
    entered(&gate).await;
    f.runtime
        .submit(f.session, Uuid::new_v4(), "queued while compacting".into())
        .await
        .unwrap();
    assert_eq!(f.mock.requests.lock().unwrap().len(), 1);
    gate.release.notify_one();
    done(&f).await;
    let reqs = f.mock.requests.lock().unwrap();
    assert_eq!(reqs.len(), 2);
    assert!(reqs[1].to_string().contains("idle summary"));
    assert!(reqs[1].to_string().contains("queued while compacting"));
}

#[tokio::test]
async fn during_final_response_compact_runs_after_the_turn_without_extra_input() {
    let f = with_history(vec![text("done"), l2_reply("post turn summary")]).await;
    let gate = hold_first(&f);
    f.runtime
        .submit(f.session, Uuid::new_v4(), "finish this".into())
        .await
        .unwrap();
    entered(&gate).await;
    assert_eq!(
        f.runtime.request_compact(f.session).await.unwrap()["queued"],
        true
    );
    gate.release.notify_one();
    done(&f).await;
    assert_eq!(f.mock.requests.lock().unwrap().len(), 2);
    assert!(
        events(&f)
            .await
            .iter()
            .any(|e| e.kind == crate::projection::CHECKPOINT_KIND)
    );
}

#[tokio::test]
async fn summary_budget_refusal_is_not_a_user_cancellation() {
    let f = with_history(vec![]).await;
    let mut settings = f.runtime.live_settings();
    settings.cumulative.max_tokens = Some(1);
    f.runtime
        .install_configuration(settings, f.runtime.live_prompts());
    f.runtime.request_compact(f.session).await.unwrap();
    done(&f).await;
    let state = f.runtime.state_window(f.session).await.unwrap();
    assert_eq!(
        state["usage"]["compaction"]["history"][0]["reason"],
        "budget_exhausted"
    );
    assert!(f.mock.requests.lock().unwrap().is_empty());
    assert!(
        !events(&f)
            .await
            .iter()
            .any(|e| e.kind == crate::projection::CHECKPOINT_KIND)
    );
}

#[tokio::test]
async fn compacting_cannot_leave_resume_active_without_a_runner() {
    let f = with_history(vec![l2_reply("summary")]).await;
    let gate = hold_first(&f);
    {
        let mut c = f.runtime.lock();
        let auto = &mut c.sessions.get_mut(&f.session).unwrap().auto_continue;
        auto.status = state::AutoContinueStatus::Paused;
        auto.max_rounds = 3;
    }
    f.runtime.request_compact(f.session).await.unwrap();
    entered(&gate).await;
    let result = f
        .runtime
        .set_auto_continue(f.session, auto_continue_tools::ControlAction::Resume)
        .await;
    gate.release.notify_one();
    done(&f).await;
    assert_eq!(result.unwrap_err().code, BUSY);
    assert_eq!(
        f.runtime.lock().sessions[&f.session].auto_continue.status,
        state::AutoContinueStatus::Paused
    );
    assert_eq!(f.mock.requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn cancelled_summary_cannot_publish_a_checkpoint() {
    let f = with_history(vec![l2_reply("cancel me")]).await;
    let gate = hold_first(&f);
    f.runtime.request_compact(f.session).await.unwrap();
    entered(&gate).await;
    f.runtime
        .stop(f.session, StopMode::Immediate)
        .await
        .unwrap();
    gate.release.notify_one();
    done(&f).await;
    assert!(
        !events(&f)
            .await
            .iter()
            .any(|e| e.kind == crate::projection::CHECKPOINT_KIND)
    );
    assert!(controls(&f).await.user_stopped);
}
