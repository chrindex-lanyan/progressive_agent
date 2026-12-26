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

#[tokio::test]
async fn automatic_summary_skips_a_parallel_group_too_large_after_wire_escaping() {
    for prefix in [false, true] {
        check_oversized_group(prefix).await;
    }
}

async fn check_oversized_group(prefix: bool) {
    let mut replies = Vec::new();
    if prefix {
        let mut first = text("first reply");
        first.1["__mock_usage"] =
            json!({"prompt_tokens":97_000,"completion_tokens":1,"total_tokens":97_001});
        replies.extend([l2_reply("FIRST RANGE"), first]);
    }
    replies.extend([l2_reply("LATER RANGE"), text("continued"), text("reopened")]);
    let mut f = fixture(
        replies,
        RuntimeSettings {
            context_budget_tokens: Some(128_000),
            compaction: crate::compaction::CompactionSettings {
                l1_enabled: false,
                l1_keep_recent_messages: 2,
                soft_trigger_pct: Some(72),
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .await;
    let session = f.session;
    f.runtime.hydrate(session).await.unwrap();
    f.runtime.bind_session_model(session).await.unwrap();
    f.runtime.activate();
    if prefix {
        append_text(&f, &"inspect the files ".repeat(550)).await;
    } else {
        append_text(&f, &"inspect ".repeat(10)).await;
    }
    let message = calls(&[
        ("first-read", "file.read", json!({"path":"a"})),
        ("second-read", "file.read", json!({"path":"b"})),
    ])
    .1;
    let slots = call_slots(&message).unwrap();
    f.runtime
        .append(
            session,
            "model.response",
            json!({"purpose":"main","message":message,"call_slots":slots}),
        )
        .await
        .unwrap();
    // Both results fit together in the canonical input and in the main
    // request. Embedding them as a JSON string in the summary exceeds 128K.
    let content = json!({"status":"completed","effect":"read",
        "result":{"stdout":"\"".repeat(30_000)},"artifacts":[]})
    .to_string();
    for slot in &slots {
        f.runtime
            .append_id(
                session,
                slot.primary_result_event_id,
                "tool.result",
                json!({
                    "call_id":slot.call_id,"primary_result_event_id":slot.primary_result_event_id,
                    "provider_tool_id":slot.provider_tool_id,"status":"completed","effect":"read",
                    "tool_layer_failure":false,"format_error":false,
                    "message":{"role":"tool","tool_call_id":slot.provider_tool_id,"content":content}
                }),
            )
            .await
            .unwrap();
    }
    append_text(&f, &"later text ".repeat(10_000)).await;
    append_text(&f, "recent one").await;
    append_text(&f, "recent two").await;
    for _ in 0..=usize::from(prefix) {
        submit(&f).await;
        done(&f).await;
        assert!(!controls(&f).await.budget_exhausted);
    }
    reopen_fixture(&mut f).await;
    submit(&f).await;
    done(&f).await;
    let requests = f.mock.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), if prefix { 5 } else { 3 });
    let summary = requests[requests.len() - 3]["messages"].to_string();
    assert!(summary.contains("later text"));
    assert!(!summary.contains("first-read") && !summary.contains("second-read"));
    for main in requests.iter().rev().take(2) {
        let messages = main["messages"].as_array().unwrap();
        let tools: Vec<_> = messages.iter().filter(|m| m["role"] == "tool").collect();
        assert_eq!(tools.len(), 2);
        for (tool, slot) in tools.iter().zip(&slots) {
            assert_eq!(tool["tool_call_id"], slot.provider_tool_id);
            assert!(tool["content"] == content);
        }
        let view = main["messages"].to_string();
        assert!(view.find("second-read").unwrap() < view.find("LATER RANGE").unwrap());
        assert_eq!(view.contains("FIRST RANGE"), prefix);
    }
    assert_eq!(f.runtime.replay(session).await.unwrap()["replayable"], true);
}

#[tokio::test]
async fn automatic_compaction_passes_an_acknowledged_parallel_group_and_replays() {
    for prefix in [false, true] {
        let mut replies = Vec::new();
        if prefix {
            replies.extend([l2_reply("FIRST RANGE"), text("first step")]);
        }
        replies.extend([
            l2_reply("SECOND RANGE"),
            text("second step"),
            text("reopened"),
        ]);
        let mut f = fixture(
            replies,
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
        let session = f.session;
        f.runtime.hydrate(session).await.unwrap();
        f.runtime.bind_session_model(session).await.unwrap();
        f.runtime.activate();
        if prefix {
            append_text(&f, &"first old message ".repeat(550)).await;
        }
        let slots = f
            .runtime
            .db(move |store| {
                let result =
                    json!({"code":"outcome_unknown","stdout":"partial output ".repeat(800)});
                Ok(crate::runtime::management_tests::seed_unknowns_with_result(
                    store, session, 2, result,
                )
                .0)
            })
            .await
            .unwrap();
        reopen_fixture(&mut f).await;
        f.runtime.activate();
        for slot in slots {
            f.runtime
                .acknowledge_unknown_effect(
                    session,
                    Uuid::new_v4(),
                    slot.call_id,
                    slot.primary_result_event_id,
                )
                .await
                .unwrap();
        }
        append_text(&f, &"second old message ".repeat(6700)).await;
        append_text(&f, "recent one").await;
        append_text(&f, "recent two").await;
        // A useful prefix is committed first. Its small size must not cause
        // the next step to keep summarizing the same pre-tool history.
        for _ in 0..=usize::from(prefix) {
            submit(&f).await;
            if controls(&f).await.user_stopped {
                f.runtime.resume(session, false).await.unwrap();
            }
            done(&f).await;
        }
        reopen_fixture(&mut f).await;
        submit(&f).await;
        if controls(&f).await.user_stopped {
            f.runtime.resume(session, false).await.unwrap();
        }
        done(&f).await;
        let requests = f.mock.requests.lock().unwrap().clone();
        assert_eq!(requests.len(), if prefix { 5 } else { 3 });
        for request in requests.iter().step_by(2).take(1 + usize::from(prefix)) {
            assert!(!request.to_string().contains("historical-call-"));
        }
        for request in requests.iter().rev().take(2) {
            let messages = request["messages"].to_string();
            assert_eq!(messages.matches("outcome_unknown").count(), 2);
            assert_eq!(messages.matches("partial output ").count(), 1600);
            assert!(
                messages.find("outcome_unknown").unwrap() < messages.find("SECOND RANGE").unwrap()
            );
            assert_eq!(messages.contains("FIRST RANGE"), prefix);
            assert!(!messages.contains("old message"));
        }
        for index in 0..2 {
            assert!(!exists(f.workspace.join(format!("must-not-run-{index}.txt"))).await);
        }
        assert_eq!(f.runtime.replay(session).await.unwrap()["replayable"], true);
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
