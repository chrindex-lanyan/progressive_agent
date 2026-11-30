use super::*;
use crate::team::PlanItemInput;

fn plan_item(title: &str, status: &str) -> PlanItemInput {
    PlanItemInput {
        id: None,
        title: title.into(),
        detail: String::new(),
        status: Some(status.into()),
        depends_on: Vec::new(),
        revision: None,
        blocked_reason: None,
        waiting_for: None,
        unblock_condition: None,
    }
}

fn blocked_item(title: &str) -> PlanItemInput {
    let mut item = plan_item(title, "blocked");
    item.blocked_reason = Some("waiting for an external review".into());
    item.waiting_for = Some("external review".into());
    item.unblock_condition = Some("the review is recorded".into());
    item
}

async fn set_plan(f: &Fixture, items: Vec<PlanItemInput>) {
    let session = f.session;
    f.runtime
        .db(move |s| s.set_plan(session, None, &items))
        .await
        .unwrap();
}

async fn wakes(f: &Fixture) -> Vec<crate::storage::TasknodeWake> {
    let session = f.session;
    f.runtime.db(move |s| s.list_wakes(session)).await.unwrap()
}

async fn runs(f: &Fixture) -> Vec<crate::journal::RunRecord> {
    let session = f.session;
    f.runtime.db(move |s| s.list_runs(session)).await.unwrap()
}

fn request_count(f: &Fixture) -> usize {
    f.mock.requests.lock().unwrap().len()
}

/// Mark the already-recovered fixture ready without racing an activate sweep.
fn mark_ready(f: &Fixture) {
    f.runtime
        .ready
        .store(true, std::sync::atomic::Ordering::SeqCst);
}

async fn completed_source(f: &Fixture) -> Uuid {
    let session = f.session;
    let source = Uuid::new_v4();
    f.runtime
        .db(move |s| {
            s.create_run(session, source)?;
            s.update_run(source, "completed", 1, 1, None)?;
            Ok(source)
        })
        .await
        .unwrap()
}

async fn no_wake_for_plan(items: Vec<PlanItemInput>) {
    let f = fixture(vec![text("finished")], RuntimeSettings::default()).await;
    set_plan(&f, items).await;
    submit(&f).await;
    done(&f).await;
    assert_eq!(request_count(&f), 1);
    assert!(wakes(&f).await.is_empty());
    assert!(
        events(&f)
            .await
            .iter()
            .all(|event| event.kind != "reminder.injected")
    );
}

#[tokio::test]
async fn natural_completion_creates_one_budgeted_continuation_with_reminder() {
    let f = fixture(
        vec![
            text("first turn is done"),
            calls(&[(
                "call-plan-done",
                "task.plan.set",
                json!({
                    "expected_revision":1,
                    "items":[{"title":"continue the pending work","status":"done"}]
                }),
            )]),
            text("continuation is done"),
        ],
        RuntimeSettings {
            max_steps: 3,
            ..RuntimeSettings::default()
        },
    )
    .await;
    set_plan(&f, vec![plan_item("continue the pending work", "pending")]).await;
    let interval_baseline = set_baseline_ago(&f, 601).await;
    submit(&f).await;
    done(&f).await;

    assert_eq!(request_count(&f), 3);
    let runs = runs(&f).await;
    assert_eq!(runs.len(), 2, "only one continuation run");
    assert!(runs.iter().all(|run| run.status == "completed"));
    assert_eq!(
        runs[1].steps, 3,
        "continuation seeded the first run's step and used two steps"
    );
    let plan = {
        let session = f.session;
        f.runtime.db(move |s| s.plan(session)).await.unwrap()
    };
    assert_eq!(plan.revision, 2);
    assert_eq!(plan.items[0].status, "done");
    assert_ne!(
        plan.last_reminded_at.as_deref(),
        Some(interval_baseline.as_str())
    );
    let occurrences = occurrences(&f).await;
    assert_eq!(occurrences.len(), 1);
    assert_eq!(occurrences[0].status, "delivered");
    let history = events(&f).await;
    let snapshot = history
        .iter()
        .find(|event| {
            event.kind == "request.snapshot"
                && event.payload["reminder"]["rule_id"] == "tasknode.self_stop"
        })
        .expect("self-stop snapshot");
    let delivery = history
        .iter()
        .find(|event| {
            event.kind == "injection.delivered"
                && event.payload["snapshot_event_id"] == snapshot.event_id.to_string()
        })
        .expect("self-stop delivery");
    assert_eq!(
        plan.last_reminded_at.as_deref(),
        delivery.payload["injected_at"].as_str()
    );
    assert_eq!(
        plan.last_checked_turn_id.as_deref(),
        snapshot.payload["step_id"].as_str()
    );
    assert_eq!(delivery.payload["target_agent_id"], f.session.to_string());

    let replay = f.runtime.replay(f.session).await.unwrap();
    assert_eq!(replay["replayable"], true);
    assert!(
        replay["projection_versions"]
            .as_array()
            .is_some_and(|v| !v.is_empty())
    );
    assert!(
        replay["requests"]
            .as_array()
            .unwrap()
            .iter()
            .all(|entry| entry["matches"] == true)
    );
    let built = crate::bundle::build_export(
        &f.runtime.store.lock().unwrap(),
        f.session,
        crate::bundle::ExportOptions::default(),
        &tokio_util::sync::CancellationToken::new(),
    )
    .unwrap();
    let exported = crate::bundle::verify_bundle(&built.bytes).unwrap();
    assert_eq!(exported["verified"], true);
    assert_eq!(exported["execution_authority"], false);
    assert_eq!(
        exported["replay"]["projection_versions"],
        replay["projection_versions"]
    );
    assert!(
        exported["replay"]["requests"]
            .as_array()
            .unwrap()
            .iter()
            .all(|entry| entry["matches"] == true)
    );
    let audits: Vec<_> = f
        .runtime
        .history(f.session)
        .await
        .unwrap()
        .into_iter()
        .filter(|event| event.kind == "tasknode.updated")
        .collect();
    assert!(
        audits.iter().any(|event| {
            event.payload["revision"] == 2
                && event.payload["status"] == "done"
                && event.payload["counts"]["total"] == 1
                && event.payload["counts"]["done"] == 1
        }),
        "successful plan set must append best-effort tasknode.updated"
    );
    assert!(
        audits
            .iter()
            .any(|event| event.payload["status"] == "deleted"),
        "full replacement must audit deleted node ids"
    );

    let wakes = wakes(&f).await;
    assert_eq!(wakes.len(), 1, "one wake per source natural completion");
    assert_eq!(wakes[0].status, "delivered");
    assert_eq!(wakes[0].source_turn_id, runs[0].id);
    assert_eq!(wakes[0].claimed_run_id, Some(runs[1].id));

    let history = events(&f).await;
    let reminder = history
        .iter()
        .find(|event| {
            event.kind == "reminder.injected" && event.payload["rule_id"] == "tasknode.self_stop"
        })
        .expect("reminder injected");
    assert_eq!(reminder.payload["rule_id"], "tasknode.self_stop");
    assert_eq!(reminder.payload["source_turn_id"], runs[0].id.to_string());
    assert_eq!(reminder.payload["created_at"], wakes[0].created_at);
    assert!(reminder.payload["injected_at"].is_string());
    assert_eq!(reminder.payload["message"]["role"], "user");
    let rendered = reminder.payload["message"]["content"].as_str().unwrap();
    assert!(rendered.contains("source=system_reminder"));
    assert!(rendered.contains("created_at="));
    assert!(rendered.contains("injected_at="));

    let snapshot = history
        .iter()
        .find(|event| {
            event.kind == "request.snapshot"
                && event.payload["reminder"]["event_id"] == reminder.event_id.to_string()
        })
        .expect("continuation snapshot binds the reminder auxiliary");
    assert!(
        snapshot.payload["auxiliary_messages_asset"].is_object(),
        "reminder is frozen as an auxiliary message"
    );
    assert!(
        snapshot.payload["context_event_ids"]
            .as_array()
            .is_some_and(|ids| ids
                .iter()
                .all(|id| id != &json!(reminder.event_id.to_string()))),
        "reminder is not an input/history event in its own snapshot"
    );
    assert!(
        snapshot.payload["input_ids"]
            .as_array()
            .is_some_and(Vec::is_empty),
        "reminder must not occupy input_ids"
    );
    assert!(
        snapshot.seq.parse::<u64>().unwrap() < reminder.seq.parse::<u64>().unwrap(),
        "snapshot must precede reminder.injected"
    );
    let delivery = history
        .iter()
        .find(|event| {
            event.kind == "injection.delivered"
                && event.payload["source_event_seq"] == reminder.seq
                && event.payload["message_id"] == reminder.event_id.to_string()
        })
        .expect("delivery after reminder");
    assert_eq!(
        delivery.payload["snapshot_event_id"],
        snapshot.event_id.to_string()
    );
    assert!(
        reminder.seq.parse::<u64>().unwrap() < delivery.seq.parse::<u64>().unwrap(),
        "reminder must precede delivery"
    );
}

#[tokio::test]
async fn cumulative_limit_blocks_natural_continuation_without_another_provider_call() {
    let mut settings = RuntimeSettings::default();
    settings.cumulative.max_requests = Some(1);
    let f = fixture(
        vec![text("first turn finished"), text("must not send")],
        settings,
    )
    .await;
    set_plan(&f, vec![plan_item("pending work", "pending")]).await;
    submit(&f).await;
    done(&f).await;
    assert_eq!(request_count(&f), 1);
    assert!(controls(&f).await.budget_exhausted);
    let state = f.runtime.state(f.session).await.unwrap();
    assert_eq!(state["usage"]["cumulative"]["requests"], 1);
    assert_eq!(state["usage"]["cumulative"]["reported_tokens"], 2);
    assert!(
        runs(&f)
            .await
            .iter()
            .any(|run| run.reason.as_deref() == Some("budget_exhausted"))
    );
}

#[tokio::test]
async fn empty_done_and_valid_blocked_plans_do_not_wake() {
    no_wake_for_plan(Vec::new()).await;
    no_wake_for_plan(vec![plan_item("finished", "done")]).await;
    no_wake_for_plan(vec![blocked_item("blocked")]).await;
}

#[tokio::test]
async fn activate_with_no_pending_work_does_not_create_an_owner_or_run() {
    let f = fixture(Vec::new(), RuntimeSettings::default()).await;
    f.runtime.activate();
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert!(
        f.runtime
            .lock()
            .sessions
            .get(&f.session)
            .is_none_or(|state| state.owner.is_none())
    );
    assert!(request_count(&f) == 0);
    assert!(runs(&f).await.is_empty());
    assert!(wakes(&f).await.is_empty());
}

