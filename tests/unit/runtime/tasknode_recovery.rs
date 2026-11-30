use super::*;
use serde_json::json;
async fn recovered_wake_with_evidence(
    deliver: bool,
    target_override: Option<Uuid>,
    snapshot_run_override: Option<Uuid>,
    reminder_first: bool,
    bad_aux: bool,
    bad_event: bool,
) -> (Fixture, crate::storage::TasknodeWake) {
    let f = fixture(Vec::new(), RuntimeSettings::default()).await;
    let session = f.session;
    let source = Uuid::new_v4();
    let continuation = Uuid::new_v4();
    let wake_id = Uuid::new_v4();
    let wake = f
        .runtime
        .db(move |s| {
            s.create_run(session, source)?;
            s.update_run(source, "completed", 1, 1, None)?;
            let wake = s.enqueue_self_stop_wake(session, source, 0, 1, 1, 0, 0, wake_id)?;
            let _ = s.claim_pending_wake(session, 60_000)?.unwrap();
            s.attach_wake_run(wake.id, continuation)?;
            s.create_run(session, continuation)?;
            s.update_run(continuation, "completed", 1, 1, None)?;
            Ok(wake)
        })
        .await
        .unwrap();
    let created = "2026-01-01T00:00:00Z";
    let injected = "2026-01-01T00:00:01Z";
    let text = "recovery reminder";
    let message = crate::context::render_harness_message(
        crate::context::HarnessOrigin::SystemReminder,
        created,
        injected,
        text,
    )
    .unwrap();
    let metadata = json!({
        "wake_id":wake.id,"event_id":wake.event_id.unwrap(),"run_id":continuation,
        "rule_id":"tasknode.self_stop","trigger":"self_stop",
        "source_turn_id":source,"tasknode_revision":0,"kind":"tasknode",
        "text":text,"target_agent_id":target_override.unwrap_or(session),
        "created_at":created,"injected_at":injected,"timezone":"UTC",
    });
    let encoded = if bad_aux {
        serde_json::to_vec(&vec![json!({"role":"user","content":"tampered auxiliary"})]).unwrap()
    } else {
        serde_json::to_vec(&vec![message.clone()]).unwrap()
    };
    let asset = f.runtime.db(move |s| s.put_asset(&encoded)).await.unwrap();
    let payload = json!({
        "purpose":"main",
        "run_id":snapshot_run_override.unwrap_or(continuation),
        "step_id":Uuid::new_v4(),
        "reminder":metadata.clone(),
        "auxiliary_messages_asset":asset,
    });
    let snapshot = if reminder_first {
        let reminder = f
            .runtime
            .append_id(session, wake.event_id.unwrap(), "reminder.injected", {
                let mut payload = metadata.clone();
                if let Some(object) = payload.as_object_mut() {
                    object.remove("wake_id");
                    object.remove("event_id");
                    object.remove("run_id");
                }
                payload["message"] = message.clone();
                if bad_event {
                    payload["rule_id"] = json!("tampered.rule");
                }
                payload
            })
            .await
            .unwrap();
        let snapshot = f
            .runtime
            .append(session, "request.snapshot", payload)
            .await
            .unwrap();
        (reminder, snapshot)
    } else {
        let snapshot = f
            .runtime
            .append(session, "request.snapshot", payload)
            .await
            .unwrap();
        let reminder = f
            .runtime
            .append_id(session, wake.event_id.unwrap(), "reminder.injected", {
                let mut payload = metadata.clone();
                if let Some(object) = payload.as_object_mut() {
                    object.remove("wake_id");
                    object.remove("event_id");
                    object.remove("run_id");
                }
                payload["message"] = message;
                if bad_event {
                    payload["rule_id"] = json!("tampered.rule");
                }
                payload
            })
            .await
            .unwrap();
        (reminder, snapshot)
    };
    let (reminder, snapshot) = snapshot;
    if deliver {
        f.runtime
            .append(
                session,
                "injection.delivered",
                json!({
                    "source_event_seq":reminder.seq,"message_id":reminder.event_id,
                    "target_agent_id":session,"snapshot_event_id":snapshot.event_id,
                    "injected_at":injected,"timezone":"UTC",
                    "rendered_content_ref":reminder.event_id,
                }),
            )
            .await
            .unwrap();
    }
    (f, wake)
}

