use super::*;

async fn append_text(f: &Fixture, content: &str) {
    f.runtime
        .append(
            f.session,
            "user.message",
            old_user_payload(content.to_owned()),
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn manual_skips_a_protected_group_and_replays_both_intervals() {
    for pressure in [false, true] {
        check_segments(pressure).await;
    }
}

async fn check_segments(pressure: bool) {
    let mut f = fixture(
        vec![
            l2_reply("FIRST RANGE"),
            l2_reply("SECOND RANGE"),
            text("after restart"),
        ],
        RuntimeSettings {
            context_budget_tokens: Some(128_000),
            compaction: crate::compaction::CompactionSettings {
                l1_keep_recent_messages: 2,
                soft_trigger_pct: Some(25),
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .await;
    f.runtime.hydrate(f.session).await.unwrap();
    f.runtime.bind_session_model(f.session).await.unwrap();
    f.runtime.activate();
    append_text(&f, &"first old message ".repeat(550)).await;
    let session = f.session;
    let slot = f
        .runtime
        .db(move |store| {
            let (mut slots, _) = crate::runtime::management_tests::seed_unknowns(store, session, 1);
            Ok(slots.remove(0))
        })
        .await
        .unwrap();
    reopen_fixture(&mut f).await;
    f.runtime.activate();
    f.runtime
        .acknowledge_unknown_effect(
            f.session,
            Uuid::new_v4(),
            slot.call_id,
            slot.primary_result_event_id,
        )
        .await
        .unwrap();
    append_text(
        &f,
        &"second old message ".repeat(if pressure { 6700 } else { 600 }),
    )
    .await;
    append_text(&f, "recent one").await;
    append_text(&f, "recent two").await;
    // Under pressure both intervals should be compacted by a single command.
    for _ in 0..if pressure { 2 } else { 3 } {
        f.runtime.request_compact(f.session).await.unwrap();
        done(&f).await;
    }
    let history = events(&f).await;
    let checkpoints: Vec<_> = history
        .iter()
        .filter(|e| e.kind == "context.checkpoint")
        .collect();
    assert_eq!(checkpoints.len(), 2, "pressure={pressure}");
    assert_eq!(
        checkpoints[1].payload["context_plan_summary"]["l2"]["insertion_index"],
        3
    );
    assert_eq!(f.mock.requests.lock().unwrap().len(), 2);
    assert_eq!(
        history.last().unwrap().payload["reason"],
        "l2_no_new_history"
    );
    assert_eq!(
        f.runtime.replay(f.session).await.unwrap()["replayable"],
        true
    );
    reopen_fixture(&mut f).await;
    f.runtime.activate();
    submit(&f).await;
    f.runtime.resume(f.session, false).await.unwrap();
    done(&f).await;
    let requests = f.mock.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 3);
    for request in &requests[..2] {
        assert!(!request.to_string().contains("outcome_unknown"));
    }
    let actual = requests[2]["messages"].to_string();
    assert!(actual.find("FIRST RANGE").unwrap() < actual.find("outcome_unknown").unwrap());
    assert!(actual.find("outcome_unknown").unwrap() < actual.find("SECOND RANGE").unwrap());
    assert!(actual.contains("recent one"));
    assert!(!actual.contains("old message"));
    assert_eq!(
        f.runtime.replay(f.session).await.unwrap()["replayable"],
        true
    );
}