#[tokio::test]
async fn pending_user_input_cancels_a_pending_wake_before_start() {
    let f = fixture(vec![text("user turn")], RuntimeSettings::default()).await;
    mark_ready(&f);
    set_plan(&f, vec![blocked_item("blocked")]).await;
    let session = f.session;
    f.runtime
        .db(move |s| {
            s.enqueue_self_stop_wake(session, Uuid::new_v4(), 0, 0, 0, 0, 0, Uuid::new_v4())
        })
        .await
        .unwrap();
    f.runtime
        .submit(f.session, Uuid::new_v4(), "user wins".into())
        .await
        .unwrap();
    done(&f).await;
    let wakes = wakes(&f).await;
    assert_eq!(wakes.len(), 1);
    assert_eq!(wakes[0].status, "cancelled");
    assert_eq!(
        wakes[0].cancel_reason.as_deref(),
        Some("pending_user_input")
    );
    assert_eq!(request_count(&f), 1);
    assert!(
        events(&f)
            .await
            .iter()
            .all(|event| event.kind != "reminder.injected")
    );
}

#[tokio::test]
async fn no_work_runner_does_not_start_an_existing_pending_wake() {
    let f = fixture(Vec::new(), RuntimeSettings::default()).await;
    mark_ready(&f);
    let session = f.session;
    f.runtime
        .db(move |s| {
            s.enqueue_self_stop_wake(session, Uuid::new_v4(), 0, 0, 0, 0, 0, Uuid::new_v4())
        })
        .await
        .unwrap();
    f.runtime.kick(f.session);
    done(&f).await;
    assert_eq!(request_count(&f), 0);
    assert!(runs(&f).await.is_empty());
    let wakes = wakes(&f).await;
    assert_eq!(wakes.len(), 1);
    assert_eq!(wakes[0].status, "pending");
}

#[tokio::test]
async fn wake_budget_is_seeded_not_reset() {
    let f = fixture(
        vec![text("seeded continuation")],
        RuntimeSettings {
            max_steps: 2,
            ..RuntimeSettings::default()
        },
    )
    .await;
    set_plan(&f, vec![plan_item("pending", "pending")]).await;
    mark_ready(&f);
    let session = f.session;
    let source = completed_source(&f).await;
    let wake = f
        .runtime
        .db(move |s| s.enqueue_self_stop_wake(session, source, 0, 1, 1, 0, 0, Uuid::new_v4()))
        .await
        .unwrap();
    f.runtime.start_pending_wake(f.session).await.unwrap();
    done(&f).await;
    let runs = runs(&f).await;
    let continuation = runs.iter().find(|run| run.id != source).unwrap();
    assert_eq!(runs.iter().filter(|run| run.id != source).count(), 1);
    assert_eq!(continuation.steps, 2, "seeded step plus this step");
    assert_eq!(continuation.requests, 2, "seeded request plus this request");
    let wake = f
        .runtime
        .db(move |s| s.wake(wake.id))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(wake.status, "delivered");
    assert_eq!(request_count(&f), 1);
}

#[tokio::test]
async fn exhausted_wake_budget_cancels_without_run_or_model_request() {
    let f = fixture(
        Vec::new(),
        RuntimeSettings {
            max_steps: 1,
            ..RuntimeSettings::default()
        },
    )
    .await;
    set_plan(&f, vec![plan_item("pending", "pending")]).await;
    mark_ready(&f);
    let session = f.session;
    let source = completed_source(&f).await;
    let wake = f
        .runtime
        .db(move |s| s.enqueue_self_stop_wake(session, source, 0, 1, 0, 0, 0, Uuid::new_v4()))
        .await
        .unwrap();
    f.runtime.start_pending_wake(f.session).await.unwrap();
    assert_eq!(request_count(&f), 0);
    assert!(
        runs(&f).await.iter().all(|run| run.id == source),
        "no continuation run"
    );
    let wake = f
        .runtime
        .db(move |s| s.wake(wake.id))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(wake.status, "cancelled");
    assert_eq!(wake.cancel_reason.as_deref(), Some("budget_exhausted"));
    assert!(controls(&f).await.budget_exhausted);
}

#[tokio::test]
async fn recovery_cancels_a_claimed_continuation_whose_run_was_interrupted() {
    let f = fixture(Vec::new(), RuntimeSettings::default()).await;
    set_plan(&f, vec![plan_item("pending", "pending")]).await;
    let session = f.session;
    let source = Uuid::new_v4();
    let continuation = Uuid::new_v4();
    let wake = f
        .runtime
        .db(move |s| {
            s.create_run(session, source)?;
            s.update_run(source, "completed", 1, 1, None)?;
            let wake = s.enqueue_self_stop_wake(session, source, 0, 1, 1, 0, 0, Uuid::new_v4())?;
            let claimed = s.claim_pending_wake(session, 60_000)?.unwrap();
            assert_eq!(claimed.id, wake.id);
            s.attach_wake_run(wake.id, continuation)?;
            s.create_run(session, continuation)?;
            s.update_run(continuation, "interrupted", 1, 1, Some("process_restart"))?;
            Ok(wake)
        })
        .await
        .unwrap();
    f.runtime.recover_tasknode_wakes(session).await.unwrap();
    let wake = f
        .runtime
        .db(move |s| s.wake(wake.id))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(wake.status, "cancelled");
    assert_eq!(
        wake.cancel_reason.as_deref(),
        Some("continuation_interrupted")
    );
}

#[path = "tasknode_recovery.rs"]
mod recovery_tests;

#[tokio::test]
async fn activate_then_immediate_drain_runs_pending_input_exactly_once() {
    let f = fixture(
        vec![text("activated user turn")],
        RuntimeSettings::default(),
    )
    .await;
    let session = f.session;
    f.runtime
        .submit(session, Uuid::new_v4(), "queued before activation".into())
        .await
        .unwrap();
    f.runtime.activate();
    // No sleep: drain must include the activation sweep itself and its runner.
    f.runtime.drain(Duration::from_secs(8)).await;
    assert!(
        f.runtime
            .lock()
            .sessions
            .get(&session)
            .is_none_or(|state| state.owner.is_none())
    );
    assert_eq!(request_count(&f), 1);
    assert_eq!(
        events(&f)
            .await
            .iter()
            .filter(|event| event.kind == "user.message")
            .count(),
        1
    );
}

#[tokio::test]
async fn wake_start_rejects_a_noncompleted_source_run() {
    let f = fixture(Vec::new(), RuntimeSettings::default()).await;
    set_plan(&f, vec![plan_item("pending", "pending")]).await;
    mark_ready(&f);
    let session = f.session;
    let source = Uuid::new_v4();
    let wake = f
        .runtime
        .db(move |s| {
            s.create_run(session, source)?;
            s.enqueue_self_stop_wake(session, source, 0, 0, 0, 0, 0, Uuid::new_v4())
        })
        .await
        .unwrap();
    f.runtime.start_pending_wake(session).await.unwrap();
    assert_eq!(request_count(&f), 0);
    let wake = f
        .runtime
        .db(move |s| s.wake(wake.id))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(wake.status, "cancelled");
    assert_eq!(
        wake.cancel_reason.as_deref(),
        Some("source_run_not_completed")
    );
}

#[tokio::test]
async fn ready_activation_starts_an_existing_pending_wake_once() {
    let f = fixture(
        vec![text("activated wake")],
        RuntimeSettings {
            max_steps: 1,
            ..RuntimeSettings::default()
        },
    )
    .await;
    set_plan(&f, vec![plan_item("pending", "pending")]).await;
    let session = f.session;
    let source = completed_source(&f).await;
    let wake = f
        .runtime
        .db(move |s| s.enqueue_self_stop_wake(session, source, 0, 0, 0, 0, 0, Uuid::new_v4()))
        .await
        .unwrap();
    f.runtime.activate();
    f.runtime.drain(Duration::from_secs(8)).await;
    assert_eq!(request_count(&f), 1);
    assert!(
        f.runtime
            .lock()
            .sessions
            .get(&session)
            .is_none_or(|state| state.owner.is_none())
    );
    let wake = f
        .runtime
        .db(move |s| s.wake(wake.id))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(wake.status, "delivered");
}

#[tokio::test]
async fn user_kick_cannot_be_overwritten_by_wake_admission_gate() {
    let f = fixture(vec![text("user wins")], RuntimeSettings::default()).await;
    set_plan(&f, vec![plan_item("pending", "pending")]).await;
    mark_ready(&f);
    let session = f.session;
    let source = completed_source(&f).await;
    let wake = f
        .runtime
        .db(move |s| s.enqueue_self_stop_wake(session, source, 0, 0, 0, 0, 0, Uuid::new_v4()))
        .await
        .unwrap();
    let gate = Arc::new(WakeAdmissionGate {
        entered: tokio::sync::Notify::new(),
        release: tokio::sync::Notify::new(),
    });
    *f.runtime.wake_admission_gate.lock().unwrap() = Some(gate.clone());
    let runtime = f.runtime.clone();
    let start = tokio::spawn(async move { runtime.start_pending_wake(session).await });
    gate.entered.notified().await;
    // The wake start already passed its plan check. Blocking the plan now keeps
    // the user turn from generating a second wake after it wins ownership.
    set_plan(&f, vec![blocked_item("blocked")]).await;
    f.runtime
        .submit(session, Uuid::new_v4(), "user owner wins".into())
        .await
        .unwrap();
    // Deterministically let the user run finish first, then release the wake
    // admission gate. The cancelled claimed wake must not create a NoWork run.
    f.runtime.drain(Duration::from_secs(8)).await;
    assert!(
        f.runtime
            .lock()
            .sessions
            .get(&session)
            .is_none_or(|state| state.owner.is_none())
    );
    gate.release.notify_one();
    start.await.unwrap().unwrap();
    done(&f).await;
    assert_eq!(request_count(&f), 1);
    let runs = runs(&f).await;
    assert_eq!(
        runs.iter().filter(|run| run.id != source).count(),
        1,
        "only the user run; no continuation"
    );
    let wake = f
        .runtime
        .db(move |s| s.wake(wake.id))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(wake.status, "cancelled");
    assert_eq!(wake.cancel_reason.as_deref(), Some("pending_user_input"));
    assert!(
        f.runtime
            .lock()
            .sessions
            .get(&session)
            .is_none_or(|state| state.owner.is_none())
    );
}

