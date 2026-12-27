use super::*;
use crate::compaction::TRUNCATION_PREFIX;

pub(super) async fn tool_history(standalone: bool, summary: (u16, Value)) -> Fixture {
    let list = |path: &str| json!({"path":path,"limit":128});
    let f = fixture(
        vec![
            calls(&[("old", "file.list", list("old"))]),
            text("first listing complete"),
            calls(&[
                ("left", "file.list", list("left")),
                ("right", "file.list", list("right")),
            ]),
            text("parallel listings complete"),
            summary,
            text("first followup"),
            text("second followup"),
            text("last followup"),
        ],
        RuntimeSettings {
            model_retry_limit: 0,
            context_budget_tokens: Some(256_000),
            compaction: crate::compaction::CompactionSettings {
                enabled: true,
                l1_enabled: true,
                l2_enabled: true,
                l1_min_result_bytes: 2048,
                l1_preview_bytes: 2048,
                l1_min_savings_bytes: 1024,
                // The last tool result and final assistant turn stay raw.
                // A queued operation has one more user message at this point.
                l1_keep_recent_messages: if standalone { 2 } else { 3 },
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .await;
    for (name, count) in [("old", 72), ("left", 72), ("right", 120)] {
        let dir = f.workspace.join(name);
        std::fs::create_dir(&dir).unwrap();
        for index in 0..count {
            std::fs::write(dir.join(format!("{index:04}-{}", "x".repeat(90))), b"").unwrap();
        }
    }
    for _ in 0..2 {
        submit(&f).await;
        done(&f).await;
    }
    if standalone {
        f.runtime.request_compact(f.session).await.unwrap();
    } else {
        f.runtime.queue_compact(f.session).await.unwrap();
        submit(&f).await;
    }
    done(&f).await;
    f
}

pub(super) fn results(request: &Value) -> Vec<&str> {
    request["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["role"] == "tool")
        .map(|m| m["content"].as_str().unwrap())
        .collect()
}

#[tokio::test]
async fn manual_l1_precedes_summary_and_preserves_only_uncovered_replacements_after_restart() {
    for (standalone, change_timeouts) in [(true, false), (false, false), (true, true)] {
        let mut f = tool_history(standalone, l2_reply("listing goal")).await;
        let history = events(&f).await;
        let anchor = history
            .iter()
            .find(|e| e.payload["manual_compact"] == true)
            .unwrap();
        let assets = journal_asset_map(&f).await;
        let plan = crate::compaction::decode_plan(
            &assets[anchor.payload["context_plan_asset"]["sha256"]
                .as_str()
                .unwrap()],
        )
        .unwrap();
        let covered = &plan.l2.as_ref().unwrap().covered.messages;
        let transforms = &plan.l1.transforms;
        assert_eq!(transforms.len(), 2);
        assert!(
            covered
                .iter()
                .any(|m| m.event_id == transforms[0].target_event_id)
        );
        assert!(
            !covered
                .iter()
                .any(|m| m.event_id == transforms[1].target_event_id)
        );
        let tail = std::str::from_utf8(&assets[&transforms[1].replacement_asset.sha256]).unwrap();
        if standalone {
            let usage = &f.runtime.state(f.session).await.unwrap()["usage"];
            assert!(usage["budget"]["compacted_input_tokens"].is_number());
            assert_eq!(usage["compaction"]["plan"]["l2"]["remaining_count"], 4);
        }

        reopen_fixture(&mut f).await;
        if change_timeouts {
            let mut catalog = f.runtime.registry().catalog().clone();
            let provider = catalog.providers.get_mut("legacy").unwrap();
            provider.connect_timeout_ms += 100;
            provider.idle_timeout_ms += 200;
            provider.total_timeout_ms += 300;
            let registry =
                ProviderRegistry::with_test_lookup(catalog, Arc::new(|_| Some("fake".into())))
                    .unwrap();
            f.runtime
                .install_catalog(Arc::new(registry), CatalogSource::Settings);
            let state = f.runtime.state_window(f.session).await.unwrap();
            assert!(state["usage"]["budget"]["compacted_input_tokens"].is_number());
        }
        for _ in 0..2 {
            submit(&f).await;
            done(&f).await;
        }
        if change_timeouts {
            let history = events(&f).await;
            let latest = history
                .iter()
                .rev()
                .find(|e| e.kind == "request.snapshot" && e.payload["purpose"] == "main")
                .unwrap();
            assert_eq!(
                latest.payload["provider_config"]["idle_timeout_ms"],
                anchor.payload["provider_config"]["idle_timeout_ms"]
                    .as_u64()
                    .unwrap()
                    + 200
            );
        }
        assert_eq!(
            f.runtime.replay(f.session).await.unwrap()["replayable"],
            true
        );
        let usage = &f.runtime.state(f.session).await.unwrap()["usage"];
        assert_eq!(usage["compaction"]["history_total"], 1);
        assert_eq!(usage["compaction"]["plan"]["projection_version"], 4);
        // Both previews helped generate the plan, but only the uncovered
        // one remains in the main view. Manual reuse adds no history row.
        let row = &usage["compaction"]["history"][0];
        assert_eq!(row["l1_transforms"], 2);
        assert_eq!(row["l1_added"], 1);
        assert_eq!(row["l1_reused"], 0);
        let requests = f.mock.requests.lock().unwrap();
        assert_eq!(requests.len(), if standalone { 7 } else { 8 });
        assert!(
            requests[4]["messages"]
                .to_string()
                .contains(TRUNCATION_PREFIX)
        );
        let original = results(&requests[3]);
        assert_eq!(original.len(), 3);
        for request in &requests[5..] {
            assert!(request["messages"].to_string().contains("listing goal"));
            // L2 must not split the parallel group. One tail result retains
            // its L1 preview, the other never acquires a new low-pressure cut.
            assert_eq!(results(request), vec![tail, original[2]]);
        }
    }
}

#[tokio::test]
async fn manual_checkpoint_keeps_a_later_expanded_preview_set_when_pressure_drops() {
    let f = tool_history(true, l2_reply("listing goal")).await;
    submit(&f).await;
    done(&f).await;
    let history = events(&f).await;
    let first = history
        .iter()
        .rev()
        .find(|e| e.kind == "request.snapshot")
        .unwrap();
    // Only one parallel result was eligible at the manual checkpoint.
    // Set soft pressure just below this actual view so the second result
    // also gets a preview without needing another summary.
    let estimate = first.payload["context_estimate_tokens"].as_u64().unwrap();
    let reserve = first.payload["provider_config"]["max_output_tokens"]
        .as_u64()
        .unwrap();
    let original = f.runtime.live_settings();
    let mut settings = original.clone();
    settings.compaction.soft_trigger_pct = Some(25);
    settings.context_budget_tokens = Some(((estimate - reserve - 256 - 500) * 4) as usize);
    f.runtime.install_runtime_settings(settings);
    submit(&f).await;
    done(&f).await;
    f.runtime.install_runtime_settings(original);
    submit(&f).await;
    done(&f).await;
    assert_eq!(
        f.runtime.replay(f.session).await.unwrap()["replayable"],
        true
    );
    {
        let requests = f.mock.requests.lock().unwrap();
        assert_eq!(requests.len(), 8);
        let count = |i: usize| {
            results(&requests[i])
                .iter()
                .filter(|s| s.contains(TRUNCATION_PREFIX))
                .count()
        };
        assert_eq!(count(5), 1);
        assert_eq!(count(6), 2);
        assert_eq!(count(7), 2);
    }
    let last_main = |history: Vec<JournalEvent>| {
        history
            .into_iter()
            .rev()
            .find(|e| e.kind == "request.snapshot" && e.payload["purpose"] == "main")
            .unwrap()
    };
    assert_ne!(last_main(events(&f).await).payload["manual_l1_reuse"], true);

    let mut settings = f.runtime.live_settings();
    settings.compaction.l1_max_transforms = 1;
    f.runtime.install_runtime_settings(settings);
    f.mock
        .replies
        .lock()
        .unwrap()
        .push_back(text("one preview"));
    submit(&f).await;
    done(&f).await;
    assert_eq!(last_main(events(&f).await).payload["manual_l1_reuse"], true);
    assert_eq!(
        f.runtime.replay(f.session).await.unwrap()["replayable"],
        true
    );
    let requests = f.mock.requests.lock().unwrap();
    assert_eq!(results(&requests[8]), results(&requests[5]));
}

#[tokio::test]
async fn next_manual_compaction_prefers_existing_l1_preview_over_new_larger_candidate() {
    let f = tool_history(true, l2_reply("first summary")).await;
    submit(&f).await;
    done(&f).await;
    let mut settings = f.runtime.live_settings();
    settings.compaction.l1_max_transforms = 1;
    f.runtime.install_runtime_settings(settings);
    f.mock
        .replies
        .lock()
        .unwrap()
        .push_front(l2_reply("next summary"));
    f.runtime.request_compact(f.session).await.unwrap();
    done(&f).await;
    let history = events(&f).await;
    let assets = journal_asset_map(&f).await;
    let plans: Vec<_> = history
        .iter()
        .filter(|event| event.kind == crate::projection::CHECKPOINT_KIND)
        .map(|event| {
            let sha = event.payload["context_plan_asset"]["sha256"]
                .as_str()
                .unwrap();
            crate::compaction::decode_plan(&assets[sha]).unwrap()
        })
        .collect();
    assert_eq!(plans.len(), 2);
    assert_eq!(plans[1].l1.transforms.len(), 1);
    let previous = &plans[0].l1.transforms[1];
    let kept = &plans[1].l1.transforms[0];
    assert_eq!(kept.target_event_id, previous.target_event_id);
    assert_eq!(
        kept.replacement_asset.sha256,
        previous.replacement_asset.sha256
    );
    assert_eq!(
        f.runtime.replay(f.session).await.unwrap()["replayable"],
        true
    );
}

#[tokio::test]
async fn manual_l1_does_not_commit_partial_edits_when_summary_fails_and_raw_fits() {
    for standalone in [true, false] {
        let f = tool_history(standalone, text("invalid summary")).await;
        if standalone {
            submit(&f).await;
            done(&f).await;
        }
        assert!(!controls(&f).await.budget_exhausted);
        let history = events(&f).await;
        assert!(!history.iter().any(|e| e.payload["manual_compact"] == true));
        assert!(
            history
                .iter()
                .any(|e| e.payload["action"] == "manual_compact_failed")
        );
        let requests = f.mock.requests.lock().unwrap();
        assert_eq!(requests.len(), 6);
        assert_eq!(results(&requests[5]), results(&requests[3]));
    }
}