#[tokio::test]
async fn recovery_retains_only_a_fully_evidenced_claimed_wake() {
    let (complete, wake) =
        recovered_wake_with_evidence(true, None, None, false, false, false).await;
    complete
        .runtime
        .recover_tasknode_wakes(complete.session)
        .await
        .unwrap();
    let _session = complete.session;
    let wake = complete
        .runtime
        .db(move |s| s.wake(wake.id))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(wake.status, "delivered");

    let (unknown, wake) =
        recovered_wake_with_evidence(false, None, None, false, false, false).await;
    unknown
        .runtime
        .recover_tasknode_wakes(unknown.session)
        .await
        .unwrap();
    let _session = unknown.session;
    let wake = unknown
        .runtime
        .db(move |s| s.wake(wake.id))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        wake.status, "delivered",
        "a valid snapshot can reconstruct the missing delivery"
    );
    let delivery = unknown
        .runtime
        .history(unknown.session)
        .await
        .unwrap()
        .into_iter()
        .find(|event| event.kind == "injection.delivered")
        .unwrap();
    assert_eq!(
        delivery.payload["snapshot_event_id"],
        snapshot_id(&unknown).await
    );
}

async fn snapshot_id(f: &Fixture) -> String {
    f.runtime
        .history(f.session)
        .await
        .unwrap()
        .into_iter()
        .find(|event| event.kind == "request.snapshot" && event.payload["reminder"].is_object())
        .unwrap()
        .event_id
        .to_string()
}

