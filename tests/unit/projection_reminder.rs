use crate::journal::{AssetRef, JournalEvent};
use crate::wire::{CONFLICT, RpcError};
use serde_json::json;
use uuid::Uuid;

fn fixture() -> (JournalEvent, serde_json::Value) {
    let created = "2026-01-01T00:00:00Z";
    let injected = "2026-01-01T00:00:01Z";
    let message = crate::context::render_harness_message(
        crate::context::HarnessOrigin::SystemReminder,
        created,
        injected,
        "bounded reminder",
    )
    .unwrap();
    let event = JournalEvent {
        schema_version: 2,
        event_id: Uuid::new_v4(),
        session_id: Uuid::new_v4(),
        seq: "1".into(),
        kind: "reminder.injected".into(),
        created_at: created.into(),
        payload: json!({
            "rule_id":"tasknode.self_stop",
            "trigger":"self_stop",
            "source_turn_id":Uuid::new_v4(),
            "tasknode_revision":1,
            "kind":"tasknode",
            "text":"bounded reminder",
            "target_agent_id":Uuid::new_v4(),
            "created_at":created,
            "injected_at":injected,
            "timezone":"UTC",
            "message":message,
        }),
        checksum: None,
    };
    (event, message)
}

fn read(_: &AssetRef) -> Result<Vec<u8>, RpcError> {
    Err(RpcError::new(CONFLICT, "unexpected asset read"))
}

#[test]
fn reminder_replay_rebuilds_the_frozen_rendering() {
    let (event, message) = fixture();
    assert_eq!(
        crate::projection::message_from_reader(&read, &event).unwrap(),
        message
    );
}

#[test]
fn reminder_replay_rejects_missing_or_drifting_rendering() {
    let (mut event, _) = fixture();
    event.payload["text"] = json!("tampered text");
    assert!(crate::projection::message_from_reader(&read, &event).is_err());

    let (mut event, _) = fixture();
    event.payload.as_object_mut().unwrap().remove("created_at");
    assert!(crate::projection::message_from_reader(&read, &event).is_err());

    let (mut event, _) = fixture();
    event.payload["timezone"] = json!("UTC+8");
    assert!(crate::projection::message_from_reader(&read, &event).is_err());

    let (mut event, _) = fixture();
    event.payload["message"]["content"] = json!("free-form replacement");
    assert!(crate::projection::message_from_reader(&read, &event).is_err());
}

fn chain_event(
    session: Uuid,
    seq: u64,
    event_id: Uuid,
    kind: &str,
    payload: serde_json::Value,
) -> JournalEvent {
    JournalEvent {
        schema_version: 2,
        event_id,
        session_id: session,
        seq: seq.to_string(),
        kind: kind.into(),
        created_at: "2026-01-01T00:00:00Z".into(),
        payload,
        checksum: None,
    }
}

#[test]
fn bound_reminders_require_the_complete_snapshot_reminder_delivery_chain() {
    let session = Uuid::new_v4();
    let run = Uuid::new_v4();
    let wake = Uuid::new_v4();
    let reminder = Uuid::new_v4();
    let source = Uuid::new_v4();
    let created = "2026-01-01T00:00:00Z";
    let injected = "2026-01-01T00:00:01Z";
    let common = json!({
        "rule_id":"tasknode.self_stop","trigger":"self_stop",
        "source_turn_id":source,"tasknode_revision":1,"kind":"tasknode",
        "text":"complete chain reminder","target_agent_id":session,
        "created_at":created,"injected_at":injected,"timezone":"UTC",
    });
    let snapshot = chain_event(
        session,
        1,
        Uuid::new_v4(),
        "request.snapshot",
        json!({"purpose":"main","run_id":run,"reminder":{
            "wake_id":wake,"event_id":reminder,"run_id":run,
            "rule_id":common["rule_id"],"trigger":common["trigger"],
            "source_turn_id":source,"tasknode_revision":1,"kind":"tasknode",
            "text":common["text"],"target_agent_id":session,
            "created_at":created,"injected_at":injected,"timezone":"UTC",
        }}),
    );
    let reminder_event = chain_event(session, 2, reminder, "reminder.injected", common);
    let delivery = chain_event(
        session,
        3,
        Uuid::new_v4(),
        "injection.delivered",
        json!({"snapshot_event_id":snapshot.event_id,"message_id":reminder,
            "target_agent_id":session,"source_event_seq":reminder_event.seq,
            "injected_at":injected,"rendered_content_ref":reminder}),
    );
    assert_eq!(
        crate::projection::bound_reminders(&[
            snapshot.clone(),
            reminder_event.clone(),
            delivery.clone()
        ]),
        [reminder].into_iter().collect()
    );
    assert!(
        crate::projection::bound_reminders(&[snapshot.clone(), reminder_event.clone()]).is_empty(),
        "snapshot + reminder without delivery is not effective history"
    );
    let mut bad_target = delivery.clone();
    bad_target.payload["target_agent_id"] = json!(Uuid::new_v4());
    assert!(
        crate::projection::bound_reminders(&[snapshot.clone(), reminder_event.clone(), bad_target])
            .is_empty()
    );
    let mut bad_run = snapshot.clone();
    bad_run.payload["run_id"] = json!(Uuid::new_v4());
    assert!(
        crate::projection::bound_reminders(&[bad_run, reminder_event.clone(), delivery.clone()])
            .is_empty()
    );
    let mut bad_order = delivery;
    bad_order.seq = "2".into();
    assert!(crate::projection::bound_reminders(&[snapshot, reminder_event, bad_order]).is_empty());
}