#[tokio::test]
async fn prepare_failure_after_auxiliary_preparation_leaves_no_orphan_reminder() {
    let f = fixture(
        vec![text("first natural turn"), text("ordinary next turn")],
        RuntimeSettings::default(),
    )
    .await;
    set_plan(&f, vec![plan_item("pending", "pending")]).await;
    let gate = Arc::new(PostInjectionGate {
        entered: tokio::sync::Notify::new(),
        release: tokio::sync::Notify::new(),
        fail: true,
    });
    *f.runtime.post_injection_gate.lock().unwrap() = Some(gate.clone());
    submit(&f).await;
    gate.entered.notified().await;
    gate.release.notify_one();
    done(&f).await;
    *f.runtime.post_injection_gate.lock().unwrap() = None;

    let wake = wakes(&f).await;
    assert_eq!(wake.len(), 1);
    assert_eq!(wake[0].status, "cancelled");
    assert_eq!(
        wake[0].cancel_reason.as_deref(),
        Some("runtime_step_failed")
    );
    let history = events(&f).await;
    assert!(
        history
            .iter()
            .all(|event| event.kind != "reminder.injected"),
        "failed prepare must not journal a reminder"
    );
    assert!(
        history
            .iter()
            .all(|event| event.kind != "injection.delivered"),
        "failed prepare must not claim delivery"
    );

    set_plan(&f, vec![blocked_item("blocked")]).await;
    f.runtime
        .submit(f.session, Uuid::new_v4(), "ordinary next turn".into())
        .await
        .unwrap();
    done(&f).await;
    assert_eq!(request_count(&f), 2);
    {
        let requests = f.mock.requests.lock().unwrap();
        assert!(
            !serde_json::to_string(&requests[1])
                .unwrap()
                .contains("source=system_reminder"),
            "orphan reminder leaked into the next ordinary request"
        );
    }
    let replay = f.runtime.replay(f.session).await.unwrap();
    assert_eq!(replay["replayable"], true);
    assert!(
        replay["requests"]
            .as_array()
            .unwrap()
            .iter()
            .all(|entry| entry["matches"] == true)
    );
    let built = crate::bundle::build_export(
        &f.runtime.store.lock().unwrap(),
        f.session,
        crate::bundle::ExportOptions::default(),
        &tokio_util::sync::CancellationToken::new(),
    )
    .unwrap();
    let exported = crate::bundle::verify_bundle(&built.bytes).unwrap();
    assert_eq!(exported["verified"], true);
}

#[test]
fn legacy_blocked_missing_fields_is_actionable_but_complete_blocked_is_not() {
    let legacy = crate::team::PlanItem {
        id: Uuid::new_v4(),
        title: "legacy blocked".into(),
        detail: String::new(),
        status: "blocked".into(),
        depends_on: Vec::new(),
        revision: 1,
        order_index: 0,
        blocked_reason: None,
        waiting_for: None,
        unblock_condition: None,
        created_at: "2026-01-01T00:00:00Z".into(),
        updated_at: "2026-01-01T00:00:00Z".into(),
        completed_at: None,
    };
    assert!(
        crate::runtime::tasknode::plan_node_actionable(&legacy),
        "a blocked row missing the three repair fields remains actionable"
    );
    let complete = crate::team::PlanItem {
        blocked_reason: Some("waiting for review".into()),
        waiting_for: Some("review".into()),
        unblock_condition: Some("review recorded".into()),
        ..legacy
    };
    assert!(!crate::runtime::tasknode::plan_node_actionable(&complete));
}

#[tokio::test]
async fn stop_after_snapshot_keeps_delivery_fact_without_model_call() {
    let f = fixture(
        vec![text("first natural turn"), text("must not run")],
        RuntimeSettings::default(),
    )
    .await;
    set_plan(&f, vec![plan_item("pending", "pending")]).await;
    let gate = Arc::new(PostSnapshotGate {
        entered: tokio::sync::Notify::new(),
        release: tokio::sync::Notify::new(),
    });
    *f.runtime.post_snapshot_gate.lock().unwrap() = Some(gate.clone());
    submit(&f).await;
    gate.entered.notified().await;
    f.runtime
        .stop(f.session, StopMode::Immediate)
        .await
        .unwrap();
    gate.release.notify_one();
    done(&f).await;
    *f.runtime.post_snapshot_gate.lock().unwrap() = None;
    assert_eq!(
        request_count(&f),
        1,
        "stopped continuation never calls model"
    );
    let history = events(&f).await;
    assert!(
        history
            .iter()
            .any(|event| event.kind == "reminder.injected")
    );
    assert!(
        history
            .iter()
            .any(|event| event.kind == "injection.delivered")
    );
    assert!(
        wakes(&f)
            .await
            .iter()
            .all(|wake| wake.status == "delivered")
    );
}

#[tokio::test]
async fn unbound_reminder_is_not_history_in_next_turn_or_export() {
    let f = fixture(vec![text("ordinary turn")], RuntimeSettings::default()).await;
    set_plan(&f, vec![blocked_item("blocked")]).await;
    let session = f.session;
    let created = "2026-01-01T00:00:00Z";
    let injected = "2026-01-01T00:00:01Z";
    let message = crate::context::render_harness_message(
        crate::context::HarnessOrigin::SystemReminder,
        created,
        injected,
        "legacy orphan reminder",
    )
    .unwrap();
    f.runtime
        .append(
            session,
            "reminder.injected",
            json!({
                "rule_id":"tasknode.self_stop","trigger":"self_stop",
                "source_turn_id":Uuid::new_v4(),"tasknode_revision":0,"kind":"tasknode",
                "text":"legacy orphan reminder","target_agent_id":session,
                "created_at":created,"injected_at":injected,"timezone":"UTC",
                "message":message,
            }),
        )
        .await
        .unwrap();
    mark_ready(&f);
    f.runtime
        .submit(session, Uuid::new_v4(), "ordinary after orphan".into())
        .await
        .unwrap();
    done(&f).await;
    let request = serde_json::to_string(&f.mock.requests.lock().unwrap()[0]).unwrap();
    assert!(!request.contains("source=system_reminder"));
    assert_eq!(f.runtime.replay(session).await.unwrap()["replayable"], true);
    let built = crate::bundle::build_export(
        &f.runtime.store.lock().unwrap(),
        session,
        crate::bundle::ExportOptions::default(),
        &tokio_util::sync::CancellationToken::new(),
    )
    .unwrap();
    let exported = crate::bundle::verify_bundle(&built.bytes).unwrap();
    assert_eq!(exported["verified"], true);
}

#[tokio::test]
async fn submit_after_admitted_and_before_final_fence_processes_user_input() {
    let f = fixture(vec![text("user input wins")], RuntimeSettings::default()).await;
    set_plan(&f, vec![plan_item("pending", "pending")]).await;
    mark_ready(&f);
    let session = f.session;
    let source = completed_source(&f).await;
    let wake = f
        .runtime
        .db(move |s| s.enqueue_self_stop_wake(session, source, 0, 0, 0, 0, 0, Uuid::new_v4()))
        .await
        .unwrap();
    let gate = Arc::new(WakeFinalGate {
        entered: tokio::sync::Notify::new(),
        release: tokio::sync::Notify::new(),
    });
    *f.runtime.wake_final_gate.lock().unwrap() = Some(gate.clone());
    let runtime = f.runtime.clone();
    let start = tokio::spawn(async move { runtime.start_pending_wake(session).await });
    gate.entered.notified().await;
    set_plan(&f, vec![blocked_item("blocked")]).await;
    f.runtime
        .submit(session, Uuid::new_v4(), "user input wins".into())
        .await
        .unwrap();
    gate.release.notify_one();
    start.await.unwrap().unwrap();
    done(&f).await;
    assert_eq!(request_count(&f), 1);
    let runs = runs(&f).await;
    assert_eq!(runs.iter().filter(|run| run.id != source).count(), 1);
    let wake = f
        .runtime
        .db(move |s| s.wake(wake.id))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(wake.status, "cancelled");
    assert_eq!(wake.cancel_reason.as_deref(), Some("pending_user_input"));
}

#[tokio::test]
async fn stop_between_snapshot_and_delivery_finalizes_delivery_without_model() {
    let f = fixture(
        vec![text("first natural turn"), text("must not run")],
        RuntimeSettings::default(),
    )
    .await;
    set_plan(&f, vec![plan_item("pending", "pending")]).await;
    let gate = Arc::new(PreDeliveryGate {
        entered: tokio::sync::Notify::new(),
        release: tokio::sync::Notify::new(),
    });
    *f.runtime.pre_delivery_gate.lock().unwrap() = Some(gate.clone());
    submit(&f).await;
    gate.entered.notified().await;
    f.runtime
        .stop(f.session, StopMode::Immediate)
        .await
        .unwrap();
    gate.release.notify_one();
    done(&f).await;
    assert_eq!(
        request_count(&f),
        1,
        "stopped continuation never calls model"
    );
    let history = events(&f).await;
    assert!(
        history
            .iter()
            .any(|event| event.kind == "injection.delivered")
    );
    assert!(
        wakes(&f)
            .await
            .iter()
            .all(|wake| wake.status == "delivered")
    );
}

#[tokio::test]
async fn submit_between_snapshot_and_delivery_finalizes_and_defers_model() {
    let f = fixture(
        vec![text("first natural turn"), text("user turn wins")],
        RuntimeSettings::default(),
    )
    .await;
    set_plan(&f, vec![plan_item("pending", "pending")]).await;
    let gate = Arc::new(PreDeliveryGate {
        entered: tokio::sync::Notify::new(),
        release: tokio::sync::Notify::new(),
    });
    *f.runtime.pre_delivery_gate.lock().unwrap() = Some(gate.clone());
    submit(&f).await;
    gate.entered.notified().await;
    set_plan(&f, vec![blocked_item("blocked")]).await;
    f.runtime
        .submit(f.session, Uuid::new_v4(), "user turn wins".into())
        .await
        .unwrap();
    gate.release.notify_one();
    done(&f).await;
    assert_eq!(request_count(&f), 2, "no continuation model request");
    let user = serde_json::to_string(&f.mock.requests.lock().unwrap()[1]).unwrap();
    assert!(user.contains("user turn wins"));
    assert!(
        wakes(&f)
            .await
            .iter()
            .all(|wake| wake.status == "delivered")
    );
}

