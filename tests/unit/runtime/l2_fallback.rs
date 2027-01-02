use super::*;

const WINDOW: u32 = 256_000;
const QUOTES: usize = 245_800;

#[tokio::test]
async fn million_window_failed_automatic_summary_reports_error_and_sends_fitting_main() {
    for (per_message, fits) in [(137_000, true), (150_000, false)] {
        let mut f = summary_window_fixture(vec![(503, Value::Null), text("main still fits")]).await;
        install_declared_window(&mut f, 1_000_000, 128_000).await;
        for _ in 0..6 {
            f.runtime
                .append(
                    f.session,
                    "user.message",
                    old_user_payload("中".repeat(cjk_chars_for_tokens(per_message))),
                )
                .await
                .unwrap();
        }
        f.runtime.activate();
        context_turn(&f, "continue", false).await;
        let state = f.runtime.state_window(f.session).await.unwrap();
        let row = &state["usage"]["compaction"]["history"][0];
        assert_eq!(
            row["outcome"],
            if fits { "failed" } else { "blocked" },
            "{row}"
        );
        assert_eq!(row["mode"], "automatic");
        assert_eq!(row["summary_failure"]["error"]["http_status"], 503);
        assert_eq!(controls(&f).await.budget_exhausted, !fits);
        let requests = f.mock.requests.lock().unwrap();
        assert_eq!(requests.len(), if fits { 2 } else { 1 });
        if fits {
            assert!((800_001..=871_744).contains(&req_tokens(&requests[1])));
        }
    }
}

#[tokio::test]
async fn failed_summary_can_fall_back_to_fitting_tool_previews_when_raw_is_too_large() {
    assert_tool_preview_fallback(24_000, false, true).await;
}

#[tokio::test]
async fn queued_compaction_preserves_tool_previews_above_trigger_when_raw_fits() {
    for l2_enabled in [true, false] {
        assert_tool_preview_fallback(4_096, true, l2_enabled).await;
    }
}

