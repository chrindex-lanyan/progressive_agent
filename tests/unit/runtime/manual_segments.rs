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

async fn append_parallel_reads(f: &Fixture, content: &str) -> Vec<CallSlot> {
    let session = f.session;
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
    slots
}

pub(super) async fn append_acknowledged_gap(f: &mut Fixture) {
    let session = f.session;
    let slot = f
        .runtime
        .db(move |store| {
            let (mut slots, _) = crate::runtime::management_tests::seed_unknowns(store, session, 1);
            Ok(slots.remove(0))
        })
        .await
        .unwrap();
    reopen_fixture(f).await;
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
}

#[tokio::test]
async fn observed_unknown_can_be_summarized_and_replayed_without_verifying_the_effect() {
    let mut f = fixture(
        vec![
            text(""),
            text("I will check before repeating"),
            l2_reply("CHECK FIRST"),
            text("after restart"),
        ],
        RuntimeSettings {
            context_budget_tokens: Some(128_000),
            compaction: crate::compaction::CompactionSettings {
                l1_keep_recent_messages: 2,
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
    append_acknowledged_gap(&mut f).await;
    let before = events(&f).await;
    let result = before.iter().find(|e| e.kind == "tool.result").unwrap();
    assert!(crate::projection::observed_unknown_results(&before).is_empty());
    submit(&f).await;
    if controls(&f).await.user_stopped {
        f.runtime.resume(session, false).await.unwrap();
    }
    done(&f).await;
    let mut seen = events(&f).await;
    let blank = seen
        .iter()
        .enumerate()
        .skip(before.len())
        .find(|(_, e)| e.kind == "model.response")
        .unwrap()
        .0;
    assert!(crate::projection::observed_unknown_results(&seen[..=blank]).is_empty());
    assert!(crate::projection::observed_unknown_results(&seen).contains(&result.event_id));
    let mut omitted = seen.clone();
    let snapshot = omitted
        .iter_mut()
        .rev()
        .find(|e| e.kind == "request.snapshot" && e.payload["purpose"] == "main")
        .unwrap();
    snapshot.payload["context_event_ids"] = json!([]);
    assert!(crate::projection::observed_unknown_results(&omitted).is_empty());
    let response = seen
        .iter_mut()
        .rev()
        .find(|e| e.kind == "model.response")
        .unwrap();
    response.kind = "model.failed".into();
    assert!(crate::projection::observed_unknown_results(&seen).is_empty());
    append_text(&f, &"older notes ".repeat(950)).await;
    append_text(&f, "recent one").await;
    append_text(&f, "recent two").await;
    f.runtime.request_compact(session).await.unwrap();
    done(&f).await;
    assert!(
        events(&f)
            .await
            .iter()
            .any(|e| e.kind == "context.checkpoint")
    );
    reopen_fixture(&mut f).await;
    submit(&f).await;
    done(&f).await;
    let requests = f.mock.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 4);
    assert!(requests[0].to_string().contains("outcome_unknown"));
    assert!(requests[1].to_string().contains("outcome_unknown"));
    let summary = requests[2]["messages"].as_array().unwrap().last().unwrap()["content"]
        .as_str()
        .unwrap();
    assert!(summary.contains(r#""outcome":"unknown""#));
    let last = requests[3].to_string();
    assert!(last.contains("CHECK FIRST"));
    assert!(!last.contains("historical-call-"));
    assert!(!exists(f.workspace.join("must-not-run-0.txt")).await);
    let after = events(&f).await;
    assert_eq!(
        after
            .iter()
            .find(|e| e.event_id == result.event_id)
            .unwrap()
            .payload,
        result.payload
    );
    assert_eq!(f.runtime.replay(session).await.unwrap()["replayable"], true);
}

#[tokio::test]
async fn manual_skips_a_protected_group_and_replays_both_intervals() {
    for pressure in [false, true] {
        check_segments(pressure).await;
    }
}

#[tokio::test]
async fn manual_keeps_a_nonshrinking_range_and_summarizes_after_the_gap() {
    check_nonshrinking_range(true, false).await;
    check_nonshrinking_range(true, true).await;
}

#[tokio::test]
async fn automatic_hard_pressure_skips_a_nonshrinking_range() {
    check_nonshrinking_range(false, false).await;
}

async fn check_nonshrinking_range(manual: bool, format_retry: bool) {
    let mut replies = vec![
        l2_reply(&"retain unchanged requirements ".repeat(16)),
        l2_reply("SECOND RANGE"),
        text("ok"),
    ];
    if format_retry {
        replies.insert(0, text("invalid json"));
    }
    let mut f = fixture(
        replies,
        RuntimeSettings {
            model_retry_limit: 1,
            context_budget_tokens: Some(64_000),
            compaction: crate::compaction::CompactionSettings {
                // Automatic planning sees the new user message as well.
                l1_keep_recent_messages: if manual { 2 } else { 3 },
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .await;
    f.runtime.hydrate(f.session).await.unwrap();
    f.runtime.bind_session_model(f.session).await.unwrap();
    f.runtime.activate();
    append_text(&f, &"a".repeat(530)).await;
    append_acknowledged_gap(&mut f).await;
    append_text(&f, &"b".repeat(170_000)).await;
    append_text(&f, &"c".repeat(80_000)).await;
    append_text(&f, "recent").await;
    if manual {
        if format_retry {
            // The retry takes the second slot. The next command can reuse the
            // first candidate, but it still must move past that interval.
            f.runtime.request_compact(f.session).await.unwrap();
            done(&f).await;
            assert_eq!(f.mock.requests.lock().unwrap().len(), 2);
            assert!(
                !events(&f)
                    .await
                    .iter()
                    .any(|e| e.kind == "context.checkpoint")
            );
        }
        f.runtime.request_compact(f.session).await.unwrap();
        done(&f).await;
        let history = events(&f).await;
        assert_eq!(
            history
                .iter()
                .filter(|e| e.kind == "context.checkpoint")
                .count(),
            1
        );
        assert_eq!(
            f.mock.requests.lock().unwrap().len(),
            2 + usize::from(format_retry)
        );
        reopen_fixture(&mut f).await;
        f.runtime.activate();
    }
    submit(&f).await;
    if controls(&f).await.user_stopped {
        f.runtime.resume(f.session, false).await.unwrap();
    }
    done(&f).await;
    assert_eq!(
        f.runtime.replay(f.session).await.unwrap()["replayable"],
        true
    );
    let requests = f.mock.requests.lock().unwrap();
    assert_eq!(requests.len(), 3 + usize::from(format_retry));
    let body = requests.last().unwrap().to_string();
    assert!(body.contains(&"a".repeat(530)));
    assert!(body.contains("outcome_unknown"));
    assert!(body.contains("SECOND RANGE"));
    assert!(!body.contains(&"b".repeat(500)));
    assert!(body.contains(&"c".repeat(80_000)));
}

#[tokio::test]
async fn lower_pressure_keeps_the_automatic_summary_over_a_manual_checkpoint() {
    check_lower_pressure(true).await;
    check_lower_pressure(false).await;
}

async fn check_lower_pressure(l1_enabled: bool) {
    let f = super::manual_l1::tool_history(true, l2_reply("manual listing goal")).await;
    let mut settings = f.runtime.live_settings();
    settings.compaction.l1_enabled = l1_enabled;
    let mut relaxed = settings.clone();
    settings.context_budget_tokens = Some(96_000);
    settings.compaction.soft_trigger_pct = Some(25);
    f.runtime.install_runtime_settings(settings);
    append_text(&f, &"oldhistory".repeat(9600)).await;
    append_text(&f, "latest input").await;
    f.mock
        .replies
        .lock()
        .unwrap()
        .push_front(l2_reply("auto listing goal"));
    submit(&f).await;
    done(&f).await;
    // Relax only one limit. Neither change should regenerate the summary.
    if !l1_enabled {
        relaxed.context_budget_tokens = Some(96_000);
        relaxed.compaction.soft_trigger_pct = Some(60);
    }
    f.runtime.install_runtime_settings(relaxed);
    submit(&f).await;
    done(&f).await;
    assert_eq!(
        f.runtime.replay(f.session).await.unwrap()["replayable"],
        true
    );
    let requests = f.mock.requests.lock().unwrap();
    assert_eq!(requests.len(), 8);
    for request in &requests[6..] {
        let body = request.to_string();
        assert!(body.contains("auto listing goal"));
        assert!(!body.contains("manual listing goal"));
        assert!(!body.contains("oldhistory"));
        assert!(body.contains("latest input"));
    }
}

#[tokio::test]
async fn automatic_compaction_crosses_a_protected_gap_before_sending_once() {
    let mut f = fixture(
        vec![
            l2_reply("FIRST RANGE"),
            l2_reply("SECOND RANGE"),
            text("done"),
        ],
        RuntimeSettings {
            context_budget_tokens: Some(64_000),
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
    f.runtime.activate();
    append_text(&f, &"a".repeat(170_000)).await;
    append_acknowledged_gap(&mut f).await;
    append_text(&f, &"b".repeat(170_000)).await;
    append_text(&f, &"c".repeat(80_000)).await;
    submit(&f).await;
    f.runtime.resume(f.session, false).await.unwrap();
    done(&f).await;
    let history = events(&f).await;
    let requests = f.mock.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 3, "{:?}", history.last().unwrap().payload);
    let checkpoint = history
        .iter()
        .find(|e| e.kind == "context.checkpoint")
        .unwrap();
    assert_eq!(checkpoint.payload["input_ids"], json!([]));
    assert_ne!(checkpoint.payload["manual_compact"], true);
    assert_eq!(
        history
            .iter()
            .filter(|e| e.kind == "request.snapshot" && e.payload["purpose"] == "main")
            .count(),
        1
    );
    for req in &requests[..2] {
        assert!(!req.to_string().contains("outcome_unknown"));
    }
    let messages = requests[2]["messages"].to_string();
    assert!(messages.find("FIRST RANGE").unwrap() < messages.find("outcome_unknown").unwrap());
    assert!(messages.find("outcome_unknown").unwrap() < messages.find("SECOND RANGE").unwrap());
    assert!(messages.contains(&"c".repeat(80_000)));
    assert_eq!(
        f.runtime.replay(f.session).await.unwrap()["replayable"],
        true
    );
}

#[tokio::test]
async fn manual_compaction_can_need_both_intervals_to_fit() {
    check_both_required(false).await;
    check_both_required(true).await;
}

async fn check_both_required(fail_second: bool) {
    let mut replies = vec![l2_reply("FIRST RANGE")];
    if fail_second {
        replies.push(text("invalid summary"));
    }
    replies.extend([l2_reply("SECOND RANGE"), text("after restart")]);
    let mut f = fixture(
        replies,
        RuntimeSettings {
            context_budget_tokens: Some(64_000),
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
    f.runtime.activate();
    // Each interval fits its own summary request. Either interval plus
    // the recent tail alone exceeds the 64K main input window.
    append_text(&f, &"a".repeat(170_000)).await;
    append_acknowledged_gap(&mut f).await;
    append_text(&f, &"b".repeat(170_000)).await;
    append_text(&f, &"c".repeat(80_000)).await;
    append_text(&f, "recent").await;
    f.runtime.request_compact(f.session).await.unwrap();
    done(&f).await;
    let history = events(&f).await;
    assert_eq!(
        f.mock.requests.lock().unwrap().len(),
        2,
        "{:?}",
        history.last().unwrap().payload["reason"]
    );
    assert!(
        history
            .iter()
            .all(|e| e.kind != "request.snapshot" || e.payload["purpose"] == "context_summary")
    );
    let checkpoints: Vec<_> = history
        .iter()
        .filter(|e| e.kind == "context.checkpoint")
        .collect();
    assert_eq!(checkpoints.len(), if fail_second { 1 } else { 2 });
    let mut first = checkpoints[0].clone();
    assert!(first.payload["context_estimate_tokens"].as_u64().unwrap() > 64_000);
    // The intermediate checkpoint itself is replayable, but it could never
    // have been a valid main request, even with identical body and plan.
    first.kind = "request.snapshot".into();
    {
        let store = f.runtime.store.lock().unwrap();
        let error = crate::projection::project_snapshot(&|r| store.read_asset(r), &first, &history)
            .unwrap_err();
        assert_eq!(error.message, "invalid frozen context plan");
    }
    assert_eq!(
        f.runtime.replay(f.session).await.unwrap()["replayable"],
        true
    );
    reopen_fixture(&mut f).await;
    f.runtime.activate();
    if fail_second {
        assert!(
            history
                .iter()
                .any(|e| e.payload["action"] == "manual_compact_failed"
                    && e.payload["reason"] == "l2_summary_invalid_output")
        );
        f.runtime.request_compact(f.session).await.unwrap();
        done(&f).await;
    }
    submit(&f).await;
    f.runtime.resume(f.session, false).await.unwrap();
    done(&f).await;
    let requests = f.mock.requests.lock().unwrap().clone();
    let summaries = 2 + usize::from(fail_second);
    assert_eq!(requests.len(), summaries + 1);
    for request in &requests[..summaries] {
        assert!(!request.to_string().contains("outcome_unknown"));
    }
    let actual = requests[summaries]["messages"].to_string();
    assert!(actual.find("FIRST RANGE").unwrap() < actual.find("outcome_unknown").unwrap());
    assert!(actual.find("outcome_unknown").unwrap() < actual.find("SECOND RANGE").unwrap());
    assert!(actual.contains(&"c".repeat(80_000)));
    assert_eq!(
        f.runtime.replay(f.session).await.unwrap()["replayable"],
        true
    );
}

#[tokio::test]
async fn automatic_checkpoint_keeps_only_the_existing_tail_previews_after_restart() {
    // Exercise a large raw tail, a small raw tail, and a restored tail
    // whose estimate still exceeds the soft limit despite the 22K meter.
    for (size, extra) in [(50_000, 0), (10_000, 0), (50_000, 7000)] {
        let metered = || {
            let mut response = text("done");
            if extra > 0 {
                response.1["__mock_usage"] =
                    json!({"prompt_tokens":22_000,"completion_tokens":1,"total_tokens":22_001});
            }
            response
        };
        let mut f = fixture(
            vec![l2_reply("FIRST RANGE"), metered(), metered(), text("last")],
            RuntimeSettings {
                context_budget_tokens: Some(128_000),
                compaction: crate::compaction::CompactionSettings {
                    l1_min_result_bytes: 2048,
                    l1_preview_bytes: 2048,
                    l1_keep_recent_messages: 3,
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
        append_text(&f, &"old context ".repeat(11_000)).await;
        append_acknowledged_gap(&mut f).await;
        if extra > 0 {
            append_text(&f, &"detail ".repeat(extra)).await;
        }
        let content = json!({"status":"completed","effect":"read",
            "result":{"stdout":"x".repeat(size)},"artifacts":[]})
        .to_string();
        append_parallel_reads(&f, &content).await;

        // The last result is recent for the first request, then becomes
        // eligible. Replaying the exact tail avoids cropping it gratuitously.
        for step in 0..3 {
            if step == 1 {
                reopen_fixture(&mut f).await;
            }
            if step == 2 && size == 10_000 {
                // After a v3 child has taken over the previews, switching
                // below soft pressure must not expand the old result.
                let mut catalog = f.runtime.registry().catalog().clone();
                let mut provider = catalog.providers["legacy"].clone();
                provider.models.get_mut("default").unwrap().wire_model = "other".into();
                catalog.providers.insert("other".into(), provider);
                let registry =
                    ProviderRegistry::with_test_lookup(catalog, Arc::new(|_| Some("fake".into())))
                        .unwrap();
                f.runtime
                    .install_catalog(Arc::new(registry), CatalogSource::Config);
                f.runtime
                    .select_model(
                        f.session,
                        Uuid::new_v4(),
                        ModelSelection {
                            provider_id: "other".into(),
                            model_id: "default".into(),
                        },
                    )
                    .await
                    .unwrap();
            }
            submit(&f).await;
            if controls(&f).await.user_stopped {
                f.runtime.resume(f.session, false).await.unwrap();
            }
            done(&f).await;
        }
        assert_eq!(
            f.runtime.replay(f.session).await.unwrap()["replayable"],
            true
        );
        let history = events(&f).await;
        let first = history
            .iter()
            .find(|e| e.kind == "request.snapshot" && e.payload["purpose"] == "main")
            .unwrap();
        assert_eq!(first.payload["context_plan_summary"]["l1"]["transforms"], 1);
        let state = f.runtime.state_window(f.session).await.unwrap();
        let rows = state["usage"]["compaction"]["history"].as_array().unwrap();
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0]["l1_added"], 1);
        assert_eq!(rows[0]["l1_reused"], 0);
        assert_eq!(rows[0]["reused_steps"], 2);
        if extra > 0 {
            assert!(first.payload["context_estimate_tokens"].as_u64().unwrap() > 32_384);
        }
        let requests = f.mock.requests.lock().unwrap();
        assert_eq!(requests.len(), 4, "size={size}");
        if size == 10_000 {
            assert_eq!(requests[3]["model"], "other");
        }
        let mut previews = Vec::new();
        for (index, main) in requests[1..].iter().enumerate() {
            let messages = main["messages"].as_array().unwrap();
            assert!(messages[1].to_string().contains("FIRST RANGE"));
            let result = |id: &str| {
                messages.iter().find(|m| m["tool_call_id"] == id).unwrap()["content"]
                    .as_str()
                    .unwrap()
            };
            let preview = result("first-read");
            assert!(preview.starts_with(crate::compaction::TRUNCATION_PREFIX));
            previews.push(preview);
            assert!(
                result("second-read") == content,
                "size={size} index={index}"
            );
        }
        assert!(previews.windows(2).all(|pair| pair[0] == pair[1]));
    }
}

#[tokio::test]
async fn automatic_summary_previews_a_parallel_group_too_large_after_wire_escaping() {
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
    // Both results fit together in the canonical input and in the main
    // request. Embedding them as a JSON string in the summary exceeds 128K.
    let content = json!({"status":"completed","effect":"read",
        "result":{"stdout":"\"".repeat(30_000)},"artifacts":[]})
    .to_string();
    append_parallel_reads(&f, &content).await;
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
    let summaries: Vec<_> = requests
        .iter()
        .map(|r| r["messages"].to_string())
        .filter(|body| body.contains("Harness L2 summary input"))
        .collect();
    let pair = summaries
        .iter()
        .find(|body| body.contains("first-read"))
        .unwrap();
    assert!(pair.contains("second-read"));
    assert_eq!(pair.matches("Harness summary preview").count(), 2);
    for main in requests.iter().rev().take(2) {
        let view = main["messages"].to_string();
        assert!(!view.contains("second-read") && !view.contains("first-read"));
        assert!(view.contains("LATER RANGE"));
        assert!(
            view.contains("later text") || summaries.iter().any(|body| body.contains("later text"))
        );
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
        // Acknowledging the gap alone is insufficient. The first main request
        // still gets both complete results, even under pressure.
        assert!(!requests[0].to_string().contains("historical-call-"));
        let first = requests[1]["messages"].to_string();
        assert_eq!(first.matches("outcome_unknown").count(), 2);
        assert_eq!(first.matches("partial output ").count(), 1600);
        if prefix {
            let next = requests[2]["messages"].as_array().unwrap().last().unwrap()["content"]
                .as_str()
                .unwrap();
            assert!(next.contains("FIRST RANGE"));
            assert!(next.contains("historical-call-"));
            assert_eq!(next.matches(r#""outcome":"unknown""#).count(), 2);
        }
        for request in requests.iter().rev().take(2) {
            let messages = request["messages"].to_string();
            assert!(messages.contains("SECOND RANGE"));
            if prefix {
                assert!(!messages.contains("historical-call-"));
                assert!(!messages.contains("partial output "));
            } else {
                assert_eq!(messages.matches("outcome_unknown").count(), 2);
                assert_eq!(messages.matches("partial output ").count(), 1600);
                assert!(
                    messages.find("outcome_unknown").unwrap()
                        < messages.find("SECOND RANGE").unwrap()
                );
            }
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
    append_acknowledged_gap(&mut f).await;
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

#[tokio::test]
async fn automatic_checkpoint_anchor_carries_the_meter_until_the_first_child_response() {
    let f = checkpoint_with_low_meter(false).await;
    let session = f.session;
    for expected in [3, 5] {
        submit(&f).await;
        done(&f).await;
        assert_eq!(f.mock.requests.lock().unwrap().len(), expected);
    }
    let history = events(&f).await;
    let requests: Vec<_> = history
        .iter()
        .filter(|e| e.kind == "request.snapshot" && e.payload["purpose"] == "main")
        .collect();
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[0].payload["projection_version"], 4);
    assert_eq!(requests[1].payload["projection_version"], 2);
    assert_eq!(requests[2].payload["projection_version"], 4);
    for request in &requests[1..] {
        assert_eq!(
            request.payload[crate::projection::CHECKPOINT_FIELD],
            json!(requests[0].event_id)
        );
    }
    assert_eq!(f.runtime.replay(session).await.unwrap()["replayable"], true);
}

#[tokio::test]
async fn automatic_checkpoint_low_meter_does_not_relax_the_local_send_limit() {
    let f = checkpoint_with_low_meter(true).await;
    // Add ~93K to a tail measured at 22K but estimated above 36K.
    append_text(&f, &"x".repeat(335_000)).await;
    submit(&f).await;
    done(&f).await;
    assert!(controls(&f).await.budget_exhausted);
    let history = events(&f).await;
    check_blocked_input(&history, "script_heuristic");
}

async fn checkpoint_with_low_meter(invalid_summary: bool) -> Fixture {
    // 32K soft threshold. The first checkpoint's unmodified tail estimates
    // above 32K, but the provider measured only 22K. Its first child then
    // reports real pressure, so the next step should summarize the tail.
    let metered = |tokens: u64| {
        let mut reply = text("done");
        reply.1["__mock_usage"] =
            json!({"prompt_tokens":tokens,"completion_tokens":1,"total_tokens":tokens + 1});
        reply
    };
    let mut replies = vec![l2_reply("first interval"), metered(22_000)];
    if invalid_summary {
        replies.extend([text("invalid summary"), text("invalid retry")]);
    } else {
        replies.extend([
            metered(36_000),
            l2_reply("second interval"),
            text("finished"),
        ]);
    }
    let mut f = fixture(
        replies,
        RuntimeSettings {
            context_budget_tokens: Some(128_000),
            compaction: crate::compaction::CompactionSettings {
                l1_enabled: false,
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
    append_text(&f, &"first ".repeat(1800)).await;
    append_acknowledged_gap(&mut f).await;
    append_text(&f, &"later text ".repeat(12_000)).await;
    append_text(&f, "recent").await;
    append_text(&f, "newest").await;
    submit(&f).await;
    if controls(&f).await.user_stopped {
        f.runtime.resume(session, false).await.unwrap();
    }
    done(&f).await;
    assert_eq!(f.mock.requests.lock().unwrap().len(), 2);
    f
}

#[tokio::test]
async fn automatic_checkpoint_with_previews_responds_to_high_protocol_pressure() {
    for (tokens, delayed) in [(36_000, false), (36_000, true), (130_000, false)] {
        check_high_meter(tokens, delayed).await;
    }
}

async fn check_high_meter(tokens: u64, delayed: bool) {
    let blocked = tokens > 128_000;
    let mut replies = vec![l2_reply("first interval")];
    if delayed {
        replies.push(text("first"));
    }
    let mut high = text("measured");
    high.1["__mock_usage"] =
        json!({"prompt_tokens":tokens,"completion_tokens":1,"total_tokens":tokens + 1});
    replies.push(high);
    if blocked {
        replies.push(text("invalid summary"));
        replies.push(text("invalid retry"));
    } else {
        replies.extend([l2_reply("second interval"), text("done")]);
    }
    let mut f = fixture(
        replies,
        RuntimeSettings {
            context_budget_tokens: Some(128_000),
            compaction: crate::compaction::CompactionSettings {
                l1_keep_recent_messages: 2,
                l1_min_result_bytes: 2048,
                l1_preview_bytes: 2048,
                l1_max_transforms: 1,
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
    append_text(&f, &"old context ".repeat(11_000)).await;
    append_acknowledged_gap(&mut f).await;
    append_text(&f, &"detail ".repeat(8_000)).await;
    let content = json!({"status":"completed","effect":"read",
        "result":{"stdout":"x".repeat(10_000)},"artifacts":[]})
    .to_string();
    append_parallel_reads(&f, &content).await;
    for _ in 0..(2 + usize::from(delayed)) {
        submit(&f).await;
        if controls(&f).await.user_stopped {
            f.runtime.resume(f.session, false).await.unwrap();
        }
        done(&f).await;
    }
    assert_eq!(
        f.runtime.replay(f.session).await.unwrap()["replayable"],
        true
    );
    assert_eq!(controls(&f).await.budget_exhausted, blocked);
    let history = events(&f).await;
    let mains = history
        .iter()
        .filter(|e| e.kind == "request.snapshot" && e.payload["purpose"] == "main")
        .count();
    assert_eq!(mains, 1 + usize::from(delayed) + usize::from(!blocked));
    if blocked {
        check_blocked_input(&history, "protocol_calibrated");
    } else {
        let requests = f.mock.requests.lock().unwrap();
        assert_eq!(requests.len(), 4 + usize::from(delayed));
        assert!(
            requests
                .last()
                .unwrap()
                .to_string()
                .contains("second interval")
        );
    }
}

fn check_blocked_input(history: &[JournalEvent], source: &str) {
    let audit = history
        .iter()
        .find(|e| e.kind == "audit.note" && e.payload["action"] == "context_blocked")
        .expect("blocked main request");
    let detail = &audit.payload["detail"];
    assert!(
        detail["pressure_input_tokens"].as_u64().unwrap()
            > detail["input_limit_tokens"].as_u64().unwrap()
    );
    assert_eq!(detail["pressure_input_source"], source);
}