#[tokio::test]
async fn cancelled_claimed_with_snapshot_still_finalizes_delivery() {
    let f = fixture(
        vec![text("first natural turn"), text("must not run")],
        RuntimeSettings::default(),
    )
    .await;
    set_plan(&f, vec![plan_item("pending", "pending")]).await;
    let gate = Arc::new(PreDeliveryGate {
        entered: tokio::sync::Notify::new(),
        release: tokio::sync::Notify::new(),
    });
    *f.runtime.pre_delivery_gate.lock().unwrap() = Some(gate.clone());
    submit(&f).await;
    gate.entered.notified().await;
    // Simulate a legacy/racing cancellation that bypassed the snapshot-aware
    // control path. Delivery finalization must still win over cancel.
    f.runtime
        .db(move |s| s.cancel_unsettled_wakes(f.session, "forced_cancel"))
        .await
        .unwrap();
    f.runtime
        .stop(f.session, StopMode::Immediate)
        .await
        .unwrap();
    gate.release.notify_one();
    done(&f).await;
    assert_eq!(request_count(&f), 1);
    assert!(
        wakes(&f)
            .await
            .iter()
            .all(|wake| wake.status == "delivered")
    );
    assert!(
        events(&f)
            .await
            .iter()
            .any(|event| event.kind == "injection.delivered")
    );
}

#[tokio::test]
async fn submit_after_final_input_fence_still_runs_the_user_turn() {
    let f = fixture(vec![text("user turn survives")], RuntimeSettings::default()).await;
    set_plan(&f, vec![plan_item("pending", "pending")]).await;
    mark_ready(&f);
    let session = f.session;
    let source = completed_source(&f).await;
    let wake = f
        .runtime
        .db(move |s| s.enqueue_self_stop_wake(session, source, 0, 0, 0, 0, 0, Uuid::new_v4()))
        .await
        .unwrap();
    let gate = Arc::new(WakeSpawnGate {
        entered: tokio::sync::Notify::new(),
        release: tokio::sync::Notify::new(),
    });
    *f.runtime.wake_spawn_gate.lock().unwrap() = Some(gate.clone());
    let runtime = f.runtime.clone();
    let start = tokio::spawn(async move { runtime.start_pending_wake(session).await });
    gate.entered.notified().await;
    set_plan(&f, vec![blocked_item("blocked")]).await;
    f.runtime
        .submit(session, Uuid::new_v4(), "user turn survives".into())
        .await
        .unwrap();
    gate.release.notify_one();
    start.await.unwrap().unwrap();
    done(&f).await;
    assert_eq!(request_count(&f), 1);
    let request = serde_json::to_string(&f.mock.requests.lock().unwrap()[0]).unwrap();
    assert!(request.contains("user turn survives"));
    let runs = runs(&f).await;
    assert_eq!(runs.iter().filter(|run| run.id != source).count(), 1);
    let wake = f
        .runtime
        .db(move |s| s.wake(wake.id))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(wake.status, "cancelled");
    assert_eq!(wake.cancel_reason.as_deref(), Some("pending_user_input"));
}

#[tokio::test]
async fn stop_at_wake_spawn_gate_creates_no_empty_run() {
    let f = fixture(Vec::new(), RuntimeSettings::default()).await;
    set_plan(&f, vec![plan_item("pending", "pending")]).await;
    mark_ready(&f);
    let session = f.session;
    let source = completed_source(&f).await;
    let wake = f
        .runtime
        .db(move |s| s.enqueue_self_stop_wake(session, source, 0, 0, 0, 0, 0, Uuid::new_v4()))
        .await
        .unwrap();
    let gate = Arc::new(WakeSpawnGate {
        entered: tokio::sync::Notify::new(),
        release: tokio::sync::Notify::new(),
    });
    *f.runtime.wake_spawn_gate.lock().unwrap() = Some(gate.clone());
    let runtime = f.runtime.clone();
    let start = tokio::spawn(async move { runtime.start_pending_wake(session).await });
    gate.entered.notified().await;
    f.runtime.stop(session, StopMode::Immediate).await.unwrap();
    gate.release.notify_one();
    start.await.unwrap().unwrap();
    done(&f).await;
    assert_eq!(request_count(&f), 0);
    let runs = runs(&f).await;
    assert_eq!(runs.iter().filter(|run| run.id != source).count(), 0);
    let wake = f
        .runtime
        .db(move |s| s.wake(wake.id))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(wake.status, "cancelled");
    assert_eq!(wake.cancel_reason.as_deref(), Some("user_stopped"));
}

