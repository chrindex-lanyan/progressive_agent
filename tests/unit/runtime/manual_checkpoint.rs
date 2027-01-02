use super::*;
use crate::projection::{CHECKPOINT_FIELD, CHECKPOINT_KIND, live_checkpoint};

async fn send(f: &Fixture, content: &str) {
    f.runtime
        .submit(f.session, Uuid::new_v4(), content.into())
        .await
        .unwrap();
    done(f).await;
}

pub(super) async fn compacted(standalone: bool, notes: Option<&'static str>) -> Fixture {
    let mut replies = vec![
        text("first reply"),
        text("second reply"),
        l2_reply("persistent goal"),
    ];
    if !standalone {
        replies.push(text("queued request done"));
    }
    replies.extend([text("after restart"), text("second followup")]);
    let f = fixture(
        replies,
        RuntimeSettings {
            context_budget_tokens: Some(60_000),
            compaction: crate::compaction::CompactionSettings {
                enabled: true,
                l1_keep_recent_messages: 2,
                ..Default::default()
            },
            ..RuntimeSettings::default()
        },
    )
    .await;
    f.runtime.activate();
    send(&f, &format!("early-raw-history {}", "work ".repeat(1600))).await;
    send(&f, "second turn").await;
    if let Some(notes) = notes {
        let session = f.session;
        f.runtime
            .db(move |store| {
                store.set_blackboard_mode(session, true)?;
                store.write_blackboard_file(session, notes)
            })
            .await
            .unwrap();
    }
    if standalone {
        f.runtime.request_compact(f.session).await.unwrap();
        done(&f).await;
    } else {
        f.runtime.queue_compact(f.session).await.unwrap();
        send(&f, "queued turn").await;
    }
    f
}