fn interval_chain_fixture() -> (Vec<JournalEvent>, Uuid) {
    let session = Uuid::new_v4();
    let run = Uuid::new_v4();
    let event_id = Uuid::new_v4();
    let due = "2026-01-01T00:00:00.000000Z";
    let created = "2026-01-01T00:00:00.000000Z";
    let injected = "2026-01-01T00:00:00.100000Z";
    let text = "interval chain";
    let message = crate::context::render_harness_message(
        crate::context::HarnessOrigin::SystemReminder,
        created,
        injected,
        text,
    )
    .unwrap();
    let metadata = json!({
        "rule_id":"tasknode.interval",
        "trigger":"interval",
        "kind":"time",
        "occurrence_id":due,
        "due_at":due,
        "interval_sec":600,
        "source_turn_id":run,
        "tasknode_revision":2,
        "text":text,
        "target_agent_id":session,
        "created_at":created,
        "injected_at":injected,
        "timezone":"UTC",
        "event_id":event_id,
        "run_id":run,
    });
    let snapshot = chain_event(
        session,
        1,
        Uuid::new_v4(),
        "request.snapshot",
        json!({"purpose":"main","run_id":run,"step_id":Uuid::new_v4(),"reminder":metadata.clone()}),
    );
    let mut reminder_payload = metadata.clone();
    reminder_payload.as_object_mut().unwrap().remove("event_id");
    reminder_payload.as_object_mut().unwrap().remove("run_id");
    reminder_payload["message"] = message;
    let reminder = chain_event(session, 2, event_id, "reminder.injected", reminder_payload);
    let delivery = chain_event(
        session,
        3,
        Uuid::new_v4(),
        "injection.delivered",
        json!({
            "source_event_seq":"2",
            "message_id":event_id,
            "target_agent_id":session,
            "snapshot_event_id":snapshot.event_id,
            "injected_at":injected,
            "rendered_content_ref":event_id,
        }),
    );
    (vec![snapshot, reminder, delivery], event_id)
}

#[test]
fn interval_bound_reminders_require_source_run_and_period() {
    let (history, event_id) = interval_chain_fixture();
    assert!(crate::projection::bound_reminders(&history).contains(&event_id));

    let mut bad = history.clone();
    bad[0].payload["reminder"]["source_turn_id"] = json!(Uuid::new_v4());
    assert!(crate::projection::bound_reminders(&bad).is_empty());

    let mut bad = history.clone();
    bad[0].payload["reminder"]["interval_sec"] = json!(59);
    assert!(crate::projection::bound_reminders(&bad).is_empty());

    let mut bad = history.clone();
    bad[0].payload["reminder"]["occurrence_id"] = json!("2026-01-01T00:00:01.000000Z");
    assert!(crate::projection::bound_reminders(&bad).is_empty());

    let mut bad = history;
    bad[2].payload["injected_at"] = json!("2026-01-01T00:00:02.000000Z");
    assert!(crate::projection::bound_reminders(&bad).is_empty());
}

#[test]
fn legacy_progress_reminder_remains_visible_with_original_rendering() {
    let at = "2026-01-01T00:00:00Z";
    let message = crate::context::render_harness_message(
        crate::context::HarnessOrigin::SystemReminder,
        at,
        at,
        "Progress checkpoint. This session is starting turn 10. Consider whether the session progress needs updating. If there is a material change, use progress_get then progress_update to record verified progress, blockers, or next actions. If nothing material changed, skip the update. Continue the current task without waiting for confirmation. This reminder is not additional authorization.",
    ).unwrap();
    let event = chain_event(
        Uuid::new_v4(),
        1,
        Uuid::new_v4(),
        crate::progress::REMINDER_EVENT,
        json!({"turn_number":10,"completed_steps":0,"injected_at":at,"message":message}),
    );
    assert!(crate::projection::is_effective_history(
        &event,
        &Default::default()
    ));
    assert_eq!(
        crate::projection::message_from_reader(&read, &event).unwrap(),
        message
    );
}