#[tokio::test]
async fn settle_propagates_snapshot_finalization_errors_and_poisons_runner() {
    let f = fixture(
        vec![text("first natural turn"), text("must not run")],
        RuntimeSettings::default(),
    )
    .await;
    set_plan(&f, vec![plan_item("pending", "pending")]).await;
    let gate = Arc::new(PreDeliveryGate {
        entered: tokio::sync::Notify::new(),
        release: tokio::sync::Notify::new(),
    });
    *f.runtime.pre_delivery_gate.lock().unwrap() = Some(gate.clone());
    submit(&f).await;
    gate.entered.notified().await;
    let session = f.session;
    let history = f.runtime.history(session).await.unwrap();
    let snapshot = history
        .iter()
        .find(|event| {
            event.kind == "request.snapshot"
                && event.payload["purpose"] == "main"
                && event.payload["reminder"].is_object()
        })
        .unwrap()
        .clone();
    let event_id = snapshot.payload["reminder"]["event_id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    let mut bad = snapshot.payload["reminder"].clone();
    if let Some(object) = bad.as_object_mut() {
        object.remove("wake_id");
        object.remove("event_id");
        object.remove("run_id");
    }
    bad["rule_id"] = json!("tampered.rule");
    bad["message"] = json!({"role":"user","content":"tampered reminder"});
    f.runtime
        .append_id(session, event_id, "reminder.injected", bad)
        .await
        .unwrap();
    gate.release.notify_one();
    for _ in 0..200 {
        if f.runtime.is_poisoned() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(f.runtime.is_poisoned(), "settle error must poison runner");
}

async fn set_baseline_ago(f: &Fixture, seconds: i64) -> String {
    let session = f.session;
    let value = (chrono::Utc::now() - chrono::Duration::seconds(seconds))
        .to_rfc3339_opts(chrono::SecondsFormat::Micros, true);
    let stored = value.clone();
    f.runtime
        .db(move |s| s.set_plan_last_reminded_for_test(session, Some(&stored)))
        .await
        .unwrap();
    value
}

async fn occurrences(f: &Fixture) -> Vec<crate::storage::TasknodeOccurrence> {
    let session = f.session;
    f.runtime
        .db(move |s| s.list_occurrences(session))
        .await
        .unwrap()
}

async fn seed_large_listing(f: &Fixture) {
    let directory = f.workspace.join("large-listing");
    std::fs::create_dir(&directory).unwrap();
    for index in 0..256 {
        std::fs::write(
            directory.join(format!("entry-{index:04}-{}", "n".repeat(200))),
            b"",
        )
        .unwrap();
    }
    submit(f).await;
    done(f).await;
    assert_eq!(request_count(f), 2);
}

fn reminder_compaction_settings(l2: bool) -> RuntimeSettings {
    RuntimeSettings {
        max_steps: 1,
        context_budget_tokens: Some(
            24000
                + H06_TOOL_SCHEMA_BUDGET_DELTA
                + H10_TOOL_SCHEMA_BUDGET_DELTA
                + R01_TOOL_SCHEMA_BUDGET_DELTA
                + DESCRIPTION_TOOL_SCHEMA_BUDGET_DELTA
                + job_notice_main_schema_budget_delta(),
        ),
        compaction: crate::compaction::CompactionSettings {
            enabled: true,
            l1_enabled: !l2,
            l2_enabled: l2,
            l1_keep_recent_messages: 2,
            ..Default::default()
        },
        ..Default::default()
    }
}

async fn assert_reminder_requests_replay(f: &Fixture) {
    assert!(!controls(f).await.budget_exhausted);
    let requests = f.mock.requests.lock().unwrap().clone();
    let history = events(f).await;
    assert!(
        !history
            .iter()
            .any(|event| event.kind == crate::context::CLOCK_NOTICE_EVENT),
        "the task-plan interval and self-stop reminders do not start or advance the clock cadence"
    );
    let snapshots: Vec<_> = history
        .into_iter()
        .filter(|event| event.kind == "request.snapshot")
        .collect();
    assert_eq!(requests.len(), snapshots.len());
    for (request, snapshot) in requests.iter().zip(&snapshots) {
        let reference =
            serde_json::from_value(snapshot.payload["request_body_asset"].clone()).unwrap();
        let bytes = f
            .runtime
            .store
            .lock()
            .unwrap()
            .read_asset(&reference)
            .unwrap();
        assert_eq!(request, &serde_json::from_slice::<Value>(&bytes).unwrap());
    }
    let replay = f.runtime.replay(f.session).await.unwrap();
    assert_eq!(replay["replayable"], true);
    assert!(
        replay["requests"]
            .as_array()
            .unwrap()
            .iter()
            .all(|request| request["matches"] == true)
    );
}

#[tokio::test]
async fn l1_compaction_preserves_due_interval_auxiliary() {
    let f = fixture(
        vec![
            calls(&[(
                "large-list",
                "file.list",
                json!({"path":"large-listing", "limit":256}),
            )]),
            text("seed complete"),
            text("interval complete"),
        ],
        RuntimeSettings {
            context_budget_tokens: Some(300000),
            ..Default::default()
        },
    )
    .await;
    seed_large_listing(&f).await;
    m3_combination_tests::checkpoint(&f).await;
    f.runtime
        .install_runtime_settings(reminder_compaction_settings(false));
    set_plan(&f, vec![plan_item("interval work", "pending")]).await;
    set_baseline_ago(&f, 601).await;
    submit(&f).await;
    done(&f).await;
    assert_eq!(request_count(&f), 3);
    let history = events(&f).await;
    let snapshot = history
        .iter()
        .find(|event| {
            event.kind == "request.snapshot"
                && event.payload["reminder"]["rule_id"] == "tasknode.interval"
        })
        .unwrap();
    assert_eq!(snapshot.payload["projection_version"], 3);
    assert!(snapshot.payload.get("progress_summary_asset").is_some());
    assert_eq!(
        f.mock.requests.lock().unwrap()[2]
            .to_string()
            .matches("M3 independent checkpoint")
            .count(),
        1
    );
    assert!(
        snapshot.payload["context_plan_summary"]["l1"]["transforms"]
            .as_u64()
            .unwrap()
            > 0
    );
    assert!(!history.iter().any(|event| event.kind == "context.summary"));
    assert_eq!(occurrences(&f).await[0].status, "delivered");
    assert_reminder_requests_replay(&f).await;
}

#[tokio::test]
async fn l2_compaction_preserves_self_stop_auxiliary() {
    let f = fixture(
        vec![l2_reply("bounded continuation"), text("wake complete")],
        RuntimeSettings {
            max_requests: 2,
            // Keep the frozen legacy model window above the later Harness
            // gate, which also charges the independent progress reference.
            context_budget_tokens: Some(300000),
            ..reminder_compaction_settings(true)
        },
    )
    .await;
    set_plan(&f, vec![plan_item("wake work", "pending")]).await;
    f.runtime.hydrate(f.session).await.unwrap();
    f.runtime.bind_session_model(f.session).await.unwrap();
    for content in [
        "old".repeat(2000),
        "old".repeat(2000),
        "old".repeat(2000),
        "old".repeat(2000),
        "recent".into(),
    ] {
        f.runtime
            .append(f.session, "user.message", old_user_payload(content))
            .await
            .unwrap();
    }
    let session = f.session;
    m3_combination_tests::checkpoint(&f).await;
    // Charge the actual additional reference instead of silently increasing
    // production limits. The original raw-vs-L2 budget boundary is retained.
    let frozen = f
        .runtime
        .db(move |store| store.progress_frozen(session, now()))
        .await
        .unwrap()
        .unwrap();
    let added_bytes = serde_json::to_vec(&crate::progress::message(&frozen).unwrap())
        .unwrap()
        .len()
        + 64;
    assert!(added_bytes < 8192);
    let mut settings = f.runtime.runtime_settings();
    settings.context_budget_tokens = reminder_compaction_settings(true)
        .context_budget_tokens
        .map(|budget| budget + added_bytes);
    f.runtime.install_runtime_settings(settings);
    let source = completed_source(&f).await;
    let wake = f
        .runtime
        .db(move |store| {
            store.enqueue_self_stop_wake(session, source, 0, 0, 0, 0, 0, Uuid::new_v4())
        })
        .await
        .unwrap();
    f.runtime.activate();
    f.runtime.drain(Duration::from_secs(8)).await;
    assert_eq!(
        request_count(&f),
        2,
        "wakes={:?}, controls={:?}, events={:?}",
        wakes(&f).await,
        controls(&f).await,
        events(&f)
            .await
            .iter()
            .map(|event| (
                &event.kind,
                &event.payload["reason"],
                &event.payload["error"]
            ))
            .collect::<Vec<_>>()
    );
    assert_eq!(
        f.runtime
            .db(move |store| store.wake(wake.id))
            .await
            .unwrap()
            .unwrap()
            .status,
        "delivered"
    );
    let history = events(&f).await;
    let snapshot = history
        .iter()
        .find(|event| event.kind == "request.snapshot" && event.payload["purpose"] == "main")
        .unwrap();
    assert_eq!(snapshot.payload["projection_version"], 4);
    assert!(snapshot.payload.get("progress_summary_asset").is_some());
    assert_eq!(
        snapshot.payload["reminder"]["rule_id"],
        "tasknode.self_stop"
    );
    let auxiliary_ref =
        serde_json::from_value(snapshot.payload["auxiliary_messages_asset"].clone()).unwrap();
    let auxiliary: Vec<Value> = serde_json::from_slice(
        &f.runtime
            .store
            .lock()
            .unwrap()
            .read_asset(&auxiliary_ref)
            .unwrap(),
    )
    .unwrap();
    let requests = f.mock.requests.lock().unwrap().clone();
    assert!(
        !requests[0]
            .to_string()
            .contains("M3 independent checkpoint")
    );
    assert_eq!(
        requests[1]
            .to_string()
            .matches("M3 independent checkpoint")
            .count(),
        1
    );
    assert!(
        !requests[0]["messages"]
            .as_array()
            .unwrap()
            .contains(&auxiliary[0])
    );
    assert_eq!(
        requests[1]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|message| **message == auxiliary[0])
            .count(),
        1
    );
    let assets = journal_asset_map(&f).await;
    let plan = crate::compaction::decode_plan(
        &assets[snapshot.payload["context_plan_asset"]["sha256"]
            .as_str()
            .unwrap()],
    )
    .unwrap();
    for covered in &plan.l2.unwrap().covered.messages {
        assert!(
            snapshot.payload["context_event_ids"]
                .as_array()
                .unwrap()
                .contains(&json!(covered.event_id))
        );
        assert_ne!(
            json!(covered.event_id),
            snapshot.payload["reminder"]["event_id"]
        );
    }
    assert_reminder_requests_replay(&f).await;
}

#[tokio::test]
async fn interval_auxiliary_alone_triggers_l1_compaction() {
    let f = fixture(
        vec![
            calls(&[(
                "large-list",
                "file.list",
                json!({"path":"large-listing", "limit":256}),
            )]),
            text("seed complete"),
            text("boundary complete"),
        ],
        RuntimeSettings {
            context_budget_tokens: Some(300000),
            ..Default::default()
        },
    )
    .await;
    seed_large_listing(&f).await;
    f.runtime
        .install_runtime_settings(reminder_compaction_settings(false));
    f.runtime
        .append(f.session, "user.message", old_user_payload("recent".into()))
        .await
        .unwrap();
    set_plan(&f, vec![plan_item("boundary work", "pending")]).await;
    set_baseline_ago(&f, 601).await;
    let (run, mut step) = admission_owner(&f).await;
    let occurrence = f
        .runtime
        .inject_due_occurrence(f.session, run, &step)
        .await
        .unwrap()
        .unwrap();
    let auxiliary = vec![occurrence.message.clone()];
    let prefix = f.runtime.main_prefix(f.session, &step).await.unwrap();
    let (_, context, _) = f.runtime.main_view(f.session, None).await.unwrap();
    let mut raw = vec![system_message(&prefix.system, &step.clock)];
    raw.extend(context);
    let raw_body = chat::build_request(&step.model.config, &raw, &prefix.tools).unwrap();
    step.settings.context_budget_tokens =
        Some(encode(&raw_body).unwrap().len() + step.model.config.max_output_tokens as usize + 256);
    let snapshot = f
        .runtime
        .snapshot_main(
            f.session,
            run,
            &mut step,
            Vec::new(),
            Some(auxiliary),
            Some(occurrence.metadata),
        )
        .await
        .unwrap();
    let history = events(&f).await;
    let frozen = history
        .iter()
        .find(|event| event.event_id == snapshot.0)
        .unwrap();
    assert!(
        frozen.payload["context_plan_summary"]["l1"]["transforms"]
            .as_u64()
            .is_some_and(|count| count > 0),
        "the reminder must trigger compression even when raw fits exactly"
    );
    f.runtime
        .deliver_occurrence(f.session, &occurrence.occurrence_id, snapshot.0)
        .await
        .unwrap();
    f.runtime
        .model(f.session, run, &step, &snapshot)
        .await
        .unwrap();
    assert_reminder_requests_replay(&f).await;
}

#[tokio::test]
async fn due_interval_injects_one_occurrence_without_run_or_extra_request() {
    let f = fixture(
        vec![text("interval plan settled")],
        RuntimeSettings::default(),
    )
    .await;
    set_plan(&f, vec![plan_item("interval work", "pending")]).await;
    set_baseline_ago(&f, 601).await;
    let gate = Arc::new(OccurrenceGate {
        entered: tokio::sync::Notify::new(),
        release: tokio::sync::Notify::new(),
    });
    *f.runtime.occurrence_gate.lock().unwrap() = Some(gate.clone());
    submit(&f).await;
    gate.entered.notified().await;
    set_plan(&f, vec![blocked_item("interval work")]).await;
    gate.release.notify_one();
    done(&f).await;
    *f.runtime.occurrence_gate.lock().unwrap() = None;

    assert_eq!(request_count(&f), 1);
    assert!(wakes(&f).await.is_empty());
    assert_eq!(runs(&f).await.len(), 1);
    let occurrences = occurrences(&f).await;
    assert_eq!(occurrences.len(), 1);
    assert_eq!(occurrences[0].status, "delivered");
    let history = events(&f).await;
    let reminder = history
        .iter()
        .find(|event| event.kind == "reminder.injected")
        .expect("interval reminder");
    assert_eq!(reminder.payload["rule_id"], "tasknode.interval");
    assert_eq!(reminder.payload["trigger"], "interval");
    let snapshot = history
        .iter()
        .find(|event| {
            event.kind == "request.snapshot"
                && event.payload["reminder"]["occurrence_id"] == occurrences[0].occurrence_id
        })
        .expect("interval snapshot");
    assert_eq!(
        snapshot.payload["reminder"]["event_id"],
        reminder.event_id.to_string()
    );
    let delivery = history
        .iter()
        .find(|event| event.kind == "injection.delivered")
        .expect("interval delivery");
    assert_eq!(
        delivery.payload["snapshot_event_id"],
        snapshot.event_id.to_string()
    );
    let plan = f
        .runtime
        .db({
            let session = f.session;
            move |s| s.plan(session)
        })
        .await
        .unwrap();
    assert_eq!(plan.revision, 2);
    assert_eq!(
        plan.last_checked_turn_id.as_deref(),
        snapshot.payload["step_id"].as_str()
    );
    assert_eq!(
        plan.last_reminded_at.as_deref(),
        reminder.payload["injected_at"].as_str()
    );
    let built = crate::bundle::build_export(
        &f.runtime.store.lock().unwrap(),
        f.session,
        crate::bundle::ExportOptions::default(),
        &tokio_util::sync::CancellationToken::new(),
    )
    .unwrap();
    assert_eq!(
        crate::bundle::verify_bundle(&built.bytes).unwrap()["verified"],
        true
    );
}

#[tokio::test]
async fn missed_interval_occurrences_use_only_the_latest_due() {
    let f = fixture(
        vec![calls(&[(
            "missed-plan-done",
            "task.plan.set",
            json!({
                "expected_revision":1,
                "items":[{"title":"missed work","status":"done"}]
            }),
        )])],
        RuntimeSettings::default(),
    )
    .await;
    set_plan(&f, vec![plan_item("missed work", "pending")]).await;
    set_baseline_ago(&f, 2_000).await;
    submit(&f).await;
    done(&f).await;
    let occurrences = occurrences(&f).await;
    assert_eq!(occurrences.len(), 1);
    let due = chrono::DateTime::parse_from_rfc3339(&occurrences[0].due_at)
        .unwrap()
        .with_timezone(&chrono::Utc);
    let age = chrono::Utc::now() - due;
    assert!(age.num_seconds() >= 0 && age.num_seconds() < 600);
}

#[tokio::test]
async fn stop_after_reserve_resume_delivers_same_due_exactly_once() {
    let f = fixture(
        vec![
            calls(&[(
                "resume-plan-done",
                "task.plan.set",
                json!({
                    "expected_revision":1,
                    "items":[{"title":"resume work","status":"done"}]
                }),
            )]),
            text("resume plan settled"),
        ],
        RuntimeSettings::default(),
    )
    .await;
    set_plan(&f, vec![plan_item("resume work", "pending")]).await;
    let baseline = set_baseline_ago(&f, 601).await;
    let gate = Arc::new(OccurrenceGate {
        entered: tokio::sync::Notify::new(),
        release: tokio::sync::Notify::new(),
    });
    *f.runtime.occurrence_gate.lock().unwrap() = Some(gate.clone());
    submit(&f).await;
    gate.entered.notified().await;
    f.runtime
        .stop(f.session, StopMode::Immediate)
        .await
        .unwrap();
    gate.release.notify_one();
    done(&f).await;
    *f.runtime.occurrence_gate.lock().unwrap() = None;
    assert_eq!(request_count(&f), 0);
    assert!(
        occurrences(&f)
            .await
            .iter()
            .all(|occurrence| occurrence.status != "delivered")
    );
    let before = f
        .runtime
        .db({
            let session = f.session;
            move |s| s.plan(session)
        })
        .await
        .unwrap();
    assert_eq!(before.last_reminded_at.as_deref(), Some(baseline.as_str()));
    f.runtime.resume(f.session, false).await.unwrap();
    done(&f).await;
    assert_eq!(request_count(&f), 2);
    let occurrences = occurrences(&f).await;
    assert_eq!(occurrences.len(), 1);
    assert_eq!(occurrences[0].status, "delivered");
    let delivery_count = events(&f)
        .await
        .iter()
        .filter(|event| event.kind == "injection.delivered")
        .count();
    assert_eq!(delivery_count, 1);
}

#[test]
fn interval_reminder_text_stays_within_budget_with_omission_marker() {
    let session = Uuid::new_v4();
    let items = (0..40)
        .map(|index| crate::team::PlanItem {
            id: Uuid::new_v4(),
            title: format!("{index}-{}", "x".repeat(300)),
            detail: String::new(),
            status: "pending".into(),
            depends_on: Vec::new(),
            revision: 1,
            order_index: index,
            blocked_reason: None,
            waiting_for: None,
            unblock_condition: None,
            created_at: "2026-01-01T00:00:00Z".into(),
            updated_at: "2026-01-01T00:00:00Z".into(),
            completed_at: None,
        })
        .collect();
    let plan = crate::team::Plan {
        session_id: session,
        revision: 3,
        reminder_interval_sec: 600,
        last_reminded_at: None,
        last_checked_turn_id: None,
        items,
    };
    let text = crate::runtime::RuntimeService::bounded_interval_text(
        &plan,
        600,
        "2026-01-01T00:00:00.000000Z",
    );
    assert!(text.len() <= 4096);
    assert!(text.ends_with("- ...\n"));
}

#[tokio::test]
async fn cancelled_occurrence_without_snapshot_can_rebuild_same_due() {
    let f = fixture(vec![text("unused")], RuntimeSettings::default()).await;
    let session = f.session;
    let due = (chrono::Utc::now() - chrono::Duration::seconds(1))
        .to_rfc3339_opts(chrono::SecondsFormat::Micros, true);
    let old_event = Uuid::new_v4();
    let old = f
        .runtime
        .db({
            let due = due.clone();
            move |s| s.reserve_occurrence(session, &due, &due, 1, 600, old_event, &due)
        })
        .await
        .unwrap();
    f.runtime
        .db({
            let id = old.occurrence_id.clone();
            move |s| s.cancel_occurrence(session, &id)
        })
        .await
        .unwrap();
    let new_event = Uuid::new_v4();
    let revived = f
        .runtime
        .db({
            let due = due.clone();
            move |s| s.reserve_occurrence(session, &due, &due, 4, 600, new_event, &due)
        })
        .await
        .unwrap();
    assert_eq!(revived.status, "pending");
    assert_eq!(revived.plan_revision, 4);
    assert_eq!(revived.event_id, Some(new_event));
}

#[tokio::test]
async fn cancelled_occurrence_with_snapshot_cannot_be_reopened() {
    let f = fixture(vec![text("unused")], RuntimeSettings::default()).await;
    let session = f.session;
    let due = (chrono::Utc::now() - chrono::Duration::seconds(1))
        .to_rfc3339_opts(chrono::SecondsFormat::Micros, true);
    let old_event = Uuid::new_v4();
    let old = f
        .runtime
        .db({
            let due = due.clone();
            move |s| s.reserve_occurrence(session, &due, &due, 1, 600, old_event, &due)
        })
        .await
        .unwrap();
    f.runtime
        .append(
            session,
            "request.snapshot",
            json!({
                "purpose":"main",
                "reminder":{
                    "rule_id":"tasknode.interval",
                    "occurrence_id":old.occurrence_id,
                    "event_id":old_event.to_string(),
                }
            }),
        )
        .await
        .unwrap();
    f.runtime
        .db({
            let id = old.occurrence_id.clone();
            move |s| s.cancel_occurrence(session, &id)
        })
        .await
        .unwrap();
    let result = f
        .runtime
        .db({
            let due = due.clone();
            move |s| s.reserve_occurrence(session, &due, &due, 5, 600, Uuid::new_v4(), &due)
        })
        .await;
    assert!(result.is_err());
}

#[tokio::test]
async fn late_delivery_never_moves_shared_baseline_backwards() {
    let f = fixture(vec![text("unused")], RuntimeSettings::default()).await;
    let first = f.session;
    let second = f
        .runtime
        .db(|s| s.create_session(Uuid::new_v4(), "baseline second"))
        .await
        .unwrap()
        .id;
    let t1 = "2026-01-01T00:00:00.000001Z";
    let t2 = "2026-01-01T00:00:00.000002Z";
    let t3 = "2026-01-01T00:00:00.000003Z";
    let step_a = Uuid::new_v4();
    let step_b = Uuid::new_v4();

    f.runtime
        .db({
            let due = t1.to_owned();
            move |s| s.reserve_occurrence(first, &due, &due, 1, 600, Uuid::new_v4(), &due)
        })
        .await
        .unwrap();
    f.runtime
        .db(move |s| s.mark_occurrence_delivered(first, t1, t3, step_a))
        .await
        .unwrap();
    let source = Uuid::new_v4();
    let wake = f
        .runtime
        .db(move |s| s.enqueue_self_stop_wake(first, source, 0, 0, 0, 0, 0, Uuid::new_v4()))
        .await
        .unwrap();
    f.runtime
        .db({
            let id = wake.id;
            move |s| s.cancel_wake(id, "late fixture")
        })
        .await
        .unwrap();
    f.runtime
        .db(move |s| s.mark_wake_delivered_with_baseline(wake.id, first, t2, step_b))
        .await
        .unwrap();
    let plan = f.runtime.db(move |s| s.plan(first)).await.unwrap();
    assert_eq!(plan.last_reminded_at.as_deref(), Some(t3));
    assert_eq!(plan.last_checked_turn_id, Some(step_a.to_string()));
    assert_eq!(plan.revision, 0);

    let wake = f
        .runtime
        .db({
            let source = Uuid::new_v4();
            move |s| s.enqueue_self_stop_wake(second, source, 0, 0, 0, 0, 0, Uuid::new_v4())
        })
        .await
        .unwrap();
    f.runtime
        .db({
            let id = wake.id;
            move |s| s.cancel_wake(id, "reverse fixture")
        })
        .await
        .unwrap();
    f.runtime
        .db(move |s| s.mark_wake_delivered_with_baseline(wake.id, second, t1, step_a))
        .await
        .unwrap();
    f.runtime
        .db({
            let due = t2.to_owned();
            move |s| s.reserve_occurrence(second, &due, &due, 1, 600, Uuid::new_v4(), &due)
        })
        .await
        .unwrap();
    f.runtime
        .db(move |s| s.mark_occurrence_delivered(second, t2, t2, step_b))
        .await
        .unwrap();
    let plan = f.runtime.db(move |s| s.plan(second)).await.unwrap();
    assert_eq!(plan.last_reminded_at.as_deref(), Some(t2));
    assert_eq!(plan.last_checked_turn_id, Some(step_b.to_string()));
    assert_eq!(plan.revision, 0);
}

#[tokio::test]
async fn self_stop_ready_step_suppresses_due_interval_injection() {
    let f = fixture(
        vec![
            calls(&[(
                "self-stop-plan-done",
                "task.plan.set",
                json!({
                    "expected_revision":1,
                    "items":[{"title":"wake work","status":"done"}]
                }),
            )]),
            text("self-stop plan settled"),
        ],
        RuntimeSettings {
            max_steps: 3,
            ..RuntimeSettings::default()
        },
    )
    .await;
    set_plan(&f, vec![plan_item("wake work", "pending")]).await;
    let baseline = set_baseline_ago(&f, 601).await;
    mark_ready(&f);
    let session = f.session;
    let source = completed_source(&f).await;
    let wake = f
        .runtime
        .db(move |s| s.enqueue_self_stop_wake(session, source, 0, 0, 0, 0, 0, Uuid::new_v4()))
        .await
        .unwrap();
    f.runtime.start_pending_wake(f.session).await.unwrap();
    done(&f).await;
    assert_eq!(request_count(&f), 2);
    assert!(occurrences(&f).await.is_empty());
    let wake = f
        .runtime
        .db(move |s| s.wake(wake.id))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(wake.status, "delivered");
    let plan = f
        .runtime
        .db({
            let session = f.session;
            move |s| s.plan(session)
        })
        .await
        .unwrap();
    assert_ne!(plan.last_reminded_at.as_deref(), Some(baseline.as_str()));
    let history = events(&f).await;
    let delivery = history
        .iter()
        .find(|event| event.kind == "injection.delivered")
        .expect("self-stop delivery");
    assert_eq!(
        plan.last_reminded_at.as_deref(),
        delivery.payload["injected_at"].as_str()
    );
}

#[tokio::test]
async fn reminder_configure_cas_changes_interval_without_plan_revision() {
    let f = fixture(vec![text("unused")], RuntimeSettings::default()).await;
    set_plan(&f, vec![plan_item("configured work", "pending")]).await;
    let before = f
        .runtime
        .db({
            let session = f.session;
            move |s| s.plan(session)
        })
        .await
        .unwrap();
    let audits_before = events(&f)
        .await
        .iter()
        .filter(|event| event.kind == "tasknode.updated")
        .count();
    let configured = f
        .runtime
        .db({
            let session = f.session;
            move |s| s.configure_plan_reminder(session, 120, before.reminder_interval_sec)
        })
        .await
        .unwrap();
    assert_eq!(configured.revision, before.revision);
    assert_eq!(configured.items, before.items);
    assert_eq!(configured.reminder_interval_sec, 120);
    let conflict = f
        .runtime
        .db({
            let session = f.session;
            move |s| s.configure_plan_reminder(session, 90, 600)
        })
        .await;
    assert!(conflict.is_err());
    let error = conflict.unwrap_err();
    assert_eq!(error.data.unwrap()["current_interval_sec"], 120);
    set_plan(&f, vec![plan_item("configured work", "in_progress")]).await;
    let after = f
        .runtime
        .db({
            let session = f.session;
            move |s| s.plan(session)
        })
        .await
        .unwrap();
    assert_eq!(after.reminder_interval_sec, 120);
    let audits_after = events(&f)
        .await
        .iter()
        .filter(|event| event.kind == "tasknode.updated")
        .count();
    assert_eq!(audits_before, audits_after);
    let invalid = f
        .runtime
        .db({
            let session = f.session;
            move |s| s.configure_plan_reminder(session, 59, 120)
        })
        .await;
    assert!(invalid.is_err());
}

#[tokio::test]
async fn reminder_configure_empty_plan_keeps_no_baseline() {
    let f = fixture(vec![text("unused")], RuntimeSettings::default()).await;
    let session = f.session;
    let plan = f
        .runtime
        .db(move |s| s.configure_plan_reminder(session, 300, 600))
        .await
        .unwrap();
    assert_eq!(plan.revision, 0);
    assert_eq!(plan.reminder_interval_sec, 300);
    assert!(plan.last_reminded_at.is_none());
    assert!(plan.items.is_empty());
}

#[tokio::test]
async fn next_active_step_finalizes_interrupted_occurrence_from_snapshot() {
    let f = fixture(
        vec![text("recovered occurrence step")],
        RuntimeSettings::default(),
    )
    .await;
    set_plan(&f, vec![plan_item("recovered work", "pending")]).await;
    let baseline = set_baseline_ago(&f, 601).await;
    let due = (chrono::DateTime::parse_from_rfc3339(&baseline)
        .unwrap()
        .with_timezone(&chrono::Utc)
        + chrono::Duration::seconds(600))
    .to_rfc3339_opts(chrono::SecondsFormat::Micros, true);
    let session = f.session;
    let plan = f.runtime.db(move |s| s.plan(session)).await.unwrap();
    let (run, step) = admission_owner(&f).await;
    let event_id = Uuid::new_v4();
    let created = now_for_test();
    let injected = now_for_test();
    let text = "interrupted interval occurrence";
    let message = crate::context::render_harness_message(
        crate::context::HarnessOrigin::SystemReminder,
        &created,
        &injected,
        text,
    )
    .unwrap();
    let metadata = json!({
        "rule_id":"tasknode.interval",
        "trigger":"interval",
        "kind":"time",
        "occurrence_id":due.clone(),
        "due_at":due.clone(),
        "interval_sec":600,
        "event_id":event_id,
        "run_id":run,
        "source_turn_id":run,
        "tasknode_revision":plan.revision,
        "text":text,
        "target_agent_id":session,
        "created_at":created.clone(),
        "injected_at":injected.clone(),
        "timezone":"UTC"
    });
    let encoded = serde_json::to_vec(&vec![message.clone()]).unwrap();
    let auxiliary = f.runtime.db(move |s| s.put_asset(&encoded)).await.unwrap();
    let snapshot = f
        .runtime
        .append(
            session,
            "request.snapshot",
            json!({
                "purpose":"main",
                "run_id":run,
                "step_id":step.id,
                "reminder":metadata,
                "auxiliary_messages_asset":auxiliary
            }),
        )
        .await
        .unwrap();
    let occurrence = f
        .runtime
        .db({
            let due = due.clone();
            move |s| s.reserve_occurrence(session, &due, &due, plan.revision, 600, event_id, &due)
        })
        .await
        .unwrap();
    f.runtime
        .db({
            let id = occurrence.occurrence_id.clone();
            move |s| s.claim_occurrence(session, &id, 60_000)
        })
        .await
        .unwrap();
    f.runtime
        .append_id(session, event_id, "reminder.injected", {
            let mut payload = json!({
                "rule_id":"tasknode.interval",
                "trigger":"interval",
                "kind":"time",
                "occurrence_id":occurrence.occurrence_id,
                "due_at":occurrence.due_at,
                "interval_sec":600,
                "source_turn_id":run,
                "tasknode_revision":plan.revision,
                "text":text,
                "target_agent_id":session,
                "created_at":created,
                "injected_at":injected,
                "timezone":"UTC",
            });
            payload["message"] = message;
            payload
        })
        .await
        .unwrap();
    set_plan(&f, vec![blocked_item("recovered work")]).await;
    f.runtime
        .inject_due_occurrence(session, run, &step)
        .await
        .unwrap();
    assert_eq!(request_count(&f), 0);
    let occurrences = occurrences(&f).await;
    assert_eq!(occurrences.len(), 1);
    assert_eq!(occurrences[0].status, "delivered");
    let history = events(&f).await;
    assert_eq!(
        history
            .iter()
            .filter(|event| event.kind == "reminder.injected")
            .count(),
        1
    );
    let delivery = history
        .iter()
        .find(|event| event.kind == "injection.delivered")
        .expect("recovered occurrence delivery");
    assert_eq!(
        delivery.payload["snapshot_event_id"],
        snapshot.event_id.to_string()
    );
    let plan = f.runtime.db(move |s| s.plan(session)).await.unwrap();
    assert_eq!(plan.last_reminded_at.as_deref(), Some(injected.as_str()));
    assert_eq!(plan.last_checked_turn_id, Some(step.id.to_string()));
}

fn now_for_test() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Micros, true)
}