#[tokio::test]
async fn duplicate_delivery_is_idempotent() {
    let f = fixture(Vec::new(), RuntimeSettings::default()).await;
    let session = f.session;
    let continuation = Uuid::new_v4();
    let wake = f
        .runtime
        .db(move |s| {
            let wake =
                s.enqueue_self_stop_wake(session, Uuid::new_v4(), 0, 1, 1, 0, 0, Uuid::new_v4())?;
            let _ = s.claim_pending_wake(session, 60_000)?.unwrap();
            s.attach_wake_run(wake.id, continuation)?;
            s.create_run(session, continuation)?;
            Ok(wake)
        })
        .await
        .unwrap();
    let created = "2026-01-01T00:00:00Z";
    let injected = "2026-01-01T00:00:01Z";
    let text = "duplicate delivery reminder";
    let message = crate::context::render_harness_message(
        crate::context::HarnessOrigin::SystemReminder,
        created,
        injected,
        text,
    )
    .unwrap();
    let metadata = json!({
        "wake_id":wake.id,"event_id":wake.event_id.unwrap(),"run_id":continuation,
        "rule_id":"tasknode.self_stop","trigger":"self_stop",
        "source_turn_id":Uuid::new_v4(),"tasknode_revision":0,"kind":"tasknode",
        "text":text,"target_agent_id":session,
        "created_at":created,"injected_at":injected,"timezone":"UTC",
    });
    let encoded = serde_json::to_vec(&vec![message.clone()]).unwrap();
    let auxiliary = f.runtime.db(move |s| s.put_asset(&encoded)).await.unwrap();
    let snapshot = f
        .runtime
        .append(
            session,
            "request.snapshot",
            json!({"purpose":"main","run_id":continuation,"step_id":Uuid::new_v4(),"reminder":metadata,"auxiliary_messages_asset":auxiliary}),
        )
        .await
        .unwrap();
    let injection = || {
        crate::runtime::tasknode::WakeInjection::Ready(crate::runtime::tasknode::WakeReminder {
            wake_id: wake.id,
            event_id: wake.event_id.unwrap(),
            message: message.clone(),
            metadata: metadata.clone(),
        })
    };
    f.runtime
        .deliver_pending_wake(session, snapshot.event_id, injection())
        .await
        .unwrap();
    f.runtime
        .deliver_pending_wake(session, snapshot.event_id, injection())
        .await
        .unwrap();
    let history = f.runtime.history(session).await.unwrap();
    assert_eq!(
        history
            .iter()
            .filter(|event| event.kind == "injection.delivered")
            .count(),
        1
    );
    let duplicated = history
        .iter()
        .find(|event| event.kind == "injection.delivered")
        .unwrap()
        .payload
        .clone();
    f.runtime
        .append(session, "injection.delivered", duplicated)
        .await
        .unwrap();
    assert!(
        f.runtime
            .deliver_pending_wake(session, snapshot.event_id, injection())
            .await
            .is_err(),
        "duplicate delivery must fail closed"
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
async fn recovery_releases_an_unattached_claim_without_waiting_for_lease() {
    let f = fixture(Vec::new(), RuntimeSettings::default()).await;
    let session = f.session;
    let source = Uuid::new_v4();
    let wake = f
        .runtime
        .db(move |s| {
            s.create_run(session, source)?;
            s.update_run(source, "completed", 1, 1, None)?;
            let wake = s.enqueue_self_stop_wake(session, source, 0, 1, 1, 0, 0, Uuid::new_v4())?;
            let claimed = s.claim_pending_wake(session, 60_000)?.unwrap();
            assert_eq!(claimed.id, wake.id);
            assert!(claimed.claimed_run_id.is_none());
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
    assert_eq!(wake.status, "pending");
    assert!(wake.claimed_at.is_none());
    assert!(wake.claimed_run_id.is_none());
}

#[tokio::test]
async fn recovery_rejects_wrong_target_run_or_order() {
    for (target, snapshot_run, reminder_first) in [
        (Some(Uuid::new_v4()), None, false),
        (None, Some(Uuid::new_v4()), false),
        (None, None, true),
    ] {
        let (f, wake) =
            recovered_wake_with_evidence(true, target, snapshot_run, reminder_first, false, false)
                .await;
        let result = f.runtime.recover_tasknode_wakes(f.session).await;
        let wake = f
            .runtime
            .db(move |s| s.wake(wake.id))
            .await
            .unwrap()
            .unwrap();
        if snapshot_run.is_some() {
            assert!(result.is_ok());
            assert_eq!(wake.status, "cancelled");
            assert_eq!(wake.cancel_reason.as_deref(), Some("state_unknown"));
        } else {
            assert!(result.is_err(), "snapshot binding errors must propagate");
            assert_eq!(wake.status, "claimed");
        }
    }
}

#[tokio::test]
async fn recovery_finalizes_cancelled_claimed_with_a_snapshot() {
    let (f, wake) = recovered_wake_with_evidence(true, None, None, false, false, false).await;
    let id = wake.id;
    f.runtime
        .db(move |s| s.cancel_wake(id, "forced_cancel"))
        .await
        .unwrap();
    f.runtime.recover_tasknode_wakes(f.session).await.unwrap();
    let wake = f
        .runtime
        .db(move |s| s.wake(wake.id))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(wake.status, "delivered");
}

#[tokio::test]
async fn recovery_does_not_swallow_cancelled_snapshot_finalization_errors() {
    let (f, wake) = recovered_wake_with_evidence(false, None, None, false, true, false).await;
    let id = wake.id;
    f.runtime
        .db(move |s| s.cancel_wake(id, "forced_cancel"))
        .await
        .unwrap();
    let result = f.runtime.recover_tasknode_wakes(f.session).await;
    assert!(result.is_err(), "failed finalization must propagate");
    let history = f.runtime.history(f.session).await.unwrap();
    assert!(
        history
            .iter()
            .all(|event| event.kind != "injection.delivered"),
        "failed verification must not write a delivery"
    );
    assert!(
        crate::projection::bound_history(&history).is_empty(),
        "the reminder must not become effective history"
    );
}

#[tokio::test]
async fn existing_reminder_mismatch_blocks_pending_delivery_and_mark() {
    let f = fixture(Vec::new(), RuntimeSettings::default()).await;
    let session = f.session;
    let continuation = Uuid::new_v4();
    let wake = f
        .runtime
        .db(move |s| {
            let wake =
                s.enqueue_self_stop_wake(session, Uuid::new_v4(), 0, 1, 1, 0, 0, Uuid::new_v4())?;
            let _ = s.claim_pending_wake(session, 60_000)?.unwrap();
            s.attach_wake_run(wake.id, continuation)?;
            s.create_run(session, continuation)?;
            Ok(wake)
        })
        .await
        .unwrap();
    let created = "2026-01-01T00:00:00Z";
    let injected = "2026-01-01T00:00:01Z";
    let text = "mismatch reminder";
    let message = crate::context::render_harness_message(
        crate::context::HarnessOrigin::SystemReminder,
        created,
        injected,
        text,
    )
    .unwrap();
    let metadata = json!({
        "wake_id":wake.id,"event_id":wake.event_id.unwrap(),"run_id":continuation,
        "rule_id":"tasknode.self_stop","trigger":"self_stop",
        "source_turn_id":Uuid::new_v4(),"tasknode_revision":0,"kind":"tasknode",
        "text":text,"target_agent_id":session,
        "created_at":created,"injected_at":injected,"timezone":"UTC",
    });
    let encoded = serde_json::to_vec(&vec![message.clone()]).unwrap();
    let auxiliary = f.runtime.db(move |s| s.put_asset(&encoded)).await.unwrap();
    let snapshot = f
        .runtime
        .append(
            session,
            "request.snapshot",
            json!({"purpose":"main","run_id":continuation,"step_id":Uuid::new_v4(),"reminder":metadata,"auxiliary_messages_asset":auxiliary}),
        )
        .await
        .unwrap();
    let mut bad = metadata.clone();
    if let Some(object) = bad.as_object_mut() {
        object.remove("wake_id");
        object.remove("event_id");
        object.remove("run_id");
    }
    bad["rule_id"] = json!("tampered.rule");
    bad["target_agent_id"] = json!(Uuid::new_v4());
    bad["message"] = json!({"role":"user","content":"tampered message"});
    f.runtime
        .append_id(session, wake.event_id.unwrap(), "reminder.injected", bad)
        .await
        .unwrap();
    let injection =
        crate::runtime::tasknode::WakeInjection::Ready(crate::runtime::tasknode::WakeReminder {
            wake_id: wake.id,
            event_id: wake.event_id.unwrap(),
            message,
            metadata,
        });
    assert!(
        f.runtime
            .deliver_pending_wake(session, snapshot.event_id, injection)
            .await
            .is_err()
    );
    let history = f.runtime.history(session).await.unwrap();
    assert!(
        history
            .iter()
            .all(|event| event.kind != "injection.delivered")
    );
    let wake = f
        .runtime
        .db(move |s| s.wake(wake.id))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(wake.status, "claimed");
}

#[tokio::test]
async fn recovery_rejects_existing_reminder_metadata_mismatch() {
    let (f, wake) = recovered_wake_with_evidence(false, None, None, false, false, true).await;
    let id = wake.id;
    let result = f.runtime.recover_tasknode_wakes(f.session).await;
    assert!(result.is_err(), "metadata mismatch must propagate");
    let history = f.runtime.history(f.session).await.unwrap();
    assert!(
        history
            .iter()
            .all(|event| event.kind != "injection.delivered")
    );
    assert!(crate::projection::bound_history(&history).is_empty());
    let wake = f.runtime.db(move |s| s.wake(id)).await.unwrap().unwrap();
    assert_ne!(wake.status, "delivered");
}