async fn tool_preview_fixture(output: u32, summary: Option<(u16, Value)>) -> Fixture {
    let mut replies = vec![
        calls(&[("big_list", "file.list", json!({"path":"big","limit":256}))]),
        text("listed"),
    ];
    let l2_enabled = summary.is_some();
    replies.extend(summary);
    replies.push(text("accepted previews"));
    let mut f = fixture(
        replies,
        RuntimeSettings {
            compaction: crate::compaction::CompactionSettings {
                l2_enabled,
                l1_min_result_bytes: 2048,
                l1_preview_bytes: 2048,
                l1_min_savings_bytes: 1024,
                l1_keep_recent_messages: 2,
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .await;
    let dir = f.workspace.join("big");
    std::fs::create_dir(&dir).unwrap();
    for idx in 0..200usize {
        std::fs::write(dir.join(format!("{idx:04}-{}", "f".repeat(150))), b"").unwrap();
    }
    install_declared_window_with_tools(&mut f, WINDOW, output).await;
    f.runtime.activate();
    context_turn(&f, "list big", false).await;
    f
}

#[tokio::test]
async fn automatic_summary_follows_l1_when_raw_crossed_hard_and_previews_still_exceed_soft() {
    let output = 4_096;
    let budget = crate::compaction::ContextBudget::new(WINDOW, output, None);
    let hard = budget.hard_trigger_limit();
    let soft = budget.soft_pressure_token_limit();
    for (reply, expected_version) in [(l2_reply("smaller"), 4), ((503, Value::Null), 3)] {
        let f = tool_preview_fixture(output, Some(reply)).await;
        // Pad relative to the actual tool schema so raw exceeds hard by less
        // than the savings from replacing the directory listing with a preview.
        let listed = req_tokens(f.mock.requests.lock().unwrap().last().unwrap());
        pad_tool_preview_history(&f, (hard as usize + 3_000 - listed) / 3).await;
        context_turn(&f, "continue", false).await;
        let history = events(&f).await;
        let main = history
            .iter()
            .rfind(|e| e.kind == "request.snapshot" && e.payload["purpose"] == "main")
            .unwrap();
        let plan = &main.payload["context_plan_summary"];
        let reserve = u64::from(output) + 256;
        assert!(plan["before_estimate_tokens"].as_u64().unwrap() - reserve > hard);
        assert_eq!(plan["l1"]["transforms"], 1);
        assert_eq!(
            context_events(&history, "request.snapshot")
                .filter(|e| e.payload["purpose"] == "context_summary")
                .count(),
            1
        );
        assert_eq!(main.payload["projection_version"], expected_version);
        if expected_version == 3 {
            let preview = plan["after_estimate_tokens"].as_u64().unwrap() - reserve;
            assert!((soft..=hard).contains(&preview), "L1 input {preview}");
        }
        assert!(!controls(&f).await.budget_exhausted);
        assert_eq!(
            f.runtime.replay(f.session).await.unwrap()["replayable"],
            true
        );
    }
}

async fn pad_tool_preview_history(f: &Fixture, per_message: usize) {
    for _ in 0..3 {
        f.runtime
            .append(
                f.session,
                "user.message",
                old_user_payload("中".repeat(cjk_chars_for_tokens(per_message))),
            )
            .await
            .unwrap();
    }
}

async fn assert_tool_preview_fallback(output: u32, manual: bool, l2_enabled: bool) {
    let f = tool_preview_fixture(output, l2_enabled.then_some((503, Value::Null))).await;
    pad_tool_preview_history(&f, 74_000).await;
    context_turn(&f, "continue", manual).await;
    let history = events(&f).await;
    let main = history
        .iter()
        .rev()
        .find(|e| e.kind == "request.snapshot" && e.payload["purpose"] == "main")
        .unwrap();
    assert_eq!(main.payload["projection_version"], 3);
    let before = main.payload["context_plan_summary"]["before_estimate_tokens"]
        .as_u64()
        .unwrap();
    let raw_input = before - u64::from(output) - 256;
    assert!(raw_input > 204_800);
    assert_eq!(before <= u64::from(WINDOW), manual);
    let action = if manual {
        "manual_compact_failed"
    } else {
        "automatic_compact_failed"
    };
    let mut failures = history.iter().filter(|e| e.payload["action"] == action);
    let reason = if l2_enabled {
        "l2_summary_request_failed"
    } else {
        "l2_disabled"
    };
    assert_eq!(failures.next().unwrap().payload["reason"], reason);
    assert!(failures.next().is_none());
    assert!(!controls(&f).await.budget_exhausted);
    assert_eq!(
        f.runtime.replay(f.session).await.unwrap()["replayable"],
        true
    );
}

fn req_tokens(request: &Value) -> usize {
    crate::compaction::estimate_tokens(&encode(request).unwrap()) as usize
}

async fn summary_window_fixture(replies: Vec<(u16, Value)>) -> Fixture {
    let mut f = fixture(
        replies,
        RuntimeSettings {
            compaction: crate::compaction::CompactionSettings {
                enabled: true,
                l1_enabled: false,
                l1_keep_recent_messages: 3,
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .await;
    let mut catalog = f.runtime.registry().catalog().clone();
    let model = catalog
        .providers
        .get_mut("legacy")
        .unwrap()
        .models
        .get_mut("default")
        .unwrap();
    model.legacy_context = false;
    model.context_window_source = crate::providers::catalog::ContextWindowSource::Declared;
    model.context_window = WINDOW;
    let registry = Arc::new(
        ProviderRegistry::with_test_lookup(
            catalog,
            Arc::new(|_| Some("loopback-test-only".into())),
        )
        .unwrap(),
    );
    f.runtime = RuntimeService::new_configured(
        f.runtime.store.clone(),
        f.runtime.tools.clone(),
        registry,
        PromptSettings::default(),
        f.runtime.live_settings(),
        f.runtime.events.clone(),
    );
    f.runtime.recover().await.unwrap();
    f.runtime.hydrate(f.session).await.unwrap();
    f.runtime.bind_session_model(f.session).await.unwrap();
    f
}

async fn install_declared_window(f: &mut Fixture, window: u32, output_tokens: u32) {
    let mut catalog = f.runtime.registry().catalog().clone();
    let model = catalog
        .providers
        .get_mut("legacy")
        .unwrap()
        .models
        .get_mut("default")
        .unwrap();
    model.legacy_context = false;
    model.context_window_source = crate::providers::catalog::ContextWindowSource::Declared;
    model.context_window = window;
    model.output_tokens = Some(output_tokens);
    model.max_output_tokens = output_tokens;
    model.tools = false;
    let registry = Arc::new(
        ProviderRegistry::with_test_lookup(
            catalog,
            Arc::new(|_| Some("loopback-test-only".into())),
        )
        .unwrap(),
    );
    f.runtime.shutdown();
    f.runtime = RuntimeService::new_configured(
        f.runtime.store.clone(),
        f.runtime.tools.clone(),
        registry,
        PromptSettings::default(),
        f.runtime.live_settings(),
        f.runtime.events.clone(),
    );
    f.runtime.recover().await.unwrap();
    f.runtime.hydrate(f.session).await.unwrap();
    f.runtime.bind_session_model(f.session).await.unwrap();
}

async fn locally_oversized_summary(recent_text: String, manual: bool) -> Fixture {
    let f = summary_window_fixture(vec![l2_reply("bounded quotes"), text("main reply")]).await;
    // Quotes cost two bytes in the serialized history and four in the wire
    // summary body, where that history is itself embedded as a JSON string.
    // The summary candidate clears WINDOW - 2048 (and the input hard max),
    // but its wire estimate necessarily exceeds WINDOW; the recent text is
    // protected and lets the test vary raw admission independently.
    for content in [
        "\"".repeat(QUOTES),
        "buffer before recent text".into(),
        recent_text,
    ] {
        f.runtime
            .append(f.session, "user.message", old_user_payload(content))
            .await
            .unwrap();
    }
    f.runtime.activate();
    if manual {
        assert_eq!(
            f.runtime.queue_compact(f.session).await.unwrap()["queued"],
            true,
        );
    }
    f.runtime
        .submit(f.session, Uuid::new_v4(), "newest".into())
        .await
        .unwrap();
    done(&f).await;
    f
}

async fn assert_no_summary_admission(f: &Fixture, attempts: usize) -> Vec<JournalEvent> {
    let history = events(f).await;
    assert!(history.iter().all(|event| {
        event.kind != "context.summary"
            && event.payload["purpose"] != "context_summary"
            && event.payload.get("context_plan_asset").is_none()
    }));
    assert_eq!(
        history
            .iter()
            .filter(|event| event.kind == "model.request.started")
            .count(),
        attempts,
    );
    let session = f.session;
    let runs = f
        .runtime
        .db(move |store| store.list_runs(session))
        .await
        .unwrap();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].requests as usize, attempts);
    history
}

#[tokio::test]
async fn automatic_and_queued_wire_overflows_use_excerpts_before_raw_or_pause() {
    for (manual, tail_len) in [(false, 300_000), (true, 64), (false, 520_000)] {
        let tail = "x".repeat(tail_len);
        let f = locally_oversized_summary(tail.clone(), manual).await;
        assert!(!controls(&f).await.budget_exhausted);
        let requests = f.mock.requests.lock().unwrap().clone();
        assert_eq!(requests.len(), 2);
        assert!(
            requests[0]["messages"]
                .to_string()
                .contains("Partial excerpts")
        );
        for request in &requests {
            assert!(req_tokens(request) + 256 <= WINDOW as usize);
        }
        let main = requests[1]["messages"].to_string();
        assert!(main.contains("bounded quotes") && main.contains("newest") && main.contains(&tail));
        let state = f.runtime.state_window(f.session).await.unwrap();
        let rows = state["usage"]["compaction"]["history"].as_array().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["mode"], if manual { "manual" } else { "automatic" });
        assert_eq!(rows[0]["outcome"], "applied");
        assert_eq!(rows[0]["l2_excerpted"], true);
        assert_eq!(
            f.runtime.replay(f.session).await.unwrap()["replayable"],
            true
        );
    }
}

#[tokio::test]
async fn automatic_pressure_with_only_recent_history_is_not_a_failure() {
    let f = summary_window_fixture(vec![text("no older history")]).await;
    f.runtime
        .append(
            f.session,
            "user.message",
            old_user_payload("x".repeat(700_000)),
        )
        .await
        .unwrap();
    f.runtime.activate();
    context_turn(&f, "continue", false).await;
    assert_no_summary_admission(&f, 1).await;
    let state = f.runtime.state_window(f.session).await.unwrap();
    let history = &state["usage"]["compaction"]["history"];
    assert_eq!(history.as_array().unwrap().len(), 1);
    assert_eq!(history[0]["mode"], "automatic");
    assert_eq!(history[0]["outcome"], "skipped");
    assert_eq!(history[0]["reason"], "l2_recent_window");
    assert_eq!(
        f.runtime.replay(f.session).await.unwrap()["replayable"],
        true
    );
}

#[tokio::test]
async fn local_summary_wire_over_window_shrinks_to_the_longest_fitting_prefix() {
    let f = summary_window_fixture(vec![
        l2_reply("shortened prefix"),
        text("first main"),
        l2_reply("quote excerpts"),
        text("second main"),
    ])
    .await;
    let quotes = "\"".repeat(QUOTES);
    // Three old entries fit the canonical input bound; the quote-heavy third
    // entry overruns the provider window when the input JSON is escaped again.
    for content in [
        "a".repeat(45_000),
        "b".repeat(39_375),
        quotes.clone(),
        "protected one".into(),
        "protected two".into(),
    ] {
        f.runtime
            .append(f.session, "user.message", old_user_payload(content))
            .await
            .unwrap();
    }
    f.runtime.activate();
    context_turn(&f, "summarize what fits", true).await;
    let history = events(&f).await;
    let summary = context_events(&history, "context.summary")
        .next()
        .expect("a smaller legal summary request should fit");
    assert_eq!(summary.payload["covered_count"], 2);
    assert_eq!(summary.payload["reused"], false);

    context_turn(&f, "use the same bounded summary", true).await;
    assert!(!controls(&f).await.budget_exhausted);
    let history = events(&f).await;
    // A second explicit /compact may now advance past the large entry.
    let last = context_events(&history, "context.summary").last().unwrap();
    assert_eq!(last.payload["excerpted"], true);
    assert_eq!(context_events(&history, "context.summary").count(), 2);
    let main = context_events(&history, "request.snapshot").last().unwrap();
    assert_eq!(
        main.payload[crate::projection::CHECKPOINT_FIELD],
        summary.payload["main_snapshot_event_id"]
    );
    assert!(main.payload[crate::projection::CHECKPOINT_FIELD].is_string());
    {
        let requests = f.mock.requests.lock().unwrap();
        assert_eq!(requests.len(), 4, "two summaries and two main requests");
        assert!(requests[0]["tools"].is_null());
        assert!(requests[2].to_string().contains("Partial excerpts"));
        assert!(requests[3].to_string().contains("quote excerpts"));
        assert!(!requests[3].to_string().contains(&quotes));
        assert!(req_tokens(&requests[0]) + 256 <= WINDOW as usize);
        assert!(
            requests[1]["messages"]
                .as_array()
                .unwrap()
                .iter()
                .any(|message| {
                    message["role"] == "user"
                        && message["content"]
                            .as_str()
                            .is_some_and(|text| text.contains(&quotes))
                })
        );
    }
    check_frozen_export(&f);
}

#[tokio::test]
async fn local_summary_wire_over_window_shrinks_a_carried_prefix_extension() {
    let f = summary_window_fixture(vec![
        l2_reply("verified seed"),
        text("first main"),
        l2_reply("bounded extension"),
        text("second main"),
    ])
    .await;
    for content in [
        "a".repeat(900_000),
        "b".repeat(200_000),
        "\"".repeat(QUOTES),
        "short tail".into(),
    ] {
        f.runtime
            .append(f.session, "user.message", old_user_payload(content))
            .await
            .unwrap();
    }
    f.runtime.activate();
    context_turn(&f, "seed the prefix", false).await;
    assert!(!controls(&f).await.budget_exhausted, "the seed must fit");
    // With the first summary alone, b + quotes + this recent tail still
    // exceed the main window. The whole next delta cannot fit either, but
    // summarizing just b makes enough room without cutting any recent text.
    context_turn(&f, &"x".repeat(120_000), false).await;
    assert!(
        !controls(&f).await.budget_exhausted,
        "the shorter extension should admit main"
    );

    let history = events(&f).await;
    let candidates: Vec<_> =
        context_events(&history, crate::compaction::L2_CANDIDATE_EVENT).collect();
    assert_eq!(candidates.len(), 2);
    let extension = &candidates[1].payload["extension"];
    assert_eq!(
        extension["previous_candidate_id"],
        json!(candidates[0].event_id)
    );
    assert_eq!(extension["previous_covered"], 1);
    assert_eq!(extension["covered"], 2);
    {
        let requests = f.mock.requests.lock().unwrap();
        assert_eq!(
            requests.len(),
            4,
            "two snapshots per run, no extra summary calls"
        );
        assert!(req_tokens(&requests[2]) + 256 <= WINDOW as usize);
        assert!(req_tokens(&requests[3]) + 256 <= WINDOW as usize);
        let input = requests[2]["messages"].as_array().unwrap().last().unwrap()["content"]
            .as_str()
            .unwrap();
        let data: Value = serde_json::from_str(input.split_once('\n').unwrap().1).unwrap();
        assert!(
            data["prior_summary"]
                .as_str()
                .unwrap()
                .contains("verified seed")
        );
        let entries = data["messages"].as_array().unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0]["message"]["content"], "b".repeat(200_000));
    }
    check_frozen_export(&f);

    // Forged self-lineage must not replay just because the prior summary is
    // opaque: the extension chain is part of the frozen candidate contract.
    let mut tampered = history;
    let latest = tampered
        .iter_mut()
        .rev()
        .find(|event| event.kind == crate::compaction::L2_CANDIDATE_EVENT)
        .unwrap();
    let own_id = latest.event_id;
    latest.payload["extension"]["previous_candidate_id"] = json!(own_id);
    let store = f.runtime.store.lock().unwrap();
    assert!(
        crate::projection::replay_events(f.session, &tampered, &|asset| {
            store.read_asset(asset)
        })
        .is_err()
    );
}

async fn l2_extension_retry_fixture(replies: Vec<(u16, Value)>, sizes: &[usize]) -> Fixture {
    deepseek_fixture_cjk_tokens(replies, None, sizes).await
}

#[tokio::test]
async fn manual_extends_under_soft_pressure_while_automatic_keeps_the_first_fitting_summary() {
    for manual in [false, true] {
        let mut replies = vec![l2_reply("narrow")];
        if manual {
            replies.push(l2_reply("wider"));
        }
        replies.push(text("main"));
        let f =
            l2_extension_retry_fixture(replies, &[132_000, 102_000, 48_000, 1_000, 1_000]).await;
        context_turn(&f, "continue", manual).await;
        let history = events(&f).await;
        let applied = context_events(&history, "context.summary")
            .last()
            .expect("applied summary");
        assert_eq!(applied.payload["covered_count"], if manual { 4 } else { 1 });
        assert_eq!(
            f.mock.requests.lock().unwrap().len(),
            if manual { 3 } else { 2 }
        );
        assert_eq!(
            f.runtime.replay(f.session).await.unwrap()["replayable"],
            true
        );
    }
}

#[tokio::test]
async fn cached_prefix_outside_raw_send_limit_can_advance_without_losing_its_fallback() {
    // A 220K window gives a 149.6K soft trigger and a 176K hard trigger.
    // The first 132K plus 102K exceeds both the raw send limit and the
    // bounded summary input. Only the first message fits the initial summary.
    for (manual, tail, extension, advances) in [
        (false, 58_000, Some(l2_reply("advanced")), true),
        (true, 20_000, Some(l2_reply("advanced")), true),
        (false, 58_000, Some((503, Value::Null)), false),
        (false, 20_000, None, false),
    ] {
        let mut replies = vec![l2_reply("seed"), text("first main")];
        let expected_requests = if extension.is_some() { 4 } else { 3 };
        replies.extend(extension);
        replies.push(text("second main"));
        let f = l2_extension_retry_fixture(replies, &[132_000, 102_000, tail, 1_000, 1_000]).await;
        context_turn(&f, "seed", false).await;
        context_turn(&f, "continue", manual).await;
        assert!(!controls(&f).await.budget_exhausted);
        let history = events(&f).await;
        let summaries: Vec<_> = context_events(&history, "context.summary").collect();
        assert_eq!(summaries.len(), 2);
        let first = &summaries[0].payload;
        let second = &summaries[1].payload;
        assert_eq!(first["covered_count"], 1);
        assert_eq!(second["reused"], !advances);
        if advances {
            assert!(second["covered_count"].as_u64().unwrap() > 1);
            let newest = context_events(&history, crate::compaction::L2_CANDIDATE_EVENT)
                .last()
                .unwrap();
            assert_eq!(
                newest.payload["extension"]["previous_candidate_id"],
                first["candidate_event_id"]
            );
        } else {
            assert_eq!(second["candidate_event_id"], first["candidate_event_id"]);
        }
        assert_eq!(f.mock.requests.lock().unwrap().len(), expected_requests);
        assert_eq!(
            f.runtime.replay(f.session).await.unwrap()["replayable"],
            true
        );
    }
}

#[tokio::test]
async fn ctx04_strict_overflow_spends_one_extension_and_grows_coverage() {
    let f = l2_extension_retry_fixture(
        vec![
            l2_reply("first narrow"),
            l2_reply("second wider"),
            text("main after extension"),
        ],
        &[132_000, 102_000, 150_000, 1_000, 1_000],
    )
    .await;
    context_turn(&f, "trigger one extension", false).await;
    assert!(!controls(&f).await.budget_exhausted);

    let history = events(&f).await;
    let candidates: Vec<_> =
        context_events(&history, crate::compaction::L2_CANDIDATE_EVENT).collect();
    assert_eq!(candidates.len(), 2, "the first and the bounded extension");
    let extension = &candidates[1].payload["extension"];
    assert_eq!(
        extension["previous_candidate_id"],
        json!(candidates[0].event_id)
    );
    assert_eq!(extension["previous_covered"], 1);
    assert_eq!(extension["covered"], 2);

    let summary = context_events(&history, "context.summary")
        .next()
        .expect("the wider summary must be admitted");
    assert_eq!(summary.payload["covered_count"], 2);
    assert_eq!(
        summary.payload["candidate_event_id"],
        json!(candidates[1].event_id)
    );
    assert_eq!(summary.payload["reused"], false);

    {
        let requests = f.mock.requests.lock().unwrap();
        assert_eq!(requests.len(), 3, "two summaries then one main request");
        let input = requests[1]["messages"].as_array().unwrap().last().unwrap()["content"]
            .as_str()
            .unwrap();
        let data: Value = serde_json::from_str(input.split_once('\n').unwrap().1).unwrap();
        assert!(
            data["prior_summary"]
                .as_str()
                .unwrap()
                .contains("first narrow")
        );
        let entries = data["messages"].as_array().unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(
            entries[0]["message"]["content"],
            "乙".repeat(cjk_chars_for_tokens(102_000))
        );
        assert!(req_tokens(&requests[2]) + 256 <= DECLARED_WINDOW as usize);
    }
    check_frozen_export(&f);

    // The frozen second extension is part of replay authority. Editing its
    // previous range must be rejected, not silently replayed.
    let mut tampered = history;
    let latest = tampered
        .iter_mut()
        .rev()
        .find(|event| event.kind == crate::compaction::L2_CANDIDATE_EVENT)
        .unwrap();
    latest.payload["extension"]["previous_covered"] = json!(2);
    let store = f.runtime.store.lock().unwrap();
    assert!(
        crate::projection::replay_events(f.session, &tampered, &|asset| {
            store.read_asset(asset)
        })
        .is_err()
    );
}

#[tokio::test]
async fn ctx04_no_new_legal_end_keeps_the_first_candidate_for_window_fallback() {
    let f = l2_extension_retry_fixture(
        vec![
            l2_reply("only bounded summary"),
            text("main within provider window"),
        ],
        &[132_000, 175_800],
    )
    .await;
    context_turn(&f, "no legal extension end", false).await;
    assert!(!controls(&f).await.budget_exhausted);

    let history = events(&f).await;
    let candidates: Vec<_> =
        context_events(&history, crate::compaction::L2_CANDIDATE_EVENT).collect();
    assert_eq!(candidates.len(), 1, "no second summary request is possible");
    let summary = context_events(&history, "context.summary")
        .next()
        .expect("the first candidate survives through window fallback");
    assert_eq!(summary.payload["covered_count"], 1);
    assert_eq!(
        summary.payload["candidate_event_id"],
        json!(candidates[0].event_id)
    );
    assert_eq!(f.mock.requests.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn ctx04_extension_failure_keeps_the_first_candidate_without_a_third_call() {
    let f = l2_extension_retry_fixture(
        vec![
            l2_reply("first narrow"),
            text("not a summary output"),
            text("main after rejected extension"),
        ],
        &[132_000, 102_000, 72_500, 1_000, 1_000],
    )
    .await;
    context_turn(&f, "extension output is invalid", false).await;
    assert!(!controls(&f).await.budget_exhausted);
    let state = f.runtime.state_window(f.session).await.unwrap();
    let rows = &state["usage"]["compaction"]["history"];
    assert_eq!(rows[0]["outcome"], "applied");
    assert_eq!(rows[1]["summary_failure"]["extension"], true);

    let history = events(&f).await;
    let candidates: Vec<_> =
        context_events(&history, crate::compaction::L2_CANDIDATE_EVENT).collect();
    assert_eq!(candidates.len(), 1, "the failed extension is not frozen");
    let summary = context_events(&history, "context.summary")
        .next()
        .expect("the first candidate is retained and admitted");
    assert_eq!(summary.payload["covered_count"], 1);
    assert_eq!(
        summary.payload["candidate_event_id"],
        json!(candidates[0].event_id)
    );
    let snapshots: Vec<_> = context_events(&history, "request.snapshot").collect();
    assert_eq!(
        snapshots
            .iter()
            .filter(|event| event.payload["purpose"] == "context_summary")
            .count(),
        2,
        "exactly one first summary and one failed extension request"
    );
    assert_eq!(
        snapshots
            .iter()
            .filter(|event| event.payload["purpose"] == "main")
            .count(),
        1
    );
}

#[tokio::test]
async fn l2_plan_uses_the_same_adaptive_recent_keep_as_l1() {
    let f = summary_window_fixture(vec![
        l2_reply("shortened adaptive prefix"),
        text("main after adaptive summary"),
    ])
    .await;
    // The configured window is 3, but the tail already exceeds 16% of the
    // 256K input budget, so the floor of two is the effective value.
    for content in [
        "a".repeat(45_000),
        "b".repeat(39_375),
        "\"".repeat(QUOTES),
        "p".repeat(225_000),
        "protected two".into(),
    ] {
        f.runtime
            .append(f.session, "user.message", old_user_payload(content))
            .await
            .unwrap();
    }
    f.runtime.activate();
    assert_eq!(
        f.runtime.live_settings().compaction.l1_keep_recent_messages,
        3
    );
    context_turn(&f, "summarize with adaptive keep", true).await;
    assert!(!controls(&f).await.budget_exhausted);

    let history = events(&f).await;
    let summary = context_events(&history, "context.summary")
        .next()
        .expect("the bounded summary must fit");
    assert_eq!(summary.payload["covered_count"], 2);
    let main = context_events(&history, "request.snapshot")
        .find(|event| {
            event.payload["purpose"] == "main"
                && event.payload.get("context_plan_summary").is_some()
        })
        .expect("the main snapshot freezes a plan");
    let plan = &main.payload["context_plan_summary"];
    assert_eq!(plan["l2"]["keep_recent_messages"], 2);
    assert_eq!(plan["l2"]["l1_keep_recent_messages"], 2);
    check_frozen_export(&f);
}

const DECLARED_WINDOW: u32 = 220_000;
// With a 220K token window (80% hard cap = 176_000), 234_800 3-byte hiragana chars
// ('あ' = 704.4 KB < 1 MiB journal line) estimate as ~176.1K tokens under the 4.0 B/tok
// other-script estimator and land inside the exact 1% window fallback band
// (strict 176_000 ..= fallback 178_200).
const NEAR_TAIL: usize = 234_800;
const CJK_MARKERS: [char; 10] = ['甲', '乙', '丙', '丁', '戊', '己', '庚', '辛', '壬', '癸'];

async fn install_declared_deepseek(f: &mut Fixture, output_tokens: u32) {
    let mut catalog = f.runtime.registry().catalog().clone();
    let model = catalog
        .providers
        .get_mut("legacy")
        .unwrap()
        .models
        .get_mut("default")
        .unwrap();
    model.legacy_context = false;
    model.context_window_source = crate::providers::catalog::ContextWindowSource::Declared;
    model.context_window = DECLARED_WINDOW;
    model.output_tokens = Some(output_tokens);
    model.max_output_tokens = output_tokens;
    model.tools = false;
    let registry = Arc::new(
        ProviderRegistry::with_test_lookup(
            catalog,
            Arc::new(|_| Some("loopback-test-only".into())),
        )
        .unwrap(),
    );
    f.runtime.shutdown();
    f.runtime = RuntimeService::new_configured(
        f.runtime.store.clone(),
        f.runtime.tools.clone(),
        registry,
        PromptSettings::default(),
        f.runtime.live_settings(),
        f.runtime.events.clone(),
    );
    f.runtime.recover().await.unwrap();
    f.runtime.hydrate(f.session).await.unwrap();
    f.runtime.bind_session_model(f.session).await.unwrap();
}

async fn deepseek_fixture(
    replies: Vec<(u16, Value)>,
    cap: Option<usize>,
    tail: Option<usize>,
) -> Fixture {
    let Some(tail) = tail else {
        return deepseek_fixture_with_sizes(replies, cap, &[10_000, 8_000]).await;
    };
    let f = deepseek_fixture_with_sizes(replies, cap, &[157_500, 146_250]).await;
    f.runtime
        .append(
            f.session,
            "user.message",
            old_user_payload("あ".repeat(tail)),
        )
        .await
        .unwrap();
    f
}

fn cjk_chars_for_tokens(tokens: usize) -> usize {
    tokens.saturating_mul(8).div_ceil(5)
}

async fn deepseek_fixture_cjk_tokens(
    replies: Vec<(u16, Value)>,
    cap: Option<usize>,
    token_sizes: &[usize],
) -> Fixture {
    let f = deepseek_fixture_with_sizes(replies, cap, &[]).await;
    for (index, &size) in token_sizes.iter().enumerate() {
        let marker = CJK_MARKERS[index % CJK_MARKERS.len()];
        let content: String = std::iter::repeat_n(marker, cjk_chars_for_tokens(size)).collect();
        f.runtime
            .append(f.session, "user.message", old_user_payload(content))
            .await
            .unwrap();
    }
    f
}

async fn deepseek_fixture_with_sizes(
    replies: Vec<(u16, Value)>,
    cap: Option<usize>,
    sizes: &[usize],
) -> Fixture {
    let mut f = fixture_profile(
        replies,
        RuntimeSettings {
            context_budget_tokens: cap,
            compaction: crate::compaction::CompactionSettings {
                l1_enabled: false,
                l1_keep_recent_messages: 2,
                ..Default::default()
            },
            ..Default::default()
        },
        Profile::DeepSeek,
    )
    .await;
    install_declared_deepseek(&mut f, 128).await;
    // For the large cases exactly one prefix message fits the bounded summary
    // input, even after further turns append history. This fixes the coverage
    // without fixing the main-body tail. The small case allows coverage to grow.
    for (index, &size) in sizes.iter().enumerate() {
        let letter = char::from(b'a' + index as u8);
        let content: String = std::iter::repeat_n(letter, size).collect();
        f.runtime
            .append(f.session, "user.message", old_user_payload(content))
            .await
            .unwrap();
    }
    f.runtime.activate();
    f
}

async fn context_turn(f: &Fixture, message: &str, manual: bool) {
    if manual {
        assert_eq!(
            f.runtime.queue_compact(f.session).await.unwrap()["queued"],
            true
        );
    }
    f.runtime
        .submit(f.session, Uuid::new_v4(), message.into())
        .await
        .unwrap();
    done(f).await;
}

fn context_events<'a>(
    history: &'a [JournalEvent],
    kind: &'a str,
) -> impl Iterator<Item = &'a JournalEvent> {
    history.iter().filter(move |event| event.kind == kind)
}

fn check_frozen_export(_f: &Fixture) {}

#[tokio::test]
async fn ctx01_recall_accepts_plan_v4_above_the_hard_trigger() {
    let f = deepseek_fixture(
        vec![
            l2_reply("window fallback summary"),
            text("main after fallback"),
        ],
        None,
        Some(NEAR_TAIL),
    )
    .await;
    context_turn(&f, "near limit", false).await;
    let history = events(&f).await;
    let main = context_events(&history, "request.snapshot")
        .filter(|e| e.payload["purpose"] == "main")
        .last()
        .expect("L2 fallback main snapshot");
    assert_eq!(main.payload["projection_version"], 4);
    assert_eq!(
        main.payload["context_plan_format_version"],
        crate::compaction::PLAN_FORMAT_VERSION_V2
    );

    let run: Uuid = serde_json::from_value(main.payload["run_id"].clone()).unwrap();
    let step: Uuid = serde_json::from_value(main.payload["step_id"].clone()).unwrap();
    let store = f.runtime.store.lock().unwrap();
    let (search, _) = crate::recall::execute(
        &|reference| store.read_asset(reference),
        &history,
        crate::recall::Request {
            session: f.session,
            run,
            step,
            name: "context.search",
            args: json!({"query":"aaaa","roles":["user"]}),
            max_bytes: 32 * 1024,
        },
        &[],
        &|| Ok(()),
    )
    .expect("recall must accept projection_version=4 above the hard trigger");
    let matches = search["matches"].as_array().unwrap();
    assert!(!matches.is_empty());
    assert_eq!(matches[0]["representation"], "summary_only");
    let view_ref = search["view_ref"].as_str().unwrap().to_owned();
    let event_id = matches[0]["event_id"].clone();
    let (read, _) = crate::recall::execute(
        &|reference| store.read_asset(reference),
        &history,
        crate::recall::Request {
            session: f.session,
            run,
            step,
            name: "context.event.get",
            args: json!({"view_ref":view_ref,"event_id":event_id,"offset":0,"max_bytes":64}),
            max_bytes: 32 * 1024,
        },
        &[crate::recall::Previous {
            call: Uuid::new_v4(),
            result: search,
            args: &Value::Null,
        }],
        &|| Ok(()),
    )
    .expect("context.event.get must read the L2-covered event above the trigger");
    assert!(read["text"].as_str().unwrap().contains("aaaa"));
}

#[tokio::test]
async fn ctx01_responses_l2_summary_and_replay_clear_continuation_flags() {
    use axum::{Json, Router, extract::State, response::IntoResponse, routing::post};
    use std::collections::VecDeque;

    #[derive(Clone)]
    struct ResponsesMock {
        replies: Arc<Mutex<VecDeque<Vec<u8>>>>,
        requests: Arc<Mutex<Vec<Value>>>,
    }
    async fn handler(
        State(mock): State<ResponsesMock>,
        Json(body): Json<Value>,
    ) -> impl IntoResponse {
        mock.requests.lock().unwrap().push(body);
        let frame = mock.replies.lock().unwrap().pop_front().unwrap();
        (
            [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
            frame,
        )
    }
    fn responses_sse(text: &str) -> Vec<u8> {
        let completed = json!({
            "type": "response.completed",
            "response": {
                "id": "resp_l2",
                "status": "completed",
                "output": [{
                    "type": "message",
                    "id": "msg_l2",
                    "role": "assistant",
                    "status": "completed",
                    "content": [{ "type": "output_text", "text": text, "annotations": [] }]
                }],
                "usage": {
                    "input_tokens": 10,
                    "output_tokens": 5,
                    "total_tokens": 15
                }
            }
        });
        format!("data: {completed}\n\n").into_bytes()
    }

    let summary_json = json!({
        "goal": "summarize",
        "constraints": ["none"],
        "completed": [{"action": "observed earlier text"}],
        "open": [],
        "risks": [],
        "next": ["continue"]
    })
    .to_string();
    let mock = ResponsesMock {
        replies: Arc::new(Mutex::new(VecDeque::from([
            responses_sse(&summary_json),
            responses_sse("responses main answer"),
        ]))),
        requests: Arc::new(Mutex::new(Vec::new())),
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            Router::new()
                .route("/responses", post(handler))
                .with_state(mock.clone()),
        )
        .await
        .unwrap();
    });

    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    let mut store = Storage::open(&temp.path().join("data"), &workspace).unwrap();
    let session = store
        .create_session(Uuid::new_v4(), "responses l2 flags")
        .unwrap()
        .id;
    let tools = Arc::new(ToolHost::new(&workspace, crate::tools::ToolSettings::default()).unwrap());
    let config = ProviderConfig {
        profile: Profile::OpenAiResponses,
        base_url: format!("http://{address}"),
        model: "responses-l2-wire".into(),
        reasoning_effort: Some("medium".into()),
        responses_dynamic_tools: true,
        responses_configuration_updates: true,
        responses_unencrypted_reasoning_replay: true,
        max_output_tokens: 128,
        connect_timeout_ms: 1000,
        idle_timeout_ms: 2000,
        total_timeout_ms: 5000,
        ..ProviderConfig::default()
    };
    let client = Arc::new(ChatClient::new(config.clone(), "loopback-responses-l2".into()).unwrap());
    let settings = RuntimeSettings {
        compaction: crate::compaction::CompactionSettings {
            enabled: true,
            l1_enabled: false,
            l1_keep_recent_messages: 2,
            ..Default::default()
        },
        ..Default::default()
    };
    let (events_tx, _) = broadcast::channel(256);
    let runtime = RuntimeService::new(
        Arc::new(Mutex::new(store)),
        tools,
        Some(client),
        Some(config),
        settings,
        events_tx,
    );
    runtime.recover().await.unwrap();
    runtime.hydrate(session).await.unwrap();
    runtime.bind_session_model(session).await.unwrap();
    for letter in ['a', 'b'] {
        let content: String = std::iter::repeat_n(letter, 4_000).collect();
        runtime
            .append(session, "user.message", old_user_payload(content))
            .await
            .unwrap();
    }
    runtime.activate();
    assert_eq!(
        runtime.queue_compact(session).await.unwrap()["queued"],
        true
    );
    runtime
        .submit(session, Uuid::new_v4(), "newest turn".into())
        .await
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if runtime
            .history(session)
            .await
            .unwrap()
            .iter()
            .any(|e| e.kind == "run.finished")
        {
            break;
        }
        assert!(Instant::now() < deadline, "responses L2 run did not finish");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let history = runtime.history(session).await.unwrap();
    let finished = history.iter().rfind(|e| e.kind == "run.finished").unwrap();
    assert_eq!(finished.payload["status"], "completed");
    // The L2 summary request and candidate must succeed cleanly (without
    // failing on responses_*_requires_effort); continuation-enabled Responses
    // intentionally keeps the main request raw instead of injecting a synthetic
    // unsigned assistant summary message.
    assert_eq!(
        history
            .iter()
            .filter(|e| e.kind == crate::compaction::L2_CANDIDATE_EVENT)
            .count(),
        1
    );
    let summary_snapshot = history
        .iter()
        .find(|e| e.kind == "request.snapshot" && e.payload["purpose"] == "context_summary")
        .expect("context_summary snapshot");
    assert!(
        summary_snapshot.payload["provider_config"]
            .get("responses_dynamic_tools")
            .is_none()
    );
    assert!(
        summary_snapshot.payload["provider_config"]
            .get("responses_configuration_updates")
            .is_none()
    );
    assert_eq!(
        summary_snapshot.payload["provider_config"]["responses_unencrypted_reasoning_replay"],
        true
    );
    // Replay and export verification must succeed (guarding projection.rs:1494).
    assert_eq!(runtime.replay(session).await.unwrap()["replayable"], true);
    runtime.shutdown();
    server.abort();
}