#[tokio::test]
async fn same_due_rebuilds_cancelled_occurrence_with_new_revision_and_interval() {
    let f = fixture(vec![text("unused")], RuntimeSettings::default()).await;
    set_plan(&f, vec![plan_item("stale due work", "pending")]).await;
    let (run, step) = admission_owner(&f).await;
    let session = f.session;
    f.runtime
        .db(move |s| s.configure_plan_reminder(session, 300, 600))
        .await
        .unwrap();
    let due = (chrono::Utc::now() - chrono::Duration::seconds(1))
        .to_rfc3339_opts(chrono::SecondsFormat::Micros, true);
    let last = (chrono::DateTime::parse_from_rfc3339(&due)
        .unwrap()
        .with_timezone(&chrono::Utc)
        - chrono::Duration::seconds(300))
    .to_rfc3339_opts(chrono::SecondsFormat::Micros, true);
    f.runtime
        .db({
            let last = last.clone();
            move |s| s.set_plan_last_reminded_for_test(session, Some(&last))
        })
        .await
        .unwrap();
    let old_event = Uuid::new_v4();
    f.runtime
        .db({
            let due = due.clone();
            move |s| s.reserve_occurrence(session, &due, &due, 0, 600, old_event, &due)
        })
        .await
        .unwrap();
    f.runtime
        .db({
            let id = due.clone();
            move |s| s.cancel_occurrence(session, &id)
        })
        .await
        .unwrap();
    let injection = f
        .runtime
        .inject_due_occurrence(session, run, &step)
        .await
        .unwrap()
        .expect("same-due occurrence should be rebuilt");
    assert_eq!(injection.occurrence_id, due);
    assert_eq!(injection.metadata["interval_sec"], 300);
    assert_ne!(injection.metadata["event_id"], old_event.to_string());
    let occurrence = f
        .runtime
        .db({
            let id = due.clone();
            move |s| s.occurrence(session, &id)
        })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(occurrence.status, "claimed");
    assert_eq!(occurrence.plan_revision, 1);
    assert_ne!(occurrence.event_id, Some(old_event));
    let plan = f.runtime.db(move |s| s.plan(session)).await.unwrap();
    assert_eq!(plan.last_reminded_at.as_deref(), Some(last.as_str()));
    assert!(
        occurrences(&f)
            .await
            .iter()
            .all(|occurrence| occurrence.status != "delivered")
    );
}