#[test]
fn observation_late_periodic_notices_ignore_other_boundaries_before_candidate_cap() {
    use crate::projection::observation_late_history;
    let (session, run, step, notice, snapshot) = (
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
    );
    let time = "2026-01-01T00:00:00Z";
    let mut history = vec![chain_event(
        session,
        1,
        notice,
        crate::context::CLOCK_NOTICE_EVENT,
        json!({"requires_binding":true,"run_id":run,"step_id":step,"injected_at":time}),
    )];
    for seq in 2..=102 {
        history.push(chain_event(session, seq, Uuid::new_v4(), crate::context::CLOCK_NOTICE_EVENT,
            json!({"requires_binding":true,"run_id":run,"step_id":Uuid::new_v4(),"injected_at":time})));
    }
    let checkpoint = Uuid::new_v4();
    history.push(chain_event(
        session,
        103,
        checkpoint,
        crate::progress::REMINDER_EVENT,
        json!({"requires_binding":true,"run_id":run,"step_id":step,"injected_at":time}),
    ));
    let context_ids: Vec<_> = history.iter().map(|event| event.event_id).collect();
    history.extend([
        chain_event(session, 104, snapshot, "request.snapshot", json!({"purpose":"main","run_id":run,"step_id":step,"step_clock":{"utc":time},"context_event_ids":context_ids})),
        chain_event(session, 105, Uuid::new_v4(), "model.response", json!({"purpose":"main","run_id":run,"step_id":step,"snapshot_event_id":snapshot})),
    ]);
    let (rows, truncated) = observation_late_history(
        history.iter().rev(),
        &[history.last().unwrap()],
        |id| history.iter().find(|event| event.event_id == id),
        104,
        105,
    );
    assert!(!truncated);
    assert_eq!(
        rows.iter().map(|event| event.event_id).collect::<Vec<_>>(),
        [notice, checkpoint]
    );
}

#[test]
fn observation_late_reminder_requires_a_unique_delivery_on_the_scanned_page() {
    use crate::projection::observation_late_history;
    let (mut history, event_id) = interval_chain_fixture();
    let late = |history: &[JournalEvent], after, scanned| {
        let page: Vec<_> = history
            .iter()
            .filter(|event| {
                let seq = event.seq.parse::<u64>().unwrap();
                after < seq && seq <= scanned
            })
            .collect();
        let (rows, truncated) = observation_late_history(
            history.iter().rev(),
            &page,
            |id| history.iter().find(|event| event.event_id == id),
            after,
            scanned,
        );
        assert!(!truncated);
        rows.into_iter()
            .map(|event| event.event_id)
            .collect::<Vec<_>>()
    };
    assert!(late(&history, 1, 2).is_empty());
    assert_eq!(late(&history, 2, 3), [event_id]);
    assert!(late(&history, 3, 3).is_empty());
    let mut duplicate = history[2].clone();
    duplicate.seq = "4".into();
    duplicate.event_id = Uuid::new_v4();
    history.push(duplicate);
    assert!(late(&history, 2, 3).is_empty());
}

#[test]
fn observation_binding_matches_full_projection_for_cross_window_chains() {
    use crate::projection::{bound_history, observation_bound_history};
    let (mut history, _) = interval_chain_fixture();
    let session = history[0].session_id;
    let mut duplicate = history[2].clone();
    duplicate.seq = "4".into();
    duplicate.event_id = Uuid::new_v4();
    let (run, step, modern_id, legacy_id) = (
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
    );
    let time = "2026-01-01T00:00:00Z";
    history.extend([
        chain_event(session, 5, legacy_id, crate::context::CLOCK_NOTICE_EVENT, json!({})),
        chain_event(session, 6, modern_id, crate::context::CLOCK_NOTICE_EVENT, json!({"requires_binding":true,"run_id":run,"step_id":step,"injected_at":time})),
        chain_event(session, 7, Uuid::new_v4(), crate::context::CLOCK_NOTICE_EVENT, json!({"requires_binding":true,"run_id":run,"step_id":step,"injected_at":time})),
        chain_event(session, 8, Uuid::new_v4(), "request.snapshot", json!({"purpose":"main","run_id":run,"step_id":step,"step_clock":{"utc":time},"context_event_ids":[modern_id,legacy_id]})),
    ]);
    let snapshot_id = history[6].event_id;
    history.push(chain_event(
        session,
        9,
        Uuid::new_v4(),
        "model.response",
        json!({"purpose":"main","run_id":run,"step_id":step,"snapshot_event_id":snapshot_id}),
    ));
    for blocker in [false, true] {
        for duplicate_delivery in [false, true] {
            let mut sample = history.clone();
            if !blocker {
                sample.retain(|event| event.seq != "7");
            }
            if duplicate_delivery {
                sample.insert(3, duplicate.clone());
            }
            let full = bound_history(&sample);
            for target in &sample {
                let observed = observation_bound_history(sample.iter().rev(), &[target], |id| {
                    sample.iter().find(|e| e.event_id == id)
                });
                assert_eq!(
                    observed.contains(&target.event_id),
                    full.contains(&target.event_id),
                    "target={}, blocker={blocker}, duplicate={duplicate_delivery}",
                    target.seq
                );
                assert!(observed.len() <= 1);
            }
        }
    }
}