#[tokio::test]
async fn manual_summary_retries_invalid_json_once_and_replays_the_corrected_candidate() {
    let f = fixture(
        vec![
            text("first"),
            text("second"),
            text("{"),
            l2_reply("recovered goal"),
            text("continued"),
        ],
        RuntimeSettings {
            context_budget_tokens: Some(60_000),
            compaction: crate::compaction::CompactionSettings {
                l1_keep_recent_messages: 2,
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .await;
    f.runtime.activate();
    send(&f, &"work ".repeat(1600)).await;
    send(&f, "second turn").await;
    f.runtime.request_compact(f.session).await.unwrap();
    done(&f).await;
    let state = f.runtime.state_window(f.session).await.unwrap();
    assert_eq!(state["usage"]["compaction"]["summary_requests"], 2);
    assert_eq!(
        state["usage"]["compaction"]["history"][0]["outcome"],
        "applied"
    );
    send(&f, "continue").await;
    assert_eq!(
        f.runtime.replay(f.session).await.unwrap()["replayable"],
        true
    );
    let requests = f.mock.requests.lock().unwrap();
    assert_eq!(requests.len(), 5);
    assert_eq!(requests[2], requests[3]);
    assert!(requests[4].to_string().contains("recovered goal"));
}

#[tokio::test]
async fn manual_checkpoint_survives_reopen_and_multiple_fitting_main_requests() {
    for standalone in [true, false] {
        let mut f = compacted(standalone, None).await;
        let history = events(&f).await;
        let anchor = history
            .iter()
            .find(|e| e.payload["manual_compact"] == true && e.payload["projection_version"] == 4)
            .unwrap();
        assert_eq!(
            anchor.kind,
            if standalone {
                CHECKPOINT_KIND
            } else {
                "request.snapshot"
            }
        );
        let actual_requests = if standalone { 3 } else { 4 };
        let replay = f.runtime.replay(f.session).await.unwrap();
        assert_eq!(replay["replayable"], true);
        assert_eq!(
            replay["requests"].as_array().unwrap().len(),
            actual_requests
        );
        assert_eq!(f.mock.requests.lock().unwrap().len(), actual_requests);

        reopen_fixture(&mut f).await;
        f.runtime.activate();
        send(&f, "retain this suffix").await;
        send(&f, "last turn").await;
        let later = events(&f).await;
        let mains: Vec<_> = later[history.len()..]
            .iter()
            .filter(|e| e.kind == "request.snapshot" && e.payload["purpose"] == "main")
            .collect();
        assert_eq!(mains.len(), 2);
        for main in mains {
            assert_eq!(main.payload[CHECKPOINT_FIELD], json!(anchor.event_id));
            assert_eq!(main.payload["context_event_ids"][0], json!(anchor.event_id));
        }
        assert_eq!(
            f.runtime.replay(f.session).await.unwrap()["replayable"],
            true
        );
        let requests = f.mock.requests.lock().unwrap();
        assert_eq!(requests.len(), actual_requests + 2);
        for request in &requests[actual_requests..] {
            let messages = request["messages"].to_string();
            assert!(messages.contains("persistent goal"));
            assert!(messages.contains("retain this suffix"));
            assert!(!messages.contains("early-raw-history"));
        }
    }
}

#[tokio::test]
async fn in_turn_summary_keeps_its_prefix_across_restart_and_board_edits() {
    for notes in ["", "private pinned notes"] {
        let mut f = compacted(false, Some(notes)).await;
        let session = f.session;
        reopen_fixture(&mut f).await;
        f.runtime.activate();
        f.runtime
            .db(move |store| store.write_blackboard_file(session, "changed notes"))
            .await
            .unwrap();
        send(&f, "resume after compaction").await;
        f.runtime
            .db(move |store| store.set_blackboard_mode(session, false))
            .await
            .unwrap();
        send(&f, "board disabled").await;
        assert_eq!(f.runtime.replay(session).await.unwrap()["replayable"], true);

        let requests = f.mock.requests.lock().unwrap();
        let before = requests[3]["messages"].as_array().unwrap();
        let after = requests[4]["messages"].as_array().unwrap();
        assert!(after.starts_with(before));
        let summary = before[1]["content"].as_str().unwrap();
        assert!(summary.contains("persistent goal"));
        assert_eq!(summary.contains("Blackboard:"), !notes.is_empty());
        assert!(!summary.contains("private pinned notes"));
        assert!(!requests[4].to_string().contains("changed notes"));
        assert!(
            !requests[5]["messages"][1]["content"]
                .as_str()
                .unwrap()
                .contains("Blackboard:")
        );
    }
}

#[tokio::test]
async fn standalone_checkpoint_preserves_one_blackboard_note_and_replays_after_mode_change() {
    const NOTES: &str = "private pinned notes";
    let hint = crate::blackboard::L2_NOTE;
    for enabled in [true, false] {
        let mut f = compacted(true, Some(NOTES)).await;
        reopen_fixture(&mut f).await;
        f.runtime.activate();
        let session = f.session;
        f.runtime
            .db(move |store| store.set_blackboard_mode(session, enabled))
            .await
            .unwrap();
        send(&f, "resume after compaction").await;
        send(&f, "another turn").await;
        f.runtime
            .db(move |store| store.set_blackboard_mode(session, !enabled))
            .await
            .unwrap();
        assert_eq!(f.runtime.replay(session).await.unwrap()["replayable"], true);

        let history = events(&f).await;
        let mut mains = history
            .iter()
            .filter(|e| e.kind == "request.snapshot" && e.payload.get(CHECKPOINT_FIELD).is_some());
        let requests = f.mock.requests.lock().unwrap().clone();
        assert_eq!(requests.len(), 5);
        let store = f.runtime.store.lock().unwrap();
        for request in &requests[3..] {
            let summary = request["messages"][1]["content"].as_str().unwrap();
            assert!(summary.contains("persistent goal"));
            assert!(!summary.contains(NOTES));
            assert_eq!(summary.matches(hint).count(), usize::from(enabled));
            let snapshot = mains.next().unwrap();
            let rebuilt =
                crate::projection::project_snapshot(&|r| store.read_asset(r), snapshot, &history)
                    .unwrap();
            assert_eq!(&rebuilt, request);
        }
    }
}

#[tokio::test]
async fn legacy_standalone_receipts_replay_the_note_only_on_the_first_request() {
    let f = compacted(true, Some("saved")).await;
    send(&f, "first").await;
    send(&f, "second").await;
    let mut history = events(&f).await;
    // Pre-retention snapshots have no source marker and record delivery only
    // on the first main request. Rebuild using just their frozen assets.
    for event in &mut history {
        if event.kind == CHECKPOINT_KIND {
            event
                .payload
                .as_object_mut()
                .unwrap()
                .remove(crate::projection::RETAIN_NOTE_FIELD);
        }
    }
    // The pre-retention writer sent no note in the second body. Recreate its
    // digest independently of projection, then verify all snapshots as a unit.
    let mut second_body = f.mock.requests.lock().unwrap()[4].clone();
    let content = &mut second_body["messages"][1]["content"];
    *content = json!(
        content
            .as_str()
            .unwrap()
            .strip_suffix(&format!("\n\n{}", crate::blackboard::L2_NOTE))
            .unwrap()
    );
    let second = history
        .iter_mut()
        .filter(|e| e.kind == "request.snapshot" && e.payload.get(CHECKPOINT_FIELD).is_some())
        .nth(1)
        .unwrap();
    let payload = second.payload.as_object_mut().unwrap();
    payload.remove(crate::projection::CHECKPOINT_HINT_FIELD);
    payload.remove("request_body_asset");
    payload.insert(
        "request_sha256".into(),
        json!(crate::compaction::digest(
            &serde_json::to_vec(&second_body).unwrap()
        )),
    );
    let store = f.runtime.store.lock().unwrap();
    let report =
        crate::projection::replay_events(f.session, &history, &|r| store.read_asset(r)).unwrap();
    assert_eq!(report["replayable"], true, "{report}");
}

#[tokio::test]
async fn blackboard_toggle_during_compaction_applies_on_the_next_step() {
    let f = compacted(true, Some("private note")).await;
    let session = f.session;
    f.mock.replies.lock().unwrap().extend([
        l2_reply("combined goal"),
        text("updated"),
        text("continued"),
    ]);
    send(&f, &"details ".repeat(800)).await;
    send(&f, "keep this").await;

    f.runtime.queue_compact(session).await.unwrap();
    let gate = install_notify_race_gate(&f.runtime, NotifyRaceSite::PostPrepareMain);
    f.runtime
        .submit(session, Uuid::new_v4(), "compress".into())
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), gate.entered.notified())
        .await
        .unwrap();
    f.runtime
        .db(move |s| s.set_blackboard_mode(session, false))
        .await
        .unwrap();
    gate.release.notify_one();
    done(&f).await;
    send(&f, "next step").await;
    assert_eq!(f.runtime.replay(session).await.unwrap()["replayable"], true);
    let requests = f.mock.requests.lock().unwrap();
    assert_eq!(requests.len(), 8);
    for (i, enabled) in [(6, true), (7, false)] {
        let summary = requests[i]["messages"][1]["content"].as_str().unwrap();
        assert!(summary.contains("combined goal"));
        assert_eq!(summary.contains(crate::blackboard::L2_NOTE), enabled);
    }
}

#[tokio::test]
async fn newer_manual_checkpoint_keeps_the_original_cutoff_chain_after_reopen() {
    let mut f = compacted(true, None).await;
    f.mock
        .replies
        .lock()
        .unwrap()
        .extend([l2_reply("combined goal"), text("done")]);
    send(&f, &format!("later-raw-history {}", "details ".repeat(800))).await;
    send(&f, "retain latest turn").await;
    f.runtime.request_compact(f.session).await.unwrap();
    done(&f).await;
    let history = events(&f).await;
    let anchors: Vec<_> = history
        .iter()
        .filter(|e| e.kind == CHECKPOINT_KIND)
        .collect();
    assert_eq!(anchors.len(), 2);
    assert_eq!(
        anchors[1].payload[CHECKPOINT_FIELD],
        json!(anchors[0].event_id)
    );
    reopen_fixture(&mut f).await;
    f.runtime.activate();
    send(&f, "after second checkpoint").await;
    assert_eq!(
        f.runtime.replay(f.session).await.unwrap()["replayable"],
        true
    );
    let requests = f.mock.requests.lock().unwrap();
    assert_eq!(requests.len(), 7);
    let messages = requests[6]["messages"].to_string();
    assert!(messages.contains("combined goal"));
    assert!(messages.contains("retain latest turn"));
    assert!(!messages.contains("early-raw-history"));
    assert!(!messages.contains("later-raw-history"));
}

#[tokio::test]
async fn live_checkpoint_reuses_frozen_prefix_but_not_a_different_proof_mode() {
    let f = compacted(true, None).await;
    let first = events(&f).await;
    let anchor = first.iter().find(|e| e.kind == CHECKPOINT_KIND).unwrap();
    let config: ProviderConfig =
        serde_json::from_value(anchor.payload["provider_config"].clone()).unwrap();
    let selection = &anchor.payload["selection"];
    send(&f, "new tail").await;
    let next = events(&f).await;
    let store = f.runtime.store.lock().unwrap();
    let calls = std::cell::Cell::new(0);
    let read = |r: &crate::journal::AssetRef| {
        calls.set(calls.get() + 1);
        store.read_asset(r)
    };
    let mut cached = None;
    let mut resolve = |events: &[JournalEvent], saved| {
        live_checkpoint(
            &read,
            events,
            selection,
            &config,
            saved,
            &crate::projection::live_model_history(events),
            &mut cached,
        )
        .unwrap()
        .unwrap()
        .snapshot_id
    };
    assert_eq!(resolve(&first, true), anchor.event_id);
    let initial = calls.get();
    assert!(initial > 0);
    assert_eq!(resolve(&next, true), anchor.event_id);
    assert_eq!(calls.get(), initial);
    assert_eq!(resolve(&next, false), anchor.event_id);
    assert!(calls.get() > initial);
    calls.set(0);
    assert_eq!(resolve(&next, false), anchor.event_id);
    assert_eq!(calls.get(), 0);
    crate::projection::replay_events(f.session, &next, &read).unwrap();
    assert!(
        calls.get() > 0,
        "explicit replay must load the original assets"
    );
}

#[tokio::test]
async fn manual_checkpoint_preserves_candidate_proof_and_legacy_threshold_across_models() {
    let f = compacted(true, None).await;
    let mut history = events(&f).await;
    let index = history
        .iter()
        .position(|e| e.kind == CHECKPOINT_KIND)
        .unwrap();
    let p = &history[index].payload;
    let config: ProviderConfig = serde_json::from_value(p["provider_config"].clone()).unwrap();
    let selection = p["selection"].clone();
    let store = f.runtime.store.lock().unwrap();
    let read = |r: &crate::journal::AssetRef| store.read_asset(r);
    let mut changed = config.clone();
    changed.model = "different-wire-model".into();
    assert_eq!(
        live_checkpoint(
            &read,
            &history,
            &selection,
            &changed,
            true,
            &crate::projection::live_model_history(&history),
            &mut None
        )
        .unwrap()
        .unwrap()
        .snapshot_id,
        history[index].event_id
    );
    // Even a matching stored request copy is not evidence of a standalone summary.
    let mut bad = history.clone();
    bad[index].payload["context_summary_candidate_event_id"] = json!(Uuid::new_v4());
    assert!(
        live_checkpoint(
            &read,
            &bad,
            &selection,
            &changed,
            true,
            &crate::projection::live_model_history(&bad),
            &mut None
        )
        .is_err()
    );
    assert!(crate::projection::replay_events(f.session, &bad, &read).is_err());
    // An old, unmarked v4 snapshot with a short prefix still follows the automatic threshold.
    history[index].kind = "request.snapshot".into();
    history[index]
        .payload
        .as_object_mut()
        .unwrap()
        .remove("manual_compact");
    assert!(
        live_checkpoint(
            &read,
            &history,
            &selection,
            &config,
            true,
            &crate::projection::live_model_history(&history),
            &mut None
        )
        .unwrap()
        .is_none()
    );
    // A new route cannot use the old candidate cache. Even a short committed
    // summary survives when switching back to a non-continuation model.
    let other = json!({"provider_id":"other","model_id":"default"});
    assert_eq!(
        live_checkpoint(
            &read,
            &history,
            &other,
            &config,
            true,
            &crate::projection::live_model_history(&history),
            &mut None
        )
        .unwrap()
        .unwrap()
        .snapshot_id,
        history[index].event_id
    );
}