async fn same_due_600_to_300_rebuild(claimed: bool) {
    let f = fixture(vec![text("unused")], RuntimeSettings::default()).await;
    set_plan(&f, vec![plan_item("same due work", "pending")]).await;
    let baseline = set_baseline_ago(&f, 601).await;
    let due = (chrono::DateTime::parse_from_rfc3339(&baseline)
        .unwrap()
        .with_timezone(&chrono::Utc)
        + chrono::Duration::seconds(600))
    .to_rfc3339_opts(chrono::SecondsFormat::Micros, true);
    let (run, step) = admission_owner(&f).await;
    let session = f.session;
    f.runtime
        .db(move |s| s.configure_plan_reminder(session, 300, 600))
        .await
        .unwrap();
    let old_event = Uuid::new_v4();
    f.runtime
        .db({
            let due = due.clone();
            move |s| s.reserve_occurrence(session, &due, &due, 1, 600, old_event, &due)
        })
        .await
        .unwrap();
    if claimed {
        f.runtime
            .db({
                let id = due.clone();
                move |s| s.claim_occurrence(session, &id, 60_000)
            })
            .await
            .unwrap();
    }
    let injection = f
        .runtime
        .inject_due_occurrence(session, run, &step)
        .await
        .unwrap()
        .expect("same-due interval change must be rebuilt");
    assert_eq!(injection.occurrence_id, due);
    assert_eq!(injection.metadata["interval_sec"], 300);
    assert_eq!(injection.metadata["tasknode_revision"], 1);
    assert_ne!(injection.metadata["event_id"], old_event.to_string());
    let occurrence = f
        .runtime
        .db({
            let id = due.clone();
            move |s| s.occurrence(session, &id)
        })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(occurrence.status, "claimed");
    assert_eq!(occurrence.plan_revision, 1);
    assert_eq!(occurrence.interval_sec, 300);
    assert_ne!(occurrence.event_id, Some(old_event));
    assert!(
        occurrences(&f)
            .await
            .iter()
            .all(|occurrence| occurrence.status != "delivered")
    );
}

#[tokio::test]
async fn same_due_pending_600_to_300_rebuilds_without_precancel() {
    same_due_600_to_300_rebuild(false).await;
}

#[tokio::test]
async fn same_due_claimed_600_to_300_rebuilds_without_precancel() {
    same_due_600_to_300_rebuild(true).await;
}