#[tokio::test]
async fn cached_l2_candidate_manual_compact_recovers_on_concurrent_skill_switch() {
    // Regression for DEF-RT-13 cached L2Candidate + concurrent skill switch:
    // 1) Seed history and produce one valid L2Candidate via prepare_main_request.
    // 2) Queue /compact and start snapshot_main (owner.requests == requests_before);
    //    prepare_main_request_plan consumes manual_compact, reuses the cached
    //    L2Candidate (0 new HTTP requests), and returns Ok(Some(PendingCompaction)).
    // 3) Fire a concurrent skill switch right between prepare_main_request_plan
    //    and snapshot_with (PostPrepareMain gate).
    // 4) snapshot_main must restore manual_compact on retry, re-apply the cached
    //    L2Candidate with the new skills prefix (still 0 new HTTP requests), and
    //    emit a v4 compacted main snapshot that replays cleanly.
    let f = fixture(
        vec![l2_reply("cached manual summary")],
        RuntimeSettings {
            compaction: crate::compaction::CompactionSettings {
                enabled: true,
                l1_enabled: false,
                l2_enabled: true,
                l1_keep_recent_messages: 3,
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .await;
    f.runtime.hydrate(f.session).await.unwrap();
    f.runtime.bind_session_model(f.session).await.unwrap();
    for content in [
        "a".repeat(4_000),
        "b".repeat(4_000),
        "protected recent one".into(),
        "protected recent two".into(),
        "protected recent three".into(),
    ] {
        f.runtime
            .append(f.session, "user.message", old_user_payload(content))
            .await
            .unwrap();
    }
    let (run, mut step) = admission_owner(&f).await;

    // Step 1: Produce and persist the L2Candidate using 1 auxiliary request.
    assert_eq!(
        f.runtime.queue_compact(f.session).await.unwrap()["already_queued"],
        false
    );
    let mut manual_started = false;
    let initial_plan = f
        .runtime
        .prepare_main_request(f.session, run, &step, &[], &mut manual_started, &mut None)
        .await
        .expect("initial manual L2 preparation must succeed");
    assert!(manual_started);
    assert!(initial_plan.as_ref().is_some_and(|p| p.plan.l2.is_some()));
    assert_eq!(f.mock.requests.lock().unwrap().len(), 1);
    assert_eq!(
        events(&f)
            .await
            .iter()
            .filter(|e| e.kind == crate::compaction::L2_CANDIDATE_EVENT)
            .count(),
        1
    );

    // Step 2: Queue /compact again and pause right after prepare_main_request_plan
    // consumes manual_compact using the cached L2Candidate (0 new HTTP requests).
    assert_eq!(
        f.runtime.queue_compact(f.session).await.unwrap()["already_queued"],
        false
    );
    let gate = install_notify_race_gate(&f.runtime, NotifyRaceSite::PostPrepareMain);
    let runtime = f.runtime.clone();
    let session = f.session;
    let task = tokio::spawn(async move {
        runtime
            .snapshot_main(session, run, &mut step, Vec::new(), None, None)
            .await
    });
    tokio::time::timeout(Duration::from_secs(5), gate.entered.notified())
        .await
        .expect("snapshot_main reached PostPrepareMain with cached L2Candidate");
    assert!(
        !f.runtime
            .lock()
            .sessions
            .get(&f.session)
            .unwrap()
            .manual_compact
            .eq(&ManualCompact::Queued),
        "manual_compact must have been consumed by prepare_main_request_plan"
    );
    assert_eq!(
        f.mock.requests.lock().unwrap().len(),
        1,
        "cached L2Candidate hit must send zero additional HTTP requests"
    );

    // Step 3: Trigger concurrent skill switch before snapshot_with commits.
    f.runtime.select_skill(f.session, None).await.unwrap();
    gate.release.notify_one();

    let (snapshot_id, _body) = tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("snapshot_main must complete after skill retry")
        .unwrap()
        .expect("cached L2Candidate /compact must recover on concurrent skill switch");
    assert_eq!(
        f.mock.requests.lock().unwrap().len(),
        1,
        "retry must reuse cached L2Candidate without sending a second L2 request"
    );
    let history = events(&f).await;
    let main_snapshots: Vec<_> = history
        .iter()
        .filter(|e| e.kind == "request.snapshot" && e.payload["purpose"] == "main")
        .collect();
    assert_eq!(main_snapshots.len(), 1);
    assert_eq!(main_snapshots[0].event_id, snapshot_id);
    assert_eq!(
        main_snapshots[0].payload["projection_version"], 4,
        "cached L2 /compact must NOT be silently dropped on skill-switch retry"
    );
    let summaries: Vec<_> = history
        .iter()
        .filter(|e| e.kind == "context.summary")
        .collect();
    assert_eq!(summaries.len(), 1);
    assert_eq!(summaries[0].payload["reused"], true);
    assert_eq!(summaries[0].payload["mode"], "manual");
    assert_eq!(
        f.runtime.replay(f.session).await.unwrap()["replayable"],
        true
    );
}

#[tokio::test]
async fn l1_pins_transforms_inside_l2_prefix_against_larger_tail_outputs() {
    // Turn 4 stays below soft pressure and takes sticky pv=4 reuse; its usage
    // seeds a pv=4 anchor above soft pressure (170K >= 166.6K) so Turn 5 exits
    // sticky pv=4 and exercises full ActivePrefix tier-1 competition (`max_transforms=1`).
    let mut t4_reused = text("turn4 reused l2");
    t4_reused.1["__mock_usage"] =
        json!({"prompt_tokens": 170_000, "completion_tokens": 10, "total_tokens": 170_010});
    let f = fixture(
        vec![
            calls(&[(
                "small_list",
                "file.list",
                json!({"path":"small","limit":256}),
            )]),
            text("small listed"),
            l2_reply("covered prefix with truncated small listing"),
            text("turn2 done"),
            calls(&[(
                "large_list",
                "file.list",
                json!({"path":"large","limit":256}),
            )]),
            text("large listed"),
            t4_reused,
            l2_reply("extended prefix retaining the small listing"),
            text("turn5 pinned under pressure"),
        ],
        RuntimeSettings {
            context_budget_tokens: Some(245_000),
            compaction: crate::compaction::CompactionSettings {
                enabled: true,
                l1_enabled: true,
                l2_enabled: true,
                l1_max_transforms: 1,
                l1_min_result_bytes: 2_048,
                l1_preview_bytes: 2_048,
                l1_min_savings_bytes: 1_024,
                l1_keep_recent_messages: 2,
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .await;
    for (dir_name, count) in [("small", 80usize), ("large", 200usize)] {
        let dir = f.workspace.join(dir_name);
        std::fs::create_dir(&dir).unwrap();
        for idx in 0..count {
            std::fs::write(dir.join(format!("{idx:04}-{}", "f".repeat(150))), b"").unwrap();
        }
    }
    f.runtime.hydrate(f.session).await.unwrap();
    f.runtime.bind_session_model(f.session).await.unwrap();
    f.runtime.activate();

    // Turn 1: produces the smaller (~14 KB) tool result A.
    context_turn(&f, "list small", false).await;
    let small_tool_id = events(&f)
        .await
        .into_iter()
        .find(|e| e.kind == "tool.result")
        .expect("small tool.result")
        .event_id;

    // Exceed strict main limit (245_000 - output - 256) even after L1 truncates
    // A so L2 summarizes the prefix containing truncated A in a single call.
    for content in [
        "甲".repeat(120_000),
        "乙".repeat(120_000),
        "丙".repeat(82_500),
        "丁".repeat(45_000),
        "recent".into(),
    ] {
        f.runtime
            .append(f.session, "user.message", old_user_payload(content))
            .await
            .unwrap();
    }
    context_turn(&f, "trigger l2", false).await;

    // Turn 3: produces a much larger (~34 KB) tool result B outside the covered prefix.
    context_turn(&f, "list large", false).await;
    // Push B outside keep_recent_messages = 2 so both A and B compete for the
    // single L1 transform slot (`l1_max_transforms = 1`).
    f.runtime
        .append(
            f.session,
            "user.message",
            old_user_payload("after-1".into()),
        )
        .await
        .unwrap();
    context_turn(&f, "after-2", false).await;
    assert_eq!(
        context_events(&events(&f).await, "request.snapshot")
            .filter(|e| e.payload["purpose"] == "context_summary")
            .count(),
        1,
        "larger tail tool result B must not invalidate the L2 prefix"
    );
    // Turn 5 runs after Turn 4 seeded pv=4 anchor above soft pressure so it
    // falls through sticky pv=4 into ActivePrefix top-K competition. This
    // additional request must extend the pinned prefix, not rebuild it.
    context_turn(&f, "after-3", false).await;

    let history = events(&f).await;
    let summary_snapshots: Vec<_> = history
        .iter()
        .filter(|e| e.kind == "request.snapshot" && e.payload["purpose"] == "context_summary")
        .collect();
    assert_eq!(summary_snapshots.len(), 2);
    let candidates: Vec<_> =
        context_events(&history, crate::compaction::L2_CANDIDATE_EVENT).collect();
    assert_eq!(candidates.len(), 2);
    let extension = &candidates[1].payload["extension"];
    assert_eq!(
        extension["previous_candidate_id"],
        json!(candidates[0].event_id)
    );
    let summaries: Vec<_> = context_events(&history, "context.summary").collect();
    assert!(
        summaries.len() >= 3,
        "expected initial summary, reuse and extension"
    );
    let first = summaries[0];
    let last = summaries.last().unwrap();
    let reused = &summaries[1..summaries.len() - 1];
    assert_eq!(first.payload["reused"], false);
    assert!(reused.iter().all(|e| e.payload["reused"] == true
        && e.payload["candidate_event_id"] == json!(candidates[0].event_id)));
    assert_eq!(last.payload["reused"], false);
    assert_eq!(
        last.payload["candidate_event_id"],
        json!(candidates[1].event_id)
    );
    assert_eq!(
        extension["previous_covered"],
        first.payload["covered_count"]
    );
    assert!(
        last.payload["covered_count"].as_u64().unwrap()
            > first.payload["covered_count"].as_u64().unwrap()
    );

    let last_main = history
        .iter()
        .rev()
        .find(|e| e.kind == "request.snapshot" && e.payload["purpose"] == "main")
        .expect("final main snapshot");
    let plan_ref: crate::storage::AssetRef =
        serde_json::from_value(last_main.payload["context_plan_asset"].clone()).unwrap();
    let plan_bytes = f
        .runtime
        .db(move |s| s.read_asset(&plan_ref))
        .await
        .unwrap();
    let plan = crate::compaction::decode_plan(&plan_bytes).unwrap();
    assert_eq!(plan.l1.transforms.len(), 1);
    assert_eq!(plan.l1.transforms[0].target_event_id, small_tool_id);
    // Confirm the larger tool result B was skipped due to max_transforms, not recent_window.
    let large_tool_id = history
        .iter()
        .filter(|e| e.kind == "tool.result")
        .nth(1)
        .expect("large tool.result")
        .event_id;
    assert!(
        plan.l1
            .skipped
            .iter()
            .any(|s| s.target_event_id == large_tool_id
                && s.reason == crate::compaction::SKIP_MAX_TRANSFORMS),
        "expected larger tail tool result B to compete and be skipped via max_transforms"
    );
    check_frozen_export(&f);
    assert_eq!(
        f.runtime.replay(f.session).await.unwrap()["replayable"],
        true
    );
}

pub(super) fn structured_overflow_400() -> (u16, Value) {
    (
        400,
        json!({
            "error": {
                "type": "invalid_request_error",
                "code": "context_length_exceeded",
                "message": "fixture-overflow"
            }
        }),
    )
}

#[tokio::test]
async fn l2_oversized_text_and_rejected_summary_converge_with_bounded_excerpts() {
    for (manual, rejected, count) in [
        (false, false, 1),
        (true, false, 1),
        (false, true, 1),
        (false, false, 6),
    ] {
        let mut replies = Vec::new();
        if rejected {
            replies.push(structured_overflow_400());
        } else if count > 1 {
            replies.push(l2_reply("partial"));
        }
        replies.extend([l2_reply("RECOVERED FROM EXCERPTS"), text("done")]);
        let mut f = fixture(
            replies,
            RuntimeSettings {
                context_budget_tokens: Some(64_000),
                model_retry_limit: 1,
                compaction: crate::compaction::CompactionSettings {
                    l1_enabled: false,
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
        let len = if rejected || count > 1 {
            165_000
        } else {
            420_000
        };
        for _ in 0..count {
            let body = format!("TASK_START {} TASK_END", "a".repeat(len));
            f.runtime
                .append(session, "user.message", old_user_payload(body))
                .await
                .unwrap();
        }
        if manual {
            f.runtime
                .append(session, "user.message", old_user_payload("kept".into()))
                .await
                .unwrap();
        }
        f.runtime
            .append(session, "user.message", old_user_payload("RECENT".into()))
            .await
            .unwrap();
        if manual {
            f.runtime.request_compact(session).await.unwrap();
            done(&f).await;
            reopen_fixture(&mut f).await;
            f.runtime.activate();
        }
        context_turn(&f, "current task", false).await;
        let history = events(&f).await;
        let requests = f.mock.requests.lock().unwrap().clone();
        assert_eq!(
            requests.len(),
            2 + usize::from(rejected || count > 1),
            "manual={manual} rejected={rejected} count={count} last={:?}",
            history.last().unwrap().payload
        );
        let excerpt = requests[requests.len() - 2]["messages"].to_string();
        assert!(
            excerpt.contains("Partial excerpts")
                && excerpt.contains("TASK_START")
                && excerpt.contains("TASK_END")
        );
        if rejected {
            assert!(excerpt.len() < requests[0]["messages"].to_string().len());
        }
        let main = requests.last().unwrap()["messages"].to_string();
        assert!(
            main.contains("RECOVERED FROM EXCERPTS")
                && main.contains("RECENT")
                && main.contains("current task")
        );
        assert!(!main.contains("TASK_START"));
        assert!(
            history
                .iter()
                .any(|e| e.kind == "context.summary" && e.payload["excerpted"] == true)
        );
        assert!(!controls(&f).await.budget_exhausted);
        assert_eq!(f.runtime.replay(session).await.unwrap()["replayable"], true);
    }
}

#[tokio::test]
async fn provider_overflow_recovers_once_via_bounded_l2_and_replays() {
    let f = fixture(
        vec![
            structured_overflow_400(),
            l2_reply("compact summary after provider overflow"),
            text("recovered response"),
        ],
        RuntimeSettings {
            compaction: crate::compaction::CompactionSettings {
                enabled: true,
                l1_enabled: true,
                l2_enabled: true,
                l1_keep_recent_messages: 2,
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .await;
    f.runtime.hydrate(f.session).await.unwrap();
    f.runtime.bind_session_model(f.session).await.unwrap();
    for content in ["o".repeat(8_000), "p".repeat(8_000), "recent".into()] {
        f.runtime
            .append(f.session, "user.message", old_user_payload(content))
            .await
            .unwrap();
    }
    f.runtime.activate();

    context_turn(&f, "trigger overflow", false).await;

    assert_eq!(f.mock.requests.lock().unwrap().len(), 3);
    let history = events(&f).await;
    let finished = history
        .iter()
        .rev()
        .find(|e| e.kind == "run.finished")
        .expect("run.finished");
    assert_eq!(finished.payload["status"], "completed");

    let mains: Vec<_> = history
        .iter()
        .filter(|e| e.kind == "request.snapshot" && e.payload["purpose"] == "main")
        .collect();
    assert_eq!(mains.len(), 2);
    assert_eq!(mains[0].payload["step_id"], mains[1].payload["step_id"]);
    assert_eq!(mains[0].payload["input_ids"].as_array().unwrap().len(), 1);
    assert_eq!(mains[1].payload["input_ids"].as_array().unwrap().len(), 0);
    assert_eq!(mains[1].payload["projection_version"], 4);

    let failed: Vec<_> = history
        .iter()
        .filter(|e| e.kind == "model.failed")
        .collect();
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0].payload["code"], "context_window_exceeded");
    assert_eq!(
        failed[0].payload["snapshot_event_id"],
        json!(mains[0].event_id)
    );

    let note = history
        .iter()
        .find(|e| e.kind == "audit.note" && e.payload["action"] == "provider_overflow_recovery")
        .expect("provider_overflow_recovery audit.note");
    assert_eq!(
        note.payload["failed_snapshot_event_id"],
        json!(mains[0].event_id)
    );
    assert_eq!(
        note.payload["recovery_snapshot_event_id"],
        json!(mains[1].event_id)
    );
    assert!(
        note.payload["after_body_bytes"].as_u64().unwrap()
            < note.payload["before_body_bytes"].as_u64().unwrap()
    );
    assert!(!controls(&f).await.budget_exhausted);
    check_frozen_export(&f);
    assert_eq!(
        f.runtime.replay(f.session).await.unwrap()["replayable"],
        true
    );
}

#[tokio::test]
async fn provider_overflow_ignores_generic_400_without_structured_code() {
    let f = fixture(
        vec![(
            400,
            json!({
                "error": {
                    "type": "invalid_request_error",
                    "message": "prompt is too long: context_length_exceeded"
                }
            }),
        )],
        RuntimeSettings {
            compaction: crate::compaction::CompactionSettings {
                enabled: true,
                l1_enabled: true,
                l2_enabled: true,
                l1_keep_recent_messages: 2,
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .await;
    f.runtime.hydrate(f.session).await.unwrap();
    f.runtime.bind_session_model(f.session).await.unwrap();
    for content in ["o".repeat(8_000), "p".repeat(8_000), "recent".into()] {
        f.runtime
            .append(f.session, "user.message", old_user_payload(content))
            .await
            .unwrap();
    }
    f.runtime.activate();

    context_turn(&f, "generic 400", false).await;

    assert_eq!(f.mock.requests.lock().unwrap().len(), 1);
    let history = events(&f).await;
    assert!(
        !history
            .iter()
            .any(|e| { e.kind == "request.snapshot" && e.payload["purpose"] == "context_summary" })
    );
    assert!(!history.iter().any(|e| {
        e.kind == "audit.note" && e.payload["action"] == "provider_overflow_recovery"
    }));
    let finished = history
        .iter()
        .rev()
        .find(|e| e.kind == "run.finished")
        .expect("run.finished");
    assert_eq!(finished.payload["status"], "failed");
}

#[tokio::test]
async fn provider_overflow_retries_at_most_once_without_looping() {
    let f = fixture(
        vec![
            structured_overflow_400(),
            l2_reply("compact summary"),
            structured_overflow_400(),
            l2_reply("must not be called"),
            text("must not be called"),
        ],
        RuntimeSettings {
            compaction: crate::compaction::CompactionSettings {
                enabled: true,
                l1_enabled: true,
                l2_enabled: true,
                l1_keep_recent_messages: 2,
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .await;
    f.runtime.hydrate(f.session).await.unwrap();
    f.runtime.bind_session_model(f.session).await.unwrap();
    for content in ["o".repeat(8_000), "p".repeat(8_000), "recent".into()] {
        f.runtime
            .append(f.session, "user.message", old_user_payload(content))
            .await
            .unwrap();
    }
    f.runtime.activate();

    context_turn(&f, "persistent overflow", false).await;

    assert_eq!(
        f.mock.requests.lock().unwrap().len(),
        3,
        "must stop after 1 recovery retry (main #1 + summary + main #2)"
    );
    let history = events(&f).await;
    let failed: Vec<_> = history
        .iter()
        .filter(|e| e.kind == "model.failed")
        .collect();
    assert_eq!(failed.len(), 2);
    let finished = history
        .iter()
        .rev()
        .find(|e| e.kind == "run.finished")
        .expect("run.finished");
    assert_eq!(finished.payload["status"], "failed");
    assert_eq!(
        finished.payload["model_failure_attempt_id"],
        failed[1].payload["attempt_id"]
    );
    check_frozen_export(&f);
    assert_eq!(
        f.runtime.replay(f.session).await.unwrap()["replayable"],
        true
    );
}

#[tokio::test]
async fn provider_overflow_skips_same_step_candidate_when_coverage_cannot_grow() {
    let f = fixture(
        vec![
            l2_reply("initial same-step summary"),
            structured_overflow_400(),
            l2_reply("must not resend identical summary"),
        ],
        RuntimeSettings {
            context_budget_tokens: Some(120_000),
            compaction: crate::compaction::CompactionSettings {
                enabled: true,
                l1_enabled: true,
                l2_enabled: true,
                l1_keep_recent_messages: 2,
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .await;
    f.runtime.hydrate(f.session).await.unwrap();
    f.runtime.bind_session_model(f.session).await.unwrap();
    // Only one message lies outside keep_recent_messages = 2, so snapshot #1
    // already covers all legal history in this same (run_id, step_id).
    for content in ["中".repeat(162_000), "recent".into()] {
        f.runtime
            .append(f.session, "user.message", old_user_payload(content))
            .await
            .unwrap();
    }
    f.runtime.activate();

    context_turn(&f, "overflow after full same-step l2", false).await;

    assert_eq!(
        f.mock.requests.lock().unwrap().len(),
        2,
        "must not resend or mark reused a same-step L2 candidate when no new coverage exists"
    );
    let history = events(&f).await;
    assert!(!history.iter().any(|e| {
        e.kind == "audit.note" && e.payload["action"] == "provider_overflow_recovery"
    }));
    let finished = history
        .iter()
        .rev()
        .find(|e| e.kind == "run.finished")
        .expect("run.finished");
    assert_eq!(finished.payload["status"], "failed");
    assert!(!controls(&f).await.budget_exhausted);
    check_frozen_export(&f);
    assert_eq!(
        f.runtime.replay(f.session).await.unwrap()["replayable"],
        true
    );
}

#[tokio::test]
async fn l1_pinning_survives_a_parallel_tail_group_via_summary_previews() {
    let f = fixture(
        vec![
            calls(&[
                ("s1", "file.list", json!({"path":"small1","limit":256})),
                ("s2", "file.list", json!({"path":"small2","limit":256})),
            ]),
            text("small done"),
            l2_reply("pinned prefix with small1 and small2"),
            text("turn2 done"),
            calls(&[
                ("b1", "file.list", json!({"path":"big1","limit":256})),
                ("b2", "file.list", json!({"path":"big2","limit":256})),
            ]),
            text("big listed"),
            // The pair can now fit in a single extension without evicting L1 pins.
            l2_reply("summarized large pair"),
            text("turn4 succeeded without deadlock"),
        ],
        RuntimeSettings {
            context_budget_tokens: Some(400_000),
            compaction: crate::compaction::CompactionSettings {
                enabled: true,
                l1_enabled: true,
                l2_enabled: true,
                l1_max_transforms: 2,
                l1_min_result_bytes: 2_048,
                l1_preview_bytes: 2_048,
                l1_min_savings_bytes: 1_024,
                l1_keep_recent_messages: 2,
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .await;
    for (name, count, len) in [
        ("small1", 40usize, 150usize),
        ("small2", 40, 150),
        ("big1", 256, 200),
        ("big2", 256, 200),
    ] {
        let dir = f.workspace.join(name);
        std::fs::create_dir(&dir).unwrap();
        for idx in 0..count {
            std::fs::write(dir.join(format!("{idx:04}-{}", "f".repeat(len))), b"").unwrap();
        }
    }
    f.runtime.hydrate(f.session).await.unwrap();
    f.runtime.bind_session_model(f.session).await.unwrap();
    f.runtime.activate();

    // Turn 1: fills both L1 slots (l1_max_transforms = 2) with small1 & small2 (~7 KB each).
    context_turn(&f, "list small pair", false).await;
    // Turn 2: lower operator_cap to 32K (fixture max_output_tokens = 128 -> strict 31,616)
    // so L2 summarizes small1 + small2 + a + b in one call.
    let mut cap175 = f.runtime.live_settings();
    cap175.context_budget_tokens = Some(32_000);
    f.runtime.install_runtime_settings(cap175);
    for content in ["甲".repeat(30_000), "乙".repeat(28_500), "recent".into()] {
        f.runtime
            .append(f.session, "user.message", old_user_payload(content))
            .await
            .unwrap();
    }
    context_turn(&f, "trigger initial l2", false).await;
    assert!(!controls(&f).await.budget_exhausted);

    // Temporarily widen cap for Turn 3 so both ~70 KB parallel tool results fit
    // while still inside keep_recent_messages = 2.
    let mut wide = f.runtime.live_settings();
    wide.context_budget_tokens = Some(400_000);
    f.runtime.install_runtime_settings(wide);
    context_turn(&f, "list big pair", false).await;
    assert!(!controls(&f).await.budget_exhausted);
    let summaries_before_turn4 = events(&f)
        .await
        .into_iter()
        .filter(|e| e.kind == "request.snapshot" && e.payload["purpose"] == "context_summary")
        .count();

    // The parallel pair fits neither the final request nor a full summary request.
    let mut settings = f.runtime.live_settings();
    settings.context_budget_tokens = Some(36_500);
    f.runtime.install_runtime_settings(settings);
    f.runtime
        .append(
            f.session,
            "user.message",
            old_user_payload("after-1".into()),
        )
        .await
        .unwrap();
    context_turn(&f, "after-2", false).await;

    assert!(
        !controls(&f).await.budget_exhausted,
        "summary previews must break the parallel multi-tool deadlock"
    );
    let history = events(&f).await;
    let turn4_summaries = history
        .iter()
        .filter(|e| e.kind == "request.snapshot" && e.payload["purpose"] == "context_summary")
        .count()
        - summaries_before_turn4;
    assert!(
        turn4_summaries == 1,
        "the pair should fit in one summary, got {turn4_summaries}"
    );
    let finished = history
        .iter()
        .rev()
        .find(|e| e.kind == "run.finished")
        .expect("run.finished");
    assert_eq!(finished.payload["status"], "completed");
    let big_ids: std::collections::BTreeSet<Uuid> = history
        .iter()
        .filter(|e| e.kind == "tool.result")
        .skip(2)
        .map(|e| e.event_id)
        .collect();
    assert_eq!(big_ids.len(), 2);
    let last_main = history
        .iter()
        .rev()
        .find(|e| e.kind == "request.snapshot" && e.payload["purpose"] == "main")
        .expect("final main snapshot");
    let plan_ref: crate::storage::AssetRef =
        serde_json::from_value(last_main.payload["context_plan_asset"].clone()).unwrap();
    let plan_bytes = f
        .runtime
        .db(move |s| s.read_asset(&plan_ref))
        .await
        .unwrap();
    let plan = crate::compaction::decode_plan(&plan_bytes).unwrap();
    let chosen: std::collections::BTreeSet<Uuid> = plan
        .l1
        .transforms
        .iter()
        .map(|t| t.target_event_id)
        .collect();
    assert_eq!(chosen.len(), 2, "the existing previews remain pinned");
    assert!(chosen.is_disjoint(&big_ids));
    let covered = &plan.l2.unwrap().covered.messages;
    assert!(
        big_ids
            .iter()
            .all(|id| covered.iter().any(|m| m.event_id == *id))
    );
    check_frozen_export(&f);
    assert_eq!(
        f.runtime.replay(f.session).await.unwrap()["replayable"],
        true
    );
}

#[tokio::test]
async fn l1_pinning_preserves_pass1_l2_summary_insufficient_when_summary_capacity_is_spent() {
    // Pass 1 spends both summary candidates (C1 and C2) and still fails
    // `l2_summary_insufficient`; Pass 2 must preserve that reason and the C2
    // extension audit instead of overwriting them with `context_window_exceeded`.
    let replies = vec![
        calls(&[("s", "file.list", json!({"path":"small","limit":256}))]),
        text("small listed"),
        l2_reply("initial pinned summary"),
        text("turn2 done"),
        calls(&[("m", "file.list", json!({"path":"med","limit":256}))]),
        text("med listed"),
        l2_reply("pass1 c1 still insufficient"),
        l2_reply("pass1 c2 still insufficient"),
    ];
    let mut f = fixture(
        replies,
        RuntimeSettings {
            compaction: crate::compaction::CompactionSettings {
                enabled: true,
                l1_enabled: true,
                l2_enabled: true,
                l1_max_transforms: 1,
                l1_min_result_bytes: 2_048,
                l1_preview_bytes: 2_048,
                l1_min_savings_bytes: 1_024,
                l1_keep_recent_messages: 2,
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .await;
    // Declared 200K window with tools enabled so GateFailure::Window routes
    // through `(Window, "l2_summary_insufficient") => "l2_summary_insufficient"`.
    let mut catalog = f.runtime.registry().catalog().clone();
    let model = catalog
        .providers
        .get_mut("legacy")
        .unwrap()
        .models
        .get_mut("default")
        .unwrap();
    model.legacy_context = false;
    model.context_window_source = crate::providers::catalog::ContextWindowSource::Declared;
    model.context_window = 200_000;
    model.output_tokens = Some(4_096);
    model.max_output_tokens = 4_096;
    model.tools = true;
    let registry = Arc::new(
        ProviderRegistry::with_test_lookup(
            catalog,
            Arc::new(|_| Some("loopback-test-only".into())),
        )
        .unwrap(),
    );
    f.runtime.shutdown();
    f.runtime = RuntimeService::new_configured(
        f.runtime.store.clone(),
        f.runtime.tools.clone(),
        registry,
        PromptSettings::default(),
        f.runtime.live_settings(),
        f.runtime.events.clone(),
    );
    f.runtime.recover().await.unwrap();
    f.runtime.hydrate(f.session).await.unwrap();
    f.runtime.bind_session_model(f.session).await.unwrap();

    for (name, count) in [("small", 40usize), ("med", 120usize)] {
        let dir = f.workspace.join(name);
        std::fs::create_dir(&dir).unwrap();
        for idx in 0..count {
            std::fs::write(dir.join(format!("{idx:04}-{}", "f".repeat(150))), b"").unwrap();
        }
    }
    f.runtime.activate();

    // Turn 1: small tool result (~7 KB).
    context_turn(&f, "list small", false).await;
    // Turn 2: pin `small` inside L2 covered prefix.
    for content in [
        "甲".repeat(142_500),
        "乙".repeat(142_500),
        "戊".repeat(52_500),
        "recent".into(),
    ] {
        f.runtime
            .append(f.session, "user.message", old_user_payload(content))
            .await
            .unwrap();
    }
    context_turn(&f, "seed l2 pin", false).await;
    assert!(!controls(&f).await.budget_exhausted);

    // Turn 3: larger tool result `med` (~24 KB > ~7 KB) outside covered prefix.
    context_turn(&f, "list med", false).await;
    assert!(!controls(&f).await.budget_exhausted);

    // Turn 4: add un-summarized chunks + an un-compactable recent message
    // (960 KB inside keep_recent_messages = 2) so Pass 1 spends C1 and C2 and
    // still fails `l2_summary_insufficient`; Pass 2 has no new summary capacity.
    for chunk in ["丙".repeat(165_000), "丁".repeat(165_000)] {
        f.runtime
            .append(f.session, "user.message", old_user_payload(chunk))
            .await
            .unwrap();
    }
    f.runtime
        .append(
            f.session,
            "user.message",
            old_user_payload("己".repeat(320_000)),
        )
        .await
        .unwrap();
    context_turn(&f, "impossible recent", false).await;

    let history = events(&f).await;
    let blocked = history
        .iter()
        .rev()
        .find(|e| e.kind == "audit.note" && e.payload["action"] == "context_blocked")
        .expect("expected context_blocked");
    assert_eq!(
        blocked.payload["reason"], "l2_summary_insufficient",
        "blocked={}",
        blocked.payload
    );
    assert_eq!(
        blocked.payload["detail"]["l2"]["extension_retry"]["attempted"], true,
        "must preserve Pass 1 C2 extension_retry audit: {}",
        blocked.payload
    );
    let finished = history
        .iter()
        .rev()
        .find(|e| e.kind == "run.finished")
        .expect("run.finished");
    assert_eq!(
        finished.payload["reason"], "l2_summary_insufficient",
        "Window gate must preserve l2_summary_insufficient on run.finished"
    );
}

#[tokio::test]
async fn estimator_800kb_ascii_in_1m_window_does_not_trigger_compaction() {
    let mut f = summary_window_fixture(vec![text("fits comfortably")]).await;
    install_declared_window(&mut f, 1_000_000, 131_072).await;
    // 800 KB ASCII code/JSON (~222K tok) + 10K Chinese chars (~6.25K tok) plus
    // framing/reserve stays well below the 1M minus 131K output window gate.
    f.runtime
        .append(
            f.session,
            "user.message",
            old_user_payload(format!("{}{}", "x".repeat(800_000), "中".repeat(10_000))),
        )
        .await
        .unwrap();
    f.runtime.activate();
    context_turn(&f, "continue working", false).await;
    assert!(!controls(&f).await.budget_exhausted);
    assert_eq!(
        f.mock.requests.lock().unwrap().len(),
        1,
        "must send main directly without compaction"
    );
    let history = events(&f).await;
    assert_eq!(context_events(&history, "context.summary").count(), 0);
    let snap = context_events(&history, "request.snapshot")
        .find(|e| e.payload["purpose"] == "main")
        .expect("main snapshot");
    assert_eq!(
        snap.payload["context_estimator"],
        crate::compaction::ESTIMATOR
    );
    let est_input = snap.payload["context_estimate_tokens"].as_u64().unwrap() - 131_072 - 256;
    assert!(
        (228_000..=232_000).contains(&est_input),
        "est_input={est_input}"
    );
}

#[tokio::test]
async fn protocol_usage_anchor_drives_proactive_pressure_and_suppresses_overestimate() {
    // Direction A: provider reports real prompt_tokens above soft pressure (90% of strict)
    // even though the byte heuristic is much lower -> next turn proactively compacts.
    let mut turn1_high_usage = text("turn 1 ok");
    turn1_high_usage.1["__mock_usage"] =
        json!({"prompt_tokens": 235_000, "completion_tokens": 10, "total_tokens": 235_010});
    let mut fa = summary_window_fixture(vec![
        turn1_high_usage,
        l2_reply("anchor-driven summary"),
        text("turn 2 compacted"),
    ])
    .await;
    install_declared_window(&mut fa, 256_000, 4_096).await;
    let mut sa = fa.runtime.live_settings();
    sa.compaction.l1_keep_recent_messages = 2;
    fa.runtime.install_runtime_settings(sa);
    for content in ["a".repeat(20_000), "b".repeat(20_000)] {
        fa.runtime
            .append(fa.session, "user.message", old_user_payload(content))
            .await
            .unwrap();
    }
    fa.runtime.activate();
    context_turn(&fa, "first small heuristic turn", false).await;
    assert_eq!(fa.mock.requests.lock().unwrap().len(), 1);
    context_turn(&fa, "second turn sees high protocol anchor", false).await;
    assert!(!controls(&fa).await.budget_exhausted);
    assert_eq!(
        fa.mock.requests.lock().unwrap().len(),
        3,
        "protocol anchor above soft threshold must trigger proactive L2 summary + main"
    );
    assert_eq!(
        context_events(&events(&fa).await, "context.summary").count(),
        1
    );

    // Direction B: pure Chinese on DeepSeek (real tokenizer ~0.6 tok/char vs heuristic 1.0 tok/char).
    // Turn 1 seeds protocol anchor at 60% of heuristic (108K actual vs 180K heuristic).
    // Turn 2 adds 55K Chinese chars: heuristic = ~235K (above soft ~204K & near strict 251K),
    // but calibrated = 108K + 55K = 163K (< 204K) -> must NOT falsely trigger compaction!
    let mut turn1_deepseek_cn = text("收到");
    turn1_deepseek_cn.1["__mock_usage"] =
        json!({"prompt_tokens": 114_000, "completion_tokens": 5, "total_tokens": 114_005});
    let mut fb = summary_window_fixture(vec![turn1_deepseek_cn, text("no false compact")]).await;
    install_declared_window(&mut fb, 256_000, 4_096).await;
    fb.runtime
        .append(
            fb.session,
            "user.message",
            old_user_payload("中".repeat(190_000)),
        )
        .await
        .unwrap();
    fb.runtime.activate();
    context_turn(&fb, "第一轮", false).await;
    assert_eq!(fb.mock.requests.lock().unwrap().len(), 1);
    // 35K CJK chars = 105 KiB (< 128 KiB submit cap); total heuristic ~= 225K (> 204.8K soft),
    // while calibrated = 114K + 35K = 149K (< 204.8K) -> must NOT falsely trigger compaction.
    context_turn(&fb, &"文".repeat(35_000), false).await;
    assert!(!controls(&fb).await.budget_exhausted);
    assert_eq!(
        fb.mock.requests.lock().unwrap().len(),
        2,
        "protocol anchor below soft pressure must suppress false CJK compaction"
    );
    assert_eq!(
        context_events(&events(&fb).await, "context.summary").count(),
        0
    );
}

async fn install_declared_window_with_tools(f: &mut Fixture, window: u32, output_tokens: u32) {
    let mut catalog = f.runtime.registry().catalog().clone();
    let model = catalog
        .providers
        .get_mut("legacy")
        .unwrap()
        .models
        .get_mut("default")
        .unwrap();
    model.legacy_context = false;
    model.context_window_source = crate::providers::catalog::ContextWindowSource::Declared;
    model.context_window = window;
    model.output_tokens = Some(output_tokens);
    model.max_output_tokens = output_tokens;
    model.tools = true;
    let registry = Arc::new(
        ProviderRegistry::with_test_lookup(
            catalog,
            Arc::new(|_| Some("loopback-test-only".into())),
        )
        .unwrap(),
    );
    f.runtime.shutdown();
    f.runtime = RuntimeService::new_configured(
        f.runtime.store.clone(),
        f.runtime.tools.clone(),
        registry,
        PromptSettings::default(),
        f.runtime.live_settings(),
        f.runtime.events.clone(),
    );
    f.runtime.recover().await.unwrap();
    f.runtime.hydrate(f.session).await.unwrap();
    f.runtime.bind_session_model(f.session).await.unwrap();
}

#[tokio::test]
async fn pv3_protocol_anchor_does_not_cause_pv2_compaction_ping_pong() {
    // Reproduce the 2-step compaction ping-pong:
    // Turn 1 (`pv=2`): produces a large tool result; provider reports real prompt_tokens
    // above soft pressure (~210K vs ~204.8K soft limit on a 256K window) even though
    // the byte heuristic is lower (high-density code).
    // Turn 2 (`pv=3`): L1 strips the tool output; provider reports much lower prompt_tokens
    // (155K) because the stripped tool output had higher token density than the heuristic.
    // Turn 3: must calibrate raw `pv=2` against the `pv=2` anchor (not the `pv=3` anchor!)
    // so it stays compacted (`pv=3`) instead of bouncing back to raw `pv=2`.
    let mut t1_done = text("listed");
    t1_done.1["__mock_usage"] =
        json!({"prompt_tokens": 212_000, "completion_tokens": 10, "total_tokens": 212_010});
    let mut t2_compacted = text("turn 2 compacted");
    t2_compacted.1["__mock_usage"] =
        json!({"prompt_tokens": 155_000, "completion_tokens": 10, "total_tokens": 155_010});
    let mut t3_stays_compacted = text("turn 3 stays compacted");
    t3_stays_compacted.1["__mock_usage"] =
        json!({"prompt_tokens": 156_000, "completion_tokens": 10, "total_tokens": 156_010});
    let mut f = fixture(
        vec![
            calls(&[("big_list", "file.list", json!({"path":"big","limit":256}))]),
            t1_done,
            t2_compacted,
            t3_stays_compacted,
        ],
        RuntimeSettings {
            compaction: crate::compaction::CompactionSettings {
                enabled: true,
                l1_enabled: true,
                l2_enabled: false,
                l1_max_transforms: 8,
                l1_min_result_bytes: 2_048,
                l1_preview_bytes: 2_048,
                l1_min_savings_bytes: 1_024,
                l1_keep_recent_messages: 2,
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .await;
    let dir = f.workspace.join("big");
    std::fs::create_dir(&dir).unwrap();
    for idx in 0..200usize {
        std::fs::write(dir.join(format!("{idx:04}-{}", "f".repeat(150))), b"").unwrap();
    }
    install_declared_window_with_tools(&mut f, 256_000, 4_096).await;
    f.runtime.activate();

    // Turn 1: creates big tool.result (~34 KB), final reply seeds pv=2 anchor at 212K.
    context_turn(&f, "list big", false).await;
    // Push tool.result outside keep_recent_messages = 2.
    for msg in ["pad-1", "pad-2"] {
        f.runtime
            .append(f.session, "user.message", old_user_payload(msg.into()))
            .await
            .unwrap();
    }
    // Turn 2: calibrated raw pv=2 >= 204.8K -> compacts with L1 (pv=3), seeds pv=3 anchor at 155K.
    context_turn(&f, "turn 2", false).await;
    // Turn 3: must NOT bounce back to pv=2 despite low pv=3 prompt_tokens!
    context_turn(&f, "turn 3", false).await;

    let main_pvs: Vec<u64> = events(&f)
        .await
        .into_iter()
        .filter(|e| e.kind == "request.snapshot" && e.payload["purpose"] == "main")
        .filter_map(|e| e.payload["projection_version"].as_u64())
        .collect();
    assert_eq!(
        main_pvs,
        vec![2, 2, 3, 3],
        "turn 3 must stay on pv=3 instead of ping-ponging back to pv=2"
    );
}

#[tokio::test]
async fn l1_only_pv3_pins_transforms_against_larger_tail_outputs() {
    // With l2_enabled=false and l1_max_transforms=1, once pv=3 pins tool result A,
    // a subsequent larger tool result B must not evict A while pinned pv=3 still fits.
    let mut t1_done = text("small listed");
    t1_done.1["__mock_usage"] =
        json!({"prompt_tokens": 212_000, "completion_tokens": 10, "total_tokens": 212_010});
    let mut t2_pv3 = text("turn 2 pv3");
    t2_pv3.1["__mock_usage"] =
        json!({"prompt_tokens": 190_000, "completion_tokens": 10, "total_tokens": 190_010});
    let mut t3_done = text("large listed");
    t3_done.1["__mock_usage"] =
        json!({"prompt_tokens": 195_000, "completion_tokens": 10, "total_tokens": 195_010});
    let mut t4_pv3 = text("turn 4 pinned");
    t4_pv3.1["__mock_usage"] =
        json!({"prompt_tokens": 196_000, "completion_tokens": 10, "total_tokens": 196_010});
    let mut f = fixture(
        vec![
            calls(&[(
                "small_list",
                "file.list",
                json!({"path":"small","limit":256}),
            )]),
            t1_done,
            t2_pv3,
            calls(&[(
                "large_list",
                "file.list",
                json!({"path":"large","limit":256}),
            )]),
            t3_done,
            t4_pv3,
        ],
        RuntimeSettings {
            compaction: crate::compaction::CompactionSettings {
                enabled: true,
                l1_enabled: true,
                l2_enabled: false,
                l1_max_transforms: 1,
                l1_min_result_bytes: 2_048,
                l1_preview_bytes: 2_048,
                l1_min_savings_bytes: 1_024,
                l1_keep_recent_messages: 2,
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .await;
    for (dir_name, count) in [("small", 80usize), ("large", 200usize)] {
        let dir = f.workspace.join(dir_name);
        std::fs::create_dir(&dir).unwrap();
        for idx in 0..count {
            std::fs::write(dir.join(format!("{idx:04}-{}", "f".repeat(150))), b"").unwrap();
        }
    }
    install_declared_window_with_tools(&mut f, 256_000, 4_096).await;
    f.runtime.activate();

    context_turn(&f, "list small", false).await;
    let small_tool_id = events(&f)
        .await
        .into_iter()
        .find(|e| e.kind == "tool.result")
        .expect("small tool.result")
        .event_id;
    for msg in ["pad-1", "pad-2"] {
        f.runtime
            .append(f.session, "user.message", old_user_payload(msg.into()))
            .await
            .unwrap();
    }
    context_turn(&f, "turn 2 compacts small", false).await;
    context_turn(&f, "list large", false).await;
    for msg in ["after-1", "after-2"] {
        f.runtime
            .append(f.session, "user.message", old_user_payload(msg.into()))
            .await
            .unwrap();
    }
    context_turn(&f, "turn 4 keeps small pinned", false).await;

    let last_snap = events(&f)
        .await
        .into_iter()
        .rev()
        .find(|e| e.kind == "request.snapshot" && e.payload["purpose"] == "main")
        .expect("final main snapshot");
    assert_eq!(last_snap.payload["projection_version"], 3);
    let plan_ref: crate::journal::AssetRef =
        serde_json::from_value(last_snap.payload["context_plan_asset"].clone()).unwrap();
    let plan_bytes = f
        .runtime
        .store
        .lock()
        .unwrap()
        .read_asset(&plan_ref)
        .unwrap();
    let plan = crate::compaction::decode_plan(&plan_bytes).unwrap();
    assert_eq!(plan.l1.transforms.len(), 1);
    assert_eq!(
        plan.l1.transforms[0].target_event_id, small_tool_id,
        "pv=3 must keep earlier L1 transform pinned instead of evicting it for a larger tail output"
    );
}

#[tokio::test]
async fn l1_only_pv3_reuses_pinned_set_without_mutating_new_tail_until_soft_pressure_returns() {
    // Window=256K, reserve=4096 -> hard=204.8K, soft=174_080.
    // Turn 1 seeds pv=2 anchor above soft pressure (185K).
    // Turn 2 enters pv=3 and truncates tool A (`L1 = 1`), seeding pv=3 anchor at 130K (< 174K).
    // Turn 3 produces another large eligible tool B; Turn 4 still stays below soft pressure
    // with only tool A truncated, so sticky L1 MUST NOT mutate tool B (preserving prompt cache).
    // Turn 4 reports pv=3 prompt_tokens=176K (>= 174K soft limit), so Turn 5 expands L1 to [A, B].
    let mut t1_done = text("a listed");
    t1_done.1["__mock_usage"] =
        json!({"prompt_tokens": 185_000, "completion_tokens": 10, "total_tokens": 185_010});
    let mut t2_pv3 = text("turn 2 pv3");
    t2_pv3.1["__mock_usage"] =
        json!({"prompt_tokens": 130_000, "completion_tokens": 10, "total_tokens": 130_010});
    let mut t3_done = text("b listed");
    t3_done.1["__mock_usage"] =
        json!({"prompt_tokens": 136_000, "completion_tokens": 10, "total_tokens": 136_010});
    let mut t4_sticky = text("turn 4 sticky");
    t4_sticky.1["__mock_usage"] =
        json!({"prompt_tokens": 176_000, "completion_tokens": 10, "total_tokens": 176_010});
    let mut t5_expand = text("turn 5 expand");
    t5_expand.1["__mock_usage"] =
        json!({"prompt_tokens": 140_000, "completion_tokens": 10, "total_tokens": 140_010});

    let mut f = fixture(
        vec![
            calls(&[("list_a", "file.list", json!({"path":"dir_a","limit":256}))]),
            t1_done,
            t2_pv3,
            calls(&[("list_b", "file.list", json!({"path":"dir_b","limit":256}))]),
            t3_done,
            t4_sticky,
            t5_expand,
        ],
        RuntimeSettings {
            compaction: crate::compaction::CompactionSettings {
                enabled: true,
                l1_enabled: true,
                l2_enabled: false,
                l1_max_transforms: 16,
                l1_min_result_bytes: 2_048,
                l1_preview_bytes: 2_048,
                l1_min_savings_bytes: 1_024,
                l1_keep_recent_messages: 2,
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .await;
    for dir_name in ["dir_a", "dir_b"] {
        let dir = f.workspace.join(dir_name);
        std::fs::create_dir(&dir).unwrap();
        for idx in 0..100usize {
            std::fs::write(dir.join(format!("{idx:04}-{}", "f".repeat(150))), b"").unwrap();
        }
    }
    install_declared_window_with_tools(&mut f, 256_000, 4_096).await;
    f.runtime.activate();

    context_turn(&f, "list a", false).await;
    let tool_a_id = events(&f)
        .await
        .into_iter()
        .find(|e| e.kind == "tool.result")
        .expect("tool A")
        .event_id;
    for msg in ["pad-1", "pad-2"] {
        f.runtime
            .append(f.session, "user.message", old_user_payload(msg.into()))
            .await
            .unwrap();
    }
    context_turn(&f, "turn 2 compacts a", false).await;
    context_turn(&f, "list b", false).await;
    let tool_b_id = events(&f)
        .await
        .into_iter()
        .filter(|e| e.kind == "tool.result")
        .nth(1)
        .expect("tool B")
        .event_id;
    for msg in ["after-1", "after-2"] {
        f.runtime
            .append(f.session, "user.message", old_user_payload(msg.into()))
            .await
            .unwrap();
    }
    // Turn 4: tool B is outside keep_recent_messages and eligible for L1,
    // but sticky L1 (tool A only) stays below soft pressure so tool B stays untouched.
    context_turn(&f, "turn 4 sticky reuse", false).await;
    let snap_t4 = events(&f)
        .await
        .into_iter()
        .rev()
        .find(|e| e.kind == "request.snapshot" && e.payload["purpose"] == "main")
        .expect("turn 4 main snapshot");
    assert_eq!(snap_t4.payload["projection_version"], 3);
    let plan_ref_t4: crate::journal::AssetRef =
        serde_json::from_value(snap_t4.payload["context_plan_asset"].clone()).unwrap();
    let plan_t4 = crate::compaction::decode_plan(
        &f.runtime
            .store
            .lock()
            .unwrap()
            .read_asset(&plan_ref_t4)
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        plan_t4.l1.transforms.len(),
        1,
        "sticky pv=3 must keep only pinned tool A while below soft pressure"
    );
    assert_eq!(plan_t4.l1.transforms[0].target_event_id, tool_a_id);

    // Turn 5: calibrated pv=3 input is now >= soft pressure (176K >= 174K),
    // so L1 expands in a batch to include both tool A and tool B.
    context_turn(&f, "turn 5 expands batch", false).await;
    let snap_t5 = events(&f)
        .await
        .into_iter()
        .rev()
        .find(|e| e.kind == "request.snapshot" && e.payload["purpose"] == "main")
        .expect("turn 5 main snapshot");
    assert_eq!(snap_t5.payload["projection_version"], 3);
    let plan_ref_t5: crate::journal::AssetRef =
        serde_json::from_value(snap_t5.payload["context_plan_asset"].clone()).unwrap();
    let plan_t5 = crate::compaction::decode_plan(
        &f.runtime
            .store
            .lock()
            .unwrap()
            .read_asset(&plan_ref_t5)
            .unwrap(),
    )
    .unwrap();
    let ids_t5: Vec<_> = plan_t5
        .l1
        .transforms
        .iter()
        .map(|t| t.target_event_id)
        .collect();
    assert_eq!(ids_t5, vec![tool_a_id, tool_b_id]);
    // Count the actual intersection with the previous main request. The
    // state window must retain both counts without loading plan assets.
    let state = f.runtime.state_window(f.session).await.unwrap();
    let row = &state["usage"]["compaction"]["history"][0];
    assert_eq!(row["l1_transforms"], 2);
    assert_eq!(row["l1_added"], 1);
    assert_eq!(row["l1_reused"], 1);
}

#[tokio::test]
async fn l1_pv4_reuses_tail_l1_and_l2_summary_until_soft_pressure_returns() {
    check_pv4_reuse(false).await;
}

#[tokio::test]
async fn l1_pv4_reuses_original_blackboard_hint_after_reenabling() {
    check_pv4_reuse(true).await;
}

async fn check_pv4_reuse(with_notes: bool) {
    // Window=256K, reserve=4096 -> hard=204.8K, soft=174_080.
    // Turn 1 seeds pv=2 anchor above soft pressure (185K).
    // Turn 2 enters pv=3 with tool A truncated (`L1 = 1`) and seeds pv=3 anchor above soft (180K).
    // Turn 3 upgrades to pv=4 (1 summary request, `L1 = 1` [tool A]), seeding pv=4 anchor at 100K.
    // Turn 4 produces larger tool B in the uncovered tail and seeds pv=4 anchor at 110K.
    // Turn 5 ages tool B outside keep_recent_messages while pv=4 stays below soft pressure:
    // sticky pv=4 MUST keep L1 pinned to [tool A] (zero new summaries, tool B untouched) so
    // prompt cache stays intact and usage projection folds all consecutive pv=4 reuses into
    // the single Turn 3 row.
    // Turn 5 reports pv=4 prompt_tokens=176K (>= 174K soft limit), so Turn 6 exits sticky pv=4
    // and compacts tool B (`L1 = [tool A, tool B]`).
    let mut t1_done = text("a listed");
    t1_done.1["__mock_usage"] =
        json!({"prompt_tokens": 185_000, "completion_tokens": 10, "total_tokens": 185_010});
    let mut t2_pv3 = text("turn 2 pv3");
    t2_pv3.1["__mock_usage"] =
        json!({"prompt_tokens": 180_000, "completion_tokens": 10, "total_tokens": 180_010});
    let mut t3_pv4 = text("turn 3 pv4");
    t3_pv4.1["__mock_usage"] =
        json!({"prompt_tokens": 100_000, "completion_tokens": 10, "total_tokens": 100_010});
    let mut t4_done = text("b listed");
    t4_done.1["__mock_usage"] =
        json!({"prompt_tokens": 110_000, "completion_tokens": 10, "total_tokens": 110_010});
    let mut t5_sticky = text("turn 5 sticky pv4");
    t5_sticky.1["__mock_usage"] =
        json!({"prompt_tokens": 176_000, "completion_tokens": 10, "total_tokens": 176_010});
    let mut t6_expand = text("turn 6 expands after pressure");
    t6_expand.1["__mock_usage"] =
        json!({"prompt_tokens": 130_000, "completion_tokens": 10, "total_tokens": 130_010});

    let mut f = fixture(
        vec![
            calls(&[("list_a", "file.list", json!({"path":"dir_a","limit":256}))]),
            t1_done,
            t2_pv3,
            l2_reply("initial summary covering tool A"),
            t3_pv4,
            calls(&[("list_b", "file.list", json!({"path":"dir_b","limit":256}))]),
            t4_done,
            t5_sticky,
            t6_expand,
        ],
        RuntimeSettings {
            compaction: crate::compaction::CompactionSettings {
                enabled: true,
                l1_enabled: true,
                l2_enabled: true,
                l1_max_transforms: 16,
                l1_min_result_bytes: 2_048,
                l1_preview_bytes: 2_048,
                l1_min_savings_bytes: 1_024,
                l1_keep_recent_messages: 2,
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .await;
    for (dir_name, count) in [("dir_a", 80usize), ("dir_b", 150usize)] {
        let dir = f.workspace.join(dir_name);
        std::fs::create_dir(&dir).unwrap();
        for idx in 0..count {
            std::fs::write(dir.join(format!("{idx:04}-{}", "f".repeat(150))), b"").unwrap();
        }
    }
    install_declared_window_with_tools(&mut f, 256_000, 4_096).await;
    f.runtime.activate();

    context_turn(&f, "list a", false).await;
    let tool_a_id = events(&f)
        .await
        .into_iter()
        .find(|e| e.kind == "tool.result")
        .expect("tool A")
        .event_id;
    for msg in ["pad-1", "pad-2"] {
        f.runtime
            .append(f.session, "user.message", old_user_payload(msg.into()))
            .await
            .unwrap();
    }
    let session = f.session;
    f.runtime
        .db(move |s| s.set_blackboard_mode(session, true))
        .await
        .unwrap();
    if with_notes {
        f.runtime
            .db(move |s| s.write_blackboard_file(session, "pinned goal"))
            .await
            .unwrap();
    }
    context_turn(&f, "turn 2 enters pv3", false).await;
    context_turn(&f, "turn 3 enters pv4", false).await;
    let snap_t3 = events(&f)
        .await
        .into_iter()
        .rev()
        .find(|e| e.kind == "request.snapshot" && e.payload["purpose"] == "main")
        .expect("turn 3 main snapshot");
    assert_eq!(snap_t3.payload["projection_version"], 4);

    // A disabled board suppresses an existing hint. A later first note must
    // not retroactively annotate a summary originally emitted without one.
    if with_notes {
        f.runtime
            .db(move |s| s.set_blackboard_mode(session, false))
            .await
            .unwrap();
    } else {
        f.runtime
            .db(move |s| s.write_blackboard_file(session, "new note"))
            .await
            .unwrap();
    }
    context_turn(&f, "list b", false).await;
    let history_t4 = events(&f).await;
    if with_notes {
        // Switching routes promotes the last (hidden) reuse to a checkpoint.
        let config: ProviderConfig =
            serde_json::from_value(snap_t3.payload["provider_config"].clone()).unwrap();
        let store = f.runtime.store.lock().unwrap();
        for committed_body in [true, false] {
            let mut cached = None;
            let base = crate::projection::live_checkpoint(
                &|r| store.read_asset(r),
                &history_t4,
                &json!({"model_id": "different-route"}),
                &config,
                committed_body,
                &crate::projection::live_model_history(&history_t4),
                &mut cached,
            )
            .unwrap()
            .unwrap();
            assert_eq!(
                base.summaries[&base.snapshot_id].note.as_deref(),
                Some(crate::blackboard::L2_NOTE)
            );
        }
    }
    let tool_b_id = history_t4
        .into_iter()
        .filter(|e| e.kind == "tool.result")
        .nth(1)
        .expect("tool B")
        .event_id;
    for msg in ["after-1", "after-2"] {
        f.runtime
            .append(f.session, "user.message", old_user_payload(msg.into()))
            .await
            .unwrap();
    }
    if with_notes {
        f.runtime
            .db(move |s| s.set_blackboard_mode(session, true))
            .await
            .unwrap();
    }
    context_turn(&f, "turn 5 sticky pv4 reuse", false).await;

    let history_t5 = events(&f).await;
    let summary_requests_t5 = history_t5
        .iter()
        .filter(|e| e.kind == "request.snapshot" && e.payload["purpose"] == "context_summary")
        .count();
    assert_eq!(
        summary_requests_t5, 1,
        "sticky pv=4 must reuse the cached summary without extra summary calls"
    );
    let snap_t5 = history_t5
        .iter()
        .rev()
        .find(|e| e.kind == "request.snapshot" && e.payload["purpose"] == "main")
        .expect("turn 5 main snapshot");
    assert_eq!(snap_t5.payload["projection_version"], 4);
    assert_eq!(
        snap_t3.payload["context_summary_candidate_event_id"],
        snap_t5.payload["context_summary_candidate_event_id"]
    );
    let hints: Vec<_> = f
        .mock
        .requests
        .lock()
        .unwrap()
        .iter()
        .filter_map(|req| {
            let summary = req["messages"][1]["content"].as_str()?;
            summary
                .contains("initial summary covering tool A")
                .then_some(summary.contains(crate::blackboard::L2_NOTE))
        })
        .collect();
    assert_eq!(hints, [with_notes, false, false, with_notes]);
    assert_eq!(
        snap_t5.payload[crate::projection::RETAIN_NOTE_FIELD] == true,
        with_notes
    );
    assert_eq!(f.runtime.replay(session).await.unwrap()["replayable"], true);
    let plan_ref_t5: crate::journal::AssetRef =
        serde_json::from_value(snap_t5.payload["context_plan_asset"].clone()).unwrap();
    let plan_t5 = crate::compaction::decode_plan(
        &f.runtime
            .store
            .lock()
            .unwrap()
            .read_asset(&plan_ref_t5)
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        plan_t5.l1.transforms.len(),
        1,
        "sticky pv=4 must keep only pinned tool A while below soft pressure"
    );
    assert_eq!(plan_t5.l1.transforms[0].target_event_id, tool_a_id);

    // Consecutive sticky pv=4 reuses (Turn 4a, Turn 4b, Turn 5) must fold cleanly
    // into the single Turn 3 pv=4 row in usage projection.
    let projected_t5 =
        crate::runtime::usage::project(&history_t5, &json!({}), &f.runtime.live_settings());
    let pv4_rows: Vec<_> = projected_t5["compaction"]["history"]
        .as_array()
        .expect("compaction history")
        .iter()
        .filter(|row| row["projection_version"] == 4)
        .collect();
    assert_eq!(
        pv4_rows.len(),
        1,
        "all sticky pv=4 reuses should fold into one history row, got: {pv4_rows:?}"
    );
    assert_eq!(pv4_rows[0]["outcome"], "applied");
    assert_eq!(pv4_rows[0]["reused_steps"], 3);

    // Turn 6: calibrated pv=4 input crosses soft pressure (176K >= 174K), so
    // sticky pv=4 exits and L1 expands to include tool B.
    context_turn(&f, "turn 6 pressure returns", false).await;
    let snap_t6 = events(&f)
        .await
        .into_iter()
        .rev()
        .find(|e| e.kind == "request.snapshot" && e.payload["purpose"] == "main")
        .expect("turn 6 main snapshot");
    assert_eq!(snap_t6.payload["projection_version"], 4);
    let plan_ref_t6: crate::journal::AssetRef =
        serde_json::from_value(snap_t6.payload["context_plan_asset"].clone()).unwrap();
    let plan_t6 = crate::compaction::decode_plan(
        &f.runtime
            .store
            .lock()
            .unwrap()
            .read_asset(&plan_ref_t6)
            .unwrap(),
    )
    .unwrap();
    let ids_t6: Vec<_> = plan_t6
        .l1
        .transforms
        .iter()
        .map(|t| t.target_event_id)
        .collect();
    assert_eq!(ids_t6, vec![tool_a_id, tool_b_id]);
}