#[tokio::test]
async fn expired_claimed_occurrence_lease_is_released_before_reuse() {
    let f = fixture(vec![text("unused")], RuntimeSettings::default()).await;
    set_plan(&f, vec![plan_item("lease work", "pending")]).await;
    let baseline = set_baseline_ago(&f, 601).await;
    let due = (chrono::DateTime::parse_from_rfc3339(&baseline)
        .unwrap()
        .with_timezone(&chrono::Utc)
        + chrono::Duration::seconds(600))
    .to_rfc3339_opts(chrono::SecondsFormat::Micros, true);
    let (run, step) = admission_owner(&f).await;
    let session = f.session;
    f.runtime
        .db({
            let due = due.clone();
            move |s| {
                s.reserve_occurrence(session, &due, &due, 1, 600, Uuid::new_v4(), &due)?;
                s.claim_occurrence(session, &due, 0)
            }
        })
        .await
        .unwrap();
    let expired = f
        .runtime
        .db({
            let due = due.clone();
            move |s| s.occurrence(session, &due)
        })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(expired.status, "claimed");
    let injection = f
        .runtime
        .inject_due_occurrence(session, run, &step)
        .await
        .unwrap()
        .expect("expired lease is reusable, not a terminal cancel");
    assert_eq!(injection.occurrence_id, due);
    let reused = f
        .runtime
        .db({
            let due = due.clone();
            move |s| s.occurrence(session, &due)
        })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(reused.status, "claimed");
    assert_ne!(reused.lease_until, expired.lease_until);
    assert_ne!(reused.claimed_at, expired.claimed_at);
    assert!(
        reused.lease_until.as_deref().unwrap_or("") > expired.lease_until.as_deref().unwrap_or("")
    );
    assert!(
        occurrences(&f)
            .await
            .iter()
            .all(|occurrence| occurrence.status != "delivered")
    );
}

async fn finalize_occurrence_with_metadata(revision: u64, interval_sec: u64) -> Result<(), String> {
    let f = fixture(vec![text("unused")], RuntimeSettings::default()).await;
    set_plan(&f, vec![plan_item("finalize work", "pending")]).await;
    let session = f.session;
    let due = (chrono::Utc::now() - chrono::Duration::seconds(1))
        .to_rfc3339_opts(chrono::SecondsFormat::Micros, true);
    let event_id = Uuid::new_v4();
    f.runtime
        .db({
            let due = due.clone();
            move |s| {
                s.reserve_occurrence(session, &due, &due, 1, 600, event_id, &due)?;
                s.claim_occurrence(session, &due, 60_000)?;
                Ok(())
            }
        })
        .await
        .unwrap();
    let run = Uuid::new_v4();
    let step = Uuid::new_v4();
    let created = now_for_test();
    let injected = now_for_test();
    let text = "finalize identity";
    let message = crate::context::render_harness_message(
        crate::context::HarnessOrigin::SystemReminder,
        &created,
        &injected,
        text,
    )
    .unwrap();
    let encoded = serde_json::to_vec(&vec![message]).unwrap();
    let auxiliary = f.runtime.db(move |s| s.put_asset(&encoded)).await.unwrap();
    let snapshot = f
        .runtime
        .append(
            session,
            "request.snapshot",
            json!({
                "purpose":"main",
                "run_id":run,
                "step_id":step,
                "auxiliary_messages_asset":auxiliary,
                "reminder":{
                    "rule_id":"tasknode.interval",
                    "trigger":"interval",
                    "kind":"time",
                    "occurrence_id":due.clone(),
                    "due_at":due.clone(),
                    "interval_sec":interval_sec,
                    "event_id":event_id,
                    "run_id":run,
                    "source_turn_id":run,
                    "tasknode_revision":revision,
                    "text":text,
                    "target_agent_id":session,
                    "created_at":created,
                    "injected_at":injected,
                    "timezone":"UTC"
                }
            }),
        )
        .await
        .unwrap();
    f.runtime
        .deliver_occurrence(session, &due, snapshot.event_id)
        .await
        .map_err(|error| error.message)
}

#[tokio::test]
async fn finalize_occurrence_rejects_mismatched_sql_revision_or_interval() {
    assert!(
        finalize_occurrence_with_metadata(2, 600).await.is_err(),
        "SQL occurrence revision must equal snapshot tasknode_revision"
    );
    assert!(
        finalize_occurrence_with_metadata(1, 300).await.is_err(),
        "SQL occurrence interval must equal snapshot interval_sec"
    );
}

#[tokio::test]
async fn main_registry_is_shared_by_prefix_and_interval_gate() {
    let f = fixture(vec![text("unused")], RuntimeSettings::default()).await;
    let (_run, step) = admission_owner(&f).await;
    let registry = f.runtime.main_registry(&step);
    assert!(
        registry
            .iter()
            .any(|tool| tool["function"]["name"] == "task.plan.set")
    );
    let prefix = f.runtime.main_prefix(f.session, &step).await.unwrap();
    let names = |tools: &[Value]| {
        tools
            .iter()
            .filter_map(|tool| tool["function"]["name"].as_str().map(str::to_owned))
            .collect::<Vec<_>>()
    };
    let mut expected = names(&registry);
    // URL reads need a session-specific protected-prefix check. This adds
    // exactly one tool after the shared registry used by the interval gate.
    expected.push("web.read".into());
    assert_eq!(expected, names(&prefix.registry));
    assert_eq!(expected.len(), prefix.tools.len());
    assert_eq!(
        RuntimeService::tool_name_mapping(&prefix.tools)["web_read"],
        "web.read"
    );
    let mut bare = step.clone();
    bare.model.capabilities.tools = false;
    assert!(f.runtime.main_registry(&bare).is_empty());
    let bare_prefix = f.runtime.main_prefix(f.session, &bare).await.unwrap();
    assert!(bare_prefix.registry.is_empty());
    assert!(bare_prefix.tools.is_empty());
}

#[tokio::test]
async fn stale_cancel_never_cancels_a_snapshot_bound_pending_occurrence() {
    let f = fixture(vec![text("unused")], RuntimeSettings::default()).await;
    let session = f.session;
    let due = (chrono::Utc::now() - chrono::Duration::seconds(1))
        .to_rfc3339_opts(chrono::SecondsFormat::Micros, true);
    let event = Uuid::new_v4();
    f.runtime
        .db({
            let due = due.clone();
            move |s| s.reserve_occurrence(session, &due, &due, 1, 600, event, &due)
        })
        .await
        .unwrap();
    f.runtime
        .append(
            session,
            "request.snapshot",
            json!({
                "purpose":"main",
                "reminder":{
                    "rule_id":"tasknode.interval",
                    "occurrence_id":due.clone(),
                    "event_id":event,
                }
            }),
        )
        .await
        .unwrap();
    let cancelled = f
        .runtime
        .db({
            let due = due.clone();
            move |s| s.cancel_unbound_occurrence(session, &due)
        })
        .await;
    assert!(cancelled.is_err());
    let occurrence = f
        .runtime
        .db({
            let due = due.clone();
            move |s| s.occurrence(session, &due)
        })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(occurrence.status, "pending");
    assert_eq!(occurrence.event_id, Some(event));
}

async fn seed_team_message_input(f: &Fixture) -> Uuid {
    let session = f.session;
    let operation = Uuid::new_v4();
    f.runtime
        .db(move |store| {
            let team = store.ensure_team(session)?;
            let member = store.create_member(session, "alpha", None, "alpha")?;
            store.send_message_with_operation(
                session,
                Some(member.id),
                Some(team.leader_member_id),
                "team-only plan work",
                Some(operation),
            )?;
            Ok(operation)
        })
        .await
        .unwrap();
    operation
}

#[tokio::test]
async fn self_stop_continuation_preserves_team_read_only() {
    let f = fixture(
        vec![text("first turn is done"), text("continuation is done")],
        RuntimeSettings {
            max_steps: 2,
            ..RuntimeSettings::default()
        },
    )
    .await;
    set_plan(&f, vec![plan_item("continue the pending work", "pending")]).await;
    let _baseline = set_baseline_ago(&f, 601).await;
    let _operation = seed_team_message_input(&f).await;
    f.runtime.activate();
    f.runtime.notify_team_message(f.session).await.unwrap();
    done(&f).await;
    assert_eq!(request_count(&f), 2);
    assert!(f.runtime.lock().sessions[&f.session].team_read_only);
    let history = events(&f).await;
    assert!(history.iter().any(|event| {
        event.kind == "reminder.injected" && event.payload["rule_id"] == "tasknode.self_stop"
    }));
    assert!(history.iter().any(|event| {
        event.kind == "request.snapshot"
            && event.payload["input_ids"]
                .as_array()
                .is_some_and(Vec::is_empty)
            && event.payload["reminder"].is_object()
    }));
    let approval = approval_projection(&history);
    assert_eq!(approval["format_failures"], 0);
    assert_eq!(approval["force_manual"], false);
}

#[tokio::test]
async fn interval_occurrence_injected_into_team_turn_preserves_read_only() {
    let f = fixture(
        vec![text("interval team turn settled")],
        RuntimeSettings::default(),
    )
    .await;
    set_plan(&f, vec![plan_item("interval team work", "pending")]).await;
    set_baseline_ago(&f, 601).await;
    let gate = Arc::new(OccurrenceGate {
        entered: tokio::sync::Notify::new(),
        release: tokio::sync::Notify::new(),
    });
    *f.runtime.occurrence_gate.lock().unwrap() = Some(gate.clone());
    let _operation = seed_team_message_input(&f).await;
    f.runtime.activate();
    f.runtime.notify_team_message(f.session).await.unwrap();
    gate.entered.notified().await;
    set_plan(&f, vec![blocked_item("interval team work")]).await;
    gate.release.notify_one();
    done(&f).await;
    *f.runtime.occurrence_gate.lock().unwrap() = None;
    assert_eq!(request_count(&f), 1);
    assert!(f.runtime.lock().sessions[&f.session].team_read_only);
    assert!(wakes(&f).await.is_empty());
    let occurrences = occurrences(&f).await;
    assert_eq!(occurrences.len(), 1);
    assert_eq!(occurrences[0].status, "delivered");
    let history = events(&f).await;
    assert!(history.iter().any(|event| {
        event.kind == "reminder.injected" && event.payload["rule_id"] == "tasknode.interval"
    }));
    let snapshot = history
        .iter()
        .find(|event| {
            event.kind == "request.snapshot"
                && event.payload["reminder"]["occurrence_id"] == occurrences[0].occurrence_id
        })
        .expect("interval occurrence snapshot");
    assert!(!snapshot.payload["input_ids"].as_array().unwrap().is_empty());
    assert!(snapshot.payload["reminder"].is_object());
}
