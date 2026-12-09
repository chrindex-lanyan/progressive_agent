use super::*;

const WINDOW: u32 = 256_000;
const QUOTES: usize = 280_000;

fn req_tokens(request: &Value) -> usize {
    crate::compaction::estimate_script_tokens(&encode(request).unwrap()) as usize
}

async fn summary_window_fixture(replies: Vec<(u16, Value)>) -> Fixture {
    let mut f = fixture(
        replies,
        RuntimeSettings {
            max_requests: 2,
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
    let f = summary_window_fixture(vec![text("raw reply")]).await;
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
            f.runtime.request_compact(f.session).await.unwrap()["queued"],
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
async fn local_summary_wire_over_window_falls_back_to_raw_without_pausing() {
    let f = locally_oversized_summary("short protected tail".into(), true).await;
    assert!(!controls(&f).await.budget_exhausted);
    let history = assert_no_summary_admission(&f, 1).await;
    let failed = history
        .iter()
        .find(|event| {
            event.kind == "audit.note" && event.payload["action"] == "manual_compact_failed"
        })
        .expect("the optional summary failed before a request was sent");
    assert_eq!(failed.payload["reason"], "l2_summary_request_invalid");
    assert_eq!(failed.payload["detail"]["l2"]["stage"], "snapshot");
    let snapshots: Vec<_> = history
        .iter()
        .filter(|event| event.kind == "request.snapshot")
        .collect();
    assert_eq!(snapshots.len(), 1);
    assert_eq!(snapshots[0].payload["purpose"], "main");
    assert!(history.iter().any(|event| event.kind == "model.response"
        && event.payload["message"]["content"] == "raw reply"));
    let requests = f.mock.requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert!(req_tokens(&requests[0]) + 256 <= WINDOW as usize);
    let original = "\"".repeat(QUOTES);
    assert!(
        requests[0]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|message| {
                message["role"] == "user"
                    && message["content"]
                        .as_str()
                        .is_some_and(|text| text.contains(&original))
            })
    );
}

#[tokio::test]
async fn local_summary_and_raw_wire_over_window_explicitly_fail_and_pause() {
    let f = locally_oversized_summary("x".repeat(520_000), false).await;
    assert!(controls(&f).await.budget_exhausted);
    let history = assert_no_summary_admission(&f, 0).await;
    assert!(f.mock.requests.lock().unwrap().is_empty());
    assert!(!history.iter().any(|event| event.kind == "request.snapshot"));
    let blocked = history
        .iter()
        .find(|event| event.kind == "audit.note" && event.payload["action"] == "context_blocked")
        .expect("the raw window gate is recorded after the optional summary failed");
    assert_eq!(blocked.payload["gate"], "window");
    assert_eq!(blocked.payload["reason"], "l2_summary_request_invalid");
    let detail = &blocked.payload["detail"];
    assert_eq!(detail["l2"]["stage"], "snapshot");
    assert!(detail["before_body_bytes"].as_u64().unwrap() + 256 > u64::from(WINDOW));
    assert!(history.iter().any(|event| event.kind == "run.finished"
        && event.payload["status"] == "failed"
        && event.payload["reason"] == "context_window_exceeded"));
}

#[tokio::test]
async fn local_summary_wire_over_window_shrinks_to_the_longest_fitting_prefix() {
    let f = summary_window_fixture(vec![
        l2_reply("shortened prefix"),
        text("first main"),
        text("reused main"),
    ])
    .await;
    let quotes = "\"".repeat(QUOTES);
    // Three old entries fit the canonical input bound; the quote-heavy third
    // entry overruns the provider window when the input JSON is escaped again.
    for content in [
        "a".repeat(40_000),
        "b".repeat(35_000),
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

    let mut settings = f.runtime.live_settings();
    settings.max_requests = 1;
    f.runtime.install_runtime_settings(settings);
    context_turn(&f, "use the same bounded summary", true).await;
    assert!(!controls(&f).await.budget_exhausted);
    let history = events(&f).await;
    let reused = context_events(&history, "context.summary").last().unwrap();
    assert_eq!(reused.payload["reused"], true);
    assert_eq!(
        reused.payload["candidate_event_id"],
        summary.payload["candidate_event_id"]
    );
    {
        let requests = f.mock.requests.lock().unwrap();
        assert_eq!(requests.len(), 3, "one summary and two main requests");
        assert!(requests[0]["tools"].is_null());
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
        "a".repeat(600_000),
        "b".repeat(280_000),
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
    context_turn(&f, &"中".repeat(42_000), false).await;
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
        assert_eq!(entries[0]["message"]["content"], "b".repeat(280_000));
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

async fn l2_extension_retry_fixture(
    replies: Vec<(u16, Value)>,
    sizes: &[usize],
    max_requests: u32,
) -> Fixture {
    let f = deepseek_fixture_cjk_tokens(replies, None, sizes).await;
    let mut settings = f.runtime.live_settings();
    settings.max_requests = max_requests;
    f.runtime.install_runtime_settings(settings);
    f
}

#[tokio::test]
async fn ctx04_strict_overflow_spends_one_extension_and_grows_coverage() {
    let f = l2_extension_retry_fixture(
        vec![
            l2_reply("first narrow"),
            l2_reply("second wider"),
            text("main after extension"),
        ],
        &[180_000, 140_000, 260_000, 1_000, 1_000],
        3,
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
        assert_eq!(entries[0]["message"]["content"], "乙".repeat(140_000));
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
async fn ctx04_max_requests_two_sends_one_summary_without_an_extension() {
    let f = l2_extension_retry_fixture(
        vec![l2_reply("first narrow"), text("unused")],
        &[180_000, 140_000, 260_000, 1_000, 1_000],
        2,
    )
    .await;
    context_turn(&f, "budget forbids extension", false).await;
    assert!(controls(&f).await.budget_exhausted);
    assert_eq!(f.mock.requests.lock().unwrap().len(), 1);

    let history = events(&f).await;
    assert_eq!(
        context_events(&history, crate::compaction::L2_CANDIDATE_EVENT).count(),
        1
    );
    assert_eq!(context_events(&history, "context.summary").count(), 0);
    assert_eq!(
        context_events(&history, "run.finished")
            .last()
            .unwrap()
            .payload["reason"],
        "l2_summary_insufficient"
    );
}

#[tokio::test]
async fn ctx04_no_new_legal_end_keeps_the_first_candidate_for_window_fallback() {
    let f = l2_extension_retry_fixture(
        vec![
            l2_reply("only bounded summary"),
            text("main within provider window"),
        ],
        &[180_000, 298_000, 1_000, 1_000, 1_000],
        3,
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
        &[180_000, 140_000, 158_000, 1_000, 1_000],
        3,
    )
    .await;
    context_turn(&f, "extension output is invalid", false).await;
    assert!(!controls(&f).await.budget_exhausted);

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
        "a".repeat(40_000),
        "b".repeat(35_000),
        "\"".repeat(QUOTES),
        "p".repeat(200_000),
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

const DECLARED_WINDOW: u32 = 300_000;
// With a 300K token window (summary input budget ~893 KiB < 1 MiB journal line),
// each CJK char is 3 UTF-8 bytes and 1 script_v2 token so a single protected tail
// message reaches the exact 1% window fallback band without exceeding the 1 MiB line cap.
const NEAR_TAIL: usize = 300_000;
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
    let f = deepseek_fixture_with_sizes(replies, cap, &[140_000, 130_000]).await;
    f.runtime
        .append(
            f.session,
            "user.message",
            old_user_payload("丙".repeat(tail)),
        )
        .await
        .unwrap();
    f
}

async fn deepseek_fixture_cjk_tokens(
    replies: Vec<(u16, Value)>,
    cap: Option<usize>,
    token_sizes: &[usize],
) -> Fixture {
    let f = deepseek_fixture_with_sizes(replies, cap, &[]).await;
    for (index, &size) in token_sizes.iter().enumerate() {
        let marker = CJK_MARKERS[index % CJK_MARKERS.len()];
        let content: String = std::iter::repeat_n(marker, size).collect();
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
            max_requests: 2,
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
            f.runtime.request_compact(f.session).await.unwrap()["queued"],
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

fn check_frozen_export(f: &Fixture) {
    let built = crate::bundle::build_export(
        &f.runtime.store.lock().unwrap(),
        f.session,
        crate::bundle::ExportOptions::default(),
        &CancellationToken::new(),
    )
    .unwrap();
    let verified = crate::bundle::verify_bundle(&built.bytes).unwrap();
    assert_eq!(verified["verified"], true);
    assert_eq!(verified["replay"]["replayable"], true);
    assert!(
        verified["replay"]["requests"]
            .as_array()
            .unwrap()
            .iter()
            .all(|row| row["matches"] == true)
    );
}

async fn start_with_context_window_failure(f: &Fixture, operation: Uuid) {
    let mut settings = f.runtime.live_settings();
    settings.compaction.enabled = false;
    f.runtime.install_runtime_settings(settings);
    f.runtime
        .submit(
            f.session,
            operation,
            "queued before context recovery".into(),
        )
        .await
        .unwrap();
    done(f).await;
    assert!(controls(f).await.budget_exhausted);
    assert!(f.mock.requests.lock().unwrap().is_empty());
    assert_eq!(
        context_events(&events(f).await, "run.finished")
            .last()
            .unwrap()
            .payload["reason"],
        "context_window_exceeded"
    );
}

fn enable_compaction(f: &Fixture) {
    let mut settings = f.runtime.live_settings();
    settings.compaction.enabled = true;
    f.runtime.install_runtime_settings(settings);
}

async fn assert_context_recovery(f: &Fixture, next_input: Option<&str>) {
    done(f).await;
    assert!(!controls(f).await.budget_exhausted);
    {
        let requests = f.mock.requests.lock().unwrap();
        assert_eq!(requests.len(), 2, "summary then main, with no extra retry");
        assert!(requests[0]["tools"].is_null());
        assert!(req_tokens(&requests[1]) + 256 <= DECLARED_WINDOW as usize);
        let messages = requests[1]["messages"].as_array().unwrap();
        assert!(messages.iter().any(|message| {
            message["role"] == "assistant"
                && message["content"]
                    .as_str()
                    .is_some_and(|text| text.contains(crate::compaction::L2_SUMMARY_PREFIX))
        }));
        for expected in std::iter::once("queued before context recovery").chain(next_input) {
            assert!(messages.iter().any(|message| {
                message["role"] == "user"
                    && message["content"]
                        .as_str()
                        .is_some_and(|text| text.contains(expected))
            }));
        }
    }
    let history = events(f).await;
    let finished: Vec<_> = context_events(&history, "run.finished").collect();
    assert_eq!(finished.len(), 2);
    assert_eq!(finished[0].payload["reason"], "context_window_exceeded");
    assert_eq!(finished[1].payload["status"], "completed");
    let summary = context_events(&history, "context.summary").next().unwrap();
    assert_eq!(summary.payload["mode"], "automatic");
    let first_covered = summary.payload["covered_event_ids"][0].as_str().unwrap();
    assert!(history.iter().any(|event| {
        event.kind == "user.message" && event.event_id.to_string() == first_covered
    }));
    let snapshots: Vec<_> = context_events(&history, "request.snapshot").collect();
    assert_eq!(snapshots.len(), 2);
    assert_eq!(snapshots[0].payload["purpose"], "context_summary");
    assert_eq!(snapshots[1].payload["purpose"], "main");
    assert_eq!(
        snapshots[1].payload["input_ids"].as_array().unwrap().len(),
        1 + usize::from(next_input.is_some())
    );
    check_frozen_export(f);
}

#[tokio::test]
async fn a_skill_change_after_summary_admission_leaves_input_pending_without_resending() {
    let f = deepseek_fixture(
        vec![l2_reply("one summary")],
        None,
        Some(NEAR_TAIL - 20_000),
    )
    .await;
    enable_compaction(&f);
    let gate = Arc::new(ModelAdmissionGate {
        entered: Notify::new(),
        release: Notify::new(),
    });
    *f.runtime.model_admission_gate.lock().unwrap() = Some(gate.clone());
    submit(&f).await;
    tokio::time::timeout(Duration::from_secs(10), gate.entered.notified())
        .await
        .unwrap();
    let events_before_clear = events(&f).await;
    assert_eq!(
        context_events(&events_before_clear, "request.snapshot")
            .last()
            .unwrap()
            .payload["purpose"],
        "context_summary"
    );
    f.runtime.select_skill(f.session, None).await.unwrap();
    *f.runtime.model_admission_gate.lock().unwrap() = None;
    gate.release.notify_one();
    done(&f).await;

    let history = events(&f).await;
    assert_eq!(context_events(&history, "request.snapshot").count(), 1);
    let finished: Vec<_> = context_events(&history, "run.finished").collect();
    assert_eq!(finished.len(), 1);
    assert_eq!(finished[0].payload["reason"], "skill_selection_changed");
    let session = f.session;
    assert_eq!(
        f.runtime
            .db(move |store| store.pending_inputs(session))
            .await
            .unwrap()
            .len(),
        1
    );
    assert_eq!(f.mock.requests.lock().unwrap().len(), 1);
    assert!(!controls(&f).await.needs_review);
}

#[tokio::test]
async fn ctx02_resume_without_reset_compacts_a_window_block_after_restart() {
    let mut f = deepseek_fixture(
        vec![l2_reply("summary after explicit resume"), text("resumed")],
        None,
        Some(NEAR_TAIL - 20_000),
    )
    .await;
    start_with_context_window_failure(&f, Uuid::new_v4()).await;
    enable_compaction(&f);
    install_declared_deepseek(&mut f, 128).await;
    f.runtime.activate();
    done(&f).await;
    assert!(controls(&f).await.budget_exhausted);
    assert!(
        f.mock.requests.lock().unwrap().is_empty(),
        "startup is not a retry"
    );
    f.runtime.resume(f.session, false).await.unwrap();
    assert_context_recovery(&f, None).await;
}

#[tokio::test]
async fn ctx02_new_user_input_retries_window_compaction_but_duplicate_does_not() {
    let f = deepseek_fixture(
        vec![l2_reply("summary after a new message"), text("resumed")],
        None,
        Some(NEAR_TAIL - 20_000),
    )
    .await;
    let operation = Uuid::new_v4();
    start_with_context_window_failure(&f, operation).await;
    enable_compaction(&f);
    f.runtime
        .submit(
            f.session,
            operation,
            "queued before context recovery".into(),
        )
        .await
        .unwrap();
    done(&f).await;
    assert!(controls(&f).await.budget_exhausted);
    assert!(f.mock.requests.lock().unwrap().is_empty());
    context_turn(&f, "new human input", false).await;
    assert_context_recovery(&f, Some("new human input")).await;
}

#[tokio::test]
async fn ctx02_user_input_during_window_failure_is_not_left_queued() {
    let f = deepseek_fixture(
        vec![l2_reply("summary after a racing message"), text("resumed")],
        None,
        Some(NEAR_TAIL - 20_000),
    )
    .await;
    let mut settings = f.runtime.live_settings();
    settings.compaction.enabled = false;
    f.runtime.install_runtime_settings(settings);
    let gate = Arc::new(InputBatchGate {
        entered: tokio::sync::Notify::new(),
        release: tokio::sync::Notify::new(),
    });
    *f.runtime.input_batch_gate.lock().unwrap() = Some(gate.clone());
    f.runtime
        .submit(
            f.session,
            Uuid::new_v4(),
            "queued before context recovery".into(),
        )
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), gate.entered.notified())
        .await
        .unwrap();
    *f.runtime.input_batch_gate.lock().unwrap() = None;
    enable_compaction(&f);
    f.runtime
        .submit(f.session, Uuid::new_v4(), "new human input".into())
        .await
        .unwrap();
    gate.release.notify_one();
    assert_context_recovery(&f, Some("new human input")).await;
}

#[tokio::test]
async fn ctx02_new_input_does_not_override_a_user_stop() {
    let f = deepseek_fixture(
        vec![l2_reply("summary after explicit stop"), text("resumed")],
        None,
        Some(NEAR_TAIL - 20_000),
    )
    .await;
    start_with_context_window_failure(&f, Uuid::new_v4()).await;
    f.runtime
        .stop(f.session, StopMode::Immediate)
        .await
        .unwrap();
    enable_compaction(&f);
    context_turn(&f, "new human input", false).await;
    let stopped = controls(&f).await;
    assert!(stopped.user_stopped && stopped.budget_exhausted);
    assert!(f.mock.requests.lock().unwrap().is_empty());
    f.runtime.resume(f.session, false).await.unwrap();
    assert_context_recovery(&f, Some("new human input")).await;
}

#[tokio::test]
async fn ctx02_insufficient_summary_pauses_again_without_looping() {
    let f = deepseek_fixture(
        vec![l2_reply("bounded summary is not enough")],
        None,
        Some(NEAR_TAIL + 10_000),
    )
    .await;
    start_with_context_window_failure(&f, Uuid::new_v4()).await;
    enable_compaction(&f);
    context_turn(&f, "new human input", false).await;
    assert!(controls(&f).await.budget_exhausted);
    assert_eq!(f.mock.requests.lock().unwrap().len(), 1);
    let history = events(&f).await;
    let finished: Vec<_> = context_events(&history, "run.finished").collect();
    assert_eq!(finished.len(), 2);
    assert_eq!(finished[1].payload["reason"], "l2_summary_insufficient");
    assert_eq!(context_events(&history, "context.summary").count(), 0);
    assert_eq!(context_events(&history, "request.snapshot").count(), 1);
}

#[tokio::test]
async fn ctx03_fixed_prefix_grows_after_reuse_and_restart_without_relaxing_the_gate() {
    let mut f = deepseek_fixture_with_sizes(
        vec![
            l2_reply("first bounded summary"),
            text("main one"),
            text("main two"),
            l2_reply("expanded bounded summary"),
            text("main three"),
            text("main four"),
            text("main five"),
        ],
        None,
        &[140_000, 130_000],
    )
    .await;
    install_declared_window(&mut f, 300_000, 128).await;
    f.runtime
        .append(
            f.session,
            "user.message",
            old_user_payload("丙".repeat(280_000)),
        )
        .await
        .unwrap();
    f.runtime.activate();
    context_turn(&f, "first", false).await;
    context_turn(&f, "second", false).await;
    assert!(!controls(&f).await.budget_exhausted);
    assert_eq!(f.mock.requests.lock().unwrap().len(), 3);

    // A new transport still needs to make its own summary call. It can use the
    // validated result of the previous call as historical input, not authority.
    // The wider summary budget lets that call cover the remaining old prefix
    // instead of stopping at the former 256 KiB boundary.
    install_declared_window(&mut f, 300_000, 128).await;
    f.runtime.activate();
    context_turn(&f, &"x".repeat(100_000), false).await;
    assert!(!controls(&f).await.budget_exhausted, "coverage must grow");
    context_turn(&f, &"y".repeat(48_000), false).await;
    context_turn(&f, &"z".repeat(48_000), false).await;
    assert!(!controls(&f).await.budget_exhausted);

    let history = events(&f).await;
    let summaries: Vec<_> = context_events(&history, "context.summary").collect();
    assert_eq!(summaries.len(), 5);
    assert_eq!(
        summaries
            .iter()
            .map(|e| e.payload["covered_count"].as_u64().unwrap())
            .collect::<Vec<_>>(),
        [2, 2, 6, 6, 6],
    );
    assert!(summaries[3..].iter().all(|e| e.payload["reused"] == true));
    assert!(history.iter().any(|event| {
        event.kind == "user.message"
            && event.payload["message"]["content"]
                .as_str()
                .is_some_and(|s| s.len() == 140_000)
    }));
    {
        let requests = f.mock.requests.lock().unwrap();
        assert_eq!(requests.len(), 7, "two summaries and five mains");
        let summary_messages = requests[3]["messages"].as_array().unwrap();
        let input = summary_messages.last().unwrap()["content"]
            .as_str()
            .unwrap();
        let data: Value = serde_json::from_str(input.split_once('\n').unwrap().1).unwrap();
        assert!(
            data["prior_summary"]
                .as_str()
                .unwrap()
                .contains("first bounded summary")
        );
        // The restart summary extends the first two messages with c plus the
        // intervening turn messages, all in one wider-budget request.
        assert_eq!(data["messages"].as_array().unwrap().len(), 4);
        assert_eq!(
            data["messages"][0]["message"]["content"]
                .as_str()
                .unwrap()
                .len(),
            280_000 * "丙".len()
        );
        assert!(req_tokens(&requests[4]) + 256 <= 300_000);
    }
    check_frozen_export(&f);
}

async fn large_budget_prefix_progression(manual: bool) {
    let replies = vec![
        l2_reply("verified old summary"),
        text("seed main"),
        text("next main"),
    ];
    // a alone fits the ~998 KB input budget while a+b crosses it. The b+tail
    // pair still fits the 1M window, so the first summary admits main. With a
    // summary budget this close to the window, the later boundary reuses the
    // validated prefix instead of asking for a second summary.
    let f = deepseek_fixture_cjk_tokens(replies, None, &[240_000, 70_000, 150_000]).await;
    context_turn(&f, "seed the prior summary", true).await;
    context_turn(&f, "keep this latest input", manual).await;
    assert!(!controls(&f).await.budget_exhausted);

    let history = events(&f).await;
    let summaries: Vec<_> = context_events(&history, "context.summary").collect();
    assert_eq!(summaries.len(), 2);
    assert_eq!(summaries[0].payload["covered_count"], 1);
    assert_eq!(summaries[1].payload["covered_count"], 1);
    assert_eq!(summaries[1].payload["reused"], true);
    assert_eq!(
        summaries[1].payload["mode"],
        if manual { "manual" } else { "automatic" }
    );
    assert_eq!(
        summaries[1].payload["candidate_event_id"],
        summaries[0].payload["candidate_event_id"]
    );
    let candidates: Vec<_> =
        context_events(&history, crate::compaction::L2_CANDIDATE_EVENT).collect();
    assert_eq!(candidates.len(), 1, "reuse must not resample the summary");
    let main = context_events(&history, "request.snapshot").last().unwrap();
    assert_eq!(main.payload["purpose"], "main");
    let plan = &main.payload["context_plan_summary"];
    assert_eq!(plan["l2"]["covered"]["count"], 1);
    let before = main.payload["context_estimate_before_tokens"]
        .as_u64()
        .unwrap();
    let after = main.payload["context_estimate_tokens"].as_u64().unwrap();
    assert!(after <= u64::from(DECLARED_WINDOW));
    assert!(after < before);
    assert_eq!(f.mock.requests.lock().unwrap().len(), 3);
    let requests = f.mock.requests.lock().unwrap();
    assert!(requests[2]["messages"].as_array().unwrap().iter().any(|m| {
        m["role"] == "user"
            && m["content"]
                .as_str()
                .is_some_and(|s| s.contains("keep this latest input"))
    }));
    drop(requests);
    check_frozen_export(&f);
}

#[tokio::test]
async fn ctx03_large_budget_manual_compact_reuses_its_prefix() {
    large_budget_prefix_progression(true).await;
}

#[tokio::test]
async fn ctx03_large_budget_soft_pressure_reuses_its_prefix() {
    large_budget_prefix_progression(false).await;
}

#[tokio::test]
async fn ctx03_one_mib_budget_summary_input_exceeds_the_old_cap() {
    let f = deepseek_fixture_with_sizes(
        vec![l2_reply("wide summary"), text("main after wide summary")],
        None,
        &[300_000, 300_000, 100_000],
    )
    .await;
    context_turn(&f, "seed a wide summary", true).await;
    assert!(!controls(&f).await.budget_exhausted);
    let history = events(&f).await;
    let summary = context_events(&history, "context.summary")
        .next()
        .expect("wide summary admitted");
    assert_eq!(summary.payload["covered_count"], 2);
    let requests = f.mock.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert!(encode(&requests[0]).unwrap().len() > 256 * 1024);
    let input = requests[0]["messages"].as_array().unwrap().last().unwrap()["content"]
        .as_str()
        .unwrap();
    let data: Value = serde_json::from_str(input.split_once('\n').unwrap().1).unwrap();
    assert_eq!(data["messages"].as_array().unwrap().len(), 2);
    assert_eq!(
        data["messages"][0]["message"]["content"]
            .as_str()
            .unwrap()
            .len(),
        300_000
    );
    assert_eq!(
        data["messages"][1]["message"]["content"]
            .as_str()
            .unwrap()
            .len(),
        300_000
    );
    drop(requests);
    check_frozen_export(&f);
}

#[tokio::test]
async fn ctx03_full_budget_rebuilds_summary_after_l1_policy_change() {
    const CAP: usize = 245_000;
    let f = fixture(
        vec![
            l2_reply("original prefix"),
            text("seed complete"),
            calls(&[("list", "file.list", json!({"path":"entries","limit":256}))]),
            text("listing complete"),
            l2_reply("newer prefix with truncated listing"),
            text("compressed main"),
            l2_reply("updated prefix with original listing"),
            text("recovered main"),
        ],
        RuntimeSettings {
            max_requests: 2,
            context_budget_tokens: Some(260_000),
            compaction: crate::compaction::CompactionSettings {
                l1_enabled: false,
                l1_keep_recent_messages: 2,
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .await;
    let directory = f.workspace.join("entries");
    std::fs::create_dir(&directory).unwrap();
    for index in 0..256 {
        std::fs::write(
            directory.join(format!("{index:04}-{}", "n".repeat(200))),
            b"",
        )
        .unwrap();
    }
    f.runtime.hydrate(f.session).await.unwrap();
    f.runtime.bind_session_model(f.session).await.unwrap();
    // The 1M budget covers this whole prefix; the listing is large enough to
    // make the later L1 truncation policy observable.
    for content in ["a".repeat(500_000), "b".repeat(200_000), "recent".into()] {
        f.runtime
            .append(f.session, "user.message", old_user_payload(content))
            .await
            .unwrap();
    }
    f.runtime.activate();
    context_turn(&f, "seed", true).await;
    context_turn(&f, "list the local entries", false).await;
    let mut settings = f.runtime.live_settings();
    settings.compaction.l1_enabled = true;
    settings.context_budget_tokens = Some(CAP);
    f.runtime.install_runtime_settings(settings);
    for content in ["c".repeat(60_000), "丙".repeat(222_000)] {
        f.runtime
            .append(f.session, "user.message", old_user_payload(content))
            .await
            .unwrap();
    }
    context_turn(&f, "summarize under the tighter budget", false).await;
    assert!(!controls(&f).await.budget_exhausted);
    let before = events(&f).await;
    let latest = context_events(&before, "request.snapshot").last().unwrap();
    assert_eq!(
        latest.payload["context_plan_summary"]["l1"]["transforms"],
        1
    );
    let candidates: Vec<_> =
        context_events(&before, crate::compaction::L2_CANDIDATE_EVENT).collect();
    assert_eq!(candidates.len(), 2);
    let first = candidates[0].event_id;
    assert!(candidates[0].payload["extension"].is_null());
    assert_eq!(
        candidates[1].payload["extension"]["previous_candidate_id"],
        json!(first)
    );
    assert_eq!(f.mock.requests.lock().unwrap().len(), 6);

    // The newest extension was built against the truncated listing. Turning L1
    // off must skip the incompatible extension and fall back to the earlier
    // direct prefix without exceeding the lowered operator cap.
    let mut settings = f.runtime.live_settings();
    settings.compaction.l1_enabled = false;
    f.runtime.install_runtime_settings(settings);
    context_turn(&f, "continue with the untruncated history", false).await;
    assert!(
        !controls(&f).await.budget_exhausted,
        "an incompatible newest candidate must not hide the usable earlier prefix"
    );
    let after = events(&f).await;
    let latest = context_events(&after, crate::compaction::L2_CANDIDATE_EVENT)
        .last()
        .unwrap();
    assert_ne!(latest.event_id, candidates[1].event_id);
    assert_eq!(
        latest.payload["extension"]["previous_candidate_id"],
        json!(first)
    );
    assert_ne!(
        latest.payload["request_sha256"],
        candidates[1].payload["request_sha256"]
    );
    assert_eq!(
        context_events(&after, "run.finished")
            .last()
            .unwrap()
            .payload["status"],
        "completed"
    );
    {
        let requests = f.mock.requests.lock().unwrap();
        assert_eq!(requests.len(), 8, "one new summary and one main request");
        let tool_entry = |request: &Value| {
            let content = request["messages"].as_array().unwrap().last().unwrap()["content"]
                .as_str()
                .unwrap();
            let input: Value = serde_json::from_str(content.split_once('\n').unwrap().1).unwrap();
            input["messages"]
                .as_array()
                .unwrap()
                .iter()
                .find(|entry| entry["message"]["tool_call_id"] == "list")
                .unwrap()
                .clone()
        };
        let compressed = tool_entry(&requests[4]);
        let original = tool_entry(&requests[6]);
        assert_eq!(compressed["event_id"], original["event_id"]);
        assert!(
            compressed["message"]["content"]
                .as_str()
                .unwrap()
                .starts_with(crate::compaction::TRUNCATION_PREFIX)
        );
        assert!(original["message"]["content"].as_str().unwrap().len() > 50_000);
        for idx in [4, 5, 6, 7] {
            assert!(
                req_tokens(&requests[idx]) + 128 + 256 <= CAP,
                "request {idx} exceeded lowered operator cap"
            );
        }
    }
    check_frozen_export(&f);
}

#[tokio::test]
async fn ctx03_wide_budget_reuses_full_coverage_under_the_explicit_cap() {
    const CAP: usize = 260_000;
    let f = deepseek_fixture(
        vec![
            l2_reply("seed"),
            text("first main"),
            l2_reply("second cut"),
            text("second main"),
            l2_reply("third cut"),
            text("third main"),
            text("fourth main"),
        ],
        Some(CAP),
        None,
    )
    .await;
    for (letter, size) in ['丙', '丁', '戊', '己', '庚', '辛']
        .into_iter()
        .zip([45_000, 45_000, 45_000, 45_000, 42_000, 42_000])
    {
        let content = std::iter::repeat_n(letter, size).collect();
        f.runtime
            .append(f.session, "user.message", old_user_payload(content))
            .await
            .unwrap();
    }
    for input in [
        "first".into(),
        "i".repeat(124_000),
        "j".repeat(124_000),
        "fourth".into(),
    ] {
        context_turn(&f, &input, false).await;
        assert!(!controls(&f).await.budget_exhausted);
    }

    let history = events(&f).await;
    let summaries: Vec<_> = context_events(&history, "context.summary").collect();
    // With the 1M budget the first summary already covers every legal old
    // message. Later boundaries reuse it instead of re-summarizing a smaller
    // prefix under the former 256 KiB ceiling.
    assert_eq!(
        summaries
            .iter()
            .map(|e| e.payload["covered_count"].as_u64().unwrap())
            .collect::<Vec<_>>(),
        [7, 7, 7, 7],
    );
    assert_eq!(summaries.last().unwrap().payload["reused"], true);
    let candidates: Vec<_> =
        context_events(&history, crate::compaction::L2_CANDIDATE_EVENT).collect();
    assert_eq!(candidates.len(), 1);
    assert!(candidates[0].payload["extension"].is_null());
    {
        let requests = f.mock.requests.lock().unwrap();
        assert_eq!(requests.len(), 5, "one summary and four mains");
        for main in [1, 2, 3, 4] {
            assert!(req_tokens(&requests[main]) + 128 + 256 <= CAP);
        }
    }
    check_frozen_export(&f);
}

#[tokio::test]
async fn ctx01_declared_window_fallback_and_identical_cross_turn_reuse() {
    let f = deepseek_fixture(
        vec![l2_reply("same summary"), text("main one"), text("main two")],
        None,
        Some(NEAR_TAIL),
    )
    .await;
    context_turn(&f, "first", false).await;
    assert!(!controls(&f).await.budget_exhausted);
    let requests = f.mock.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 2);
    let actual = req_tokens(&requests[1]);
    assert!(
        actual + 256 > DECLARED_WINDOW as usize,
        "old gate would admit {actual}"
    );
    assert!(
        actual <= 302_616,
        "test must stay inside bounded fallback: {actual}"
    );

    // A cache hit needs no spare slot for an auxiliary request and manual
    // compact does not deliberately resample identical validated input.
    let mut settings = f.runtime.live_settings();
    settings.max_requests = 1;
    f.runtime.install_runtime_settings(settings);
    context_turn(&f, "second", true).await;
    assert!(!controls(&f).await.budget_exhausted);
    assert_eq!(f.mock.requests.lock().unwrap().len(), 3);
    let history = events(&f).await;
    let snapshots: Vec<_> = context_events(&history, "request.snapshot").collect();
    assert_eq!(snapshots.len(), 3);
    assert_eq!(snapshots[0].payload["purpose"], "context_summary");
    assert_eq!(
        snapshots[0].payload["system_context_version"],
        crate::projection::SUMMARY_SYSTEM_CONTEXT_VERSION
    );
    for main in &snapshots[1..] {
        assert_eq!(main.payload["purpose"], "main");
        assert_eq!(main.payload["projection_version"], 4);
        assert_eq!(
            main.payload["context_plan_format_version"],
            crate::compaction::PLAN_FORMAT_VERSION_V7
        );
        assert_eq!(
            main.payload["context_plan_summary"]["admission"],
            "provider_window_fallback"
        );
    }
    assert_ne!(
        snapshots[1].payload["request_sha256"],
        snapshots[2].payload["request_sha256"]
    );
    let candidates: Vec<_> =
        context_events(&history, crate::compaction::L2_CANDIDATE_EVENT).collect();
    assert_eq!(candidates.len(), 1);
    let applications: Vec<_> = context_events(&history, "context.summary").collect();
    assert_eq!(applications.len(), 2);
    assert_eq!(applications[0].payload["reused"], false);
    assert_eq!(applications[1].payload["reused"], true);
    assert_eq!(applications[1].payload["mode"], "manual");
    assert_eq!(
        applications[0].payload["candidate_event_id"],
        applications[1].payload["candidate_event_id"]
    );
    assert_eq!(
        applications[0].payload["covered_event_ids"],
        applications[1].payload["covered_event_ids"]
    );
    assert!(applications[1].payload.get("usage").is_none());
    let responses: Vec<_> = context_events(&history, "model.response").collect();
    assert_eq!(responses.len(), 2);
    assert!(
        responses
            .iter()
            .all(|e| e.payload["purpose"] == "main" && e.payload["usage"]["prompt_tokens"] == 1)
    );
    let usage = f.runtime.state(f.session).await.unwrap()["usage"].clone();
    assert_eq!(usage["cumulative"]["by_purpose"]["context_summary"], 1);
    assert_eq!(usage["cumulative"]["by_purpose"]["main"], 2);
    assert_eq!(usage["compaction"]["summary_requests"], 1);
    assert_eq!(usage["compaction"]["last_summary"]["reused"], true);
    assert_eq!(usage["compaction"]["mode"], "manual");
    check_frozen_export(&f);
}

#[tokio::test]
async fn ctx01_strict_cap_blocks_main_but_the_valid_candidate_survives_retry() {
    let f = deepseek_fixture(
        vec![l2_reply("usable later"), text("main after cap change")],
        Some(DECLARED_WINDOW as usize),
        Some(NEAR_TAIL),
    )
    .await;
    context_turn(&f, "first", false).await;
    assert!(controls(&f).await.budget_exhausted);
    assert_eq!(f.mock.requests.lock().unwrap().len(), 1);
    let history = events(&f).await;
    assert_eq!(
        context_events(&history, "run.finished")
            .last()
            .unwrap()
            .payload["reason"],
        "context_input_budget_exceeded"
    );
    assert_eq!(
        context_events(&history, crate::compaction::L2_CANDIDATE_EVENT).count(),
        1
    );
    assert_eq!(context_events(&history, "context.summary").count(), 0);
    assert!(
        context_events(&history, "request.snapshot")
            .all(|e| e.payload["purpose"] == "context_summary")
    );
    check_frozen_export(&f);

    let mut settings = f.runtime.live_settings();
    settings.max_requests = 1;
    settings.context_budget_tokens = None;
    f.runtime.install_runtime_settings(settings);
    f.runtime.resume(f.session, true).await.unwrap();
    done(&f).await;
    assert!(!controls(&f).await.budget_exhausted);
    assert_eq!(f.mock.requests.lock().unwrap().len(), 2);
    let history = events(&f).await;
    let finished = context_events(&history, "run.finished").last().unwrap();
    assert_eq!(finished.payload["status"], "completed");
    assert_eq!(
        context_events(&history, "context.summary")
            .last()
            .unwrap()
            .payload["reused"],
        true
    );
    check_frozen_export(&f);
}

#[tokio::test]
async fn ctx01_compaction_insufficiency_is_not_a_provider_rejection() {
    let f = deepseek_fixture(vec![l2_reply("not enough")], None, Some(NEAR_TAIL + 10_000)).await;
    context_turn(&f, "wide", false).await;
    assert_eq!(f.mock.requests.lock().unwrap().len(), 1);
    assert!(controls(&f).await.budget_exhausted);
    let history = events(&f).await;
    assert_eq!(
        context_events(&history, "run.finished")
            .last()
            .unwrap()
            .payload["reason"],
        "l2_summary_insufficient"
    );
    assert_eq!(context_events(&history, "model.failed").count(), 0);
    assert_eq!(context_events(&history, "context.summary").count(), 0);
    assert_eq!(
        context_events(&history, crate::compaction::L2_CANDIDATE_EVENT).count(),
        1
    );
}

#[tokio::test]
async fn ctx01_provider_rejection_after_fallback_is_linked_to_the_real_main_attempt() {
    let f = deepseek_fixture(
        vec![l2_reply("summary"), (413, Value::Null)],
        None,
        Some(NEAR_TAIL),
    )
    .await;
    context_turn(&f, "near limit", false).await;
    assert_eq!(f.mock.requests.lock().unwrap().len(), 2);
    assert!(!controls(&f).await.budget_exhausted);
    let history = events(&f).await;
    let failed = context_events(&history, "model.failed").last().unwrap();
    let main = context_events(&history, "request.snapshot").last().unwrap();
    let finished = context_events(&history, "run.finished").last().unwrap();
    assert_eq!(
        main.payload["context_plan_format_version"],
        crate::compaction::PLAN_FORMAT_VERSION_V7
    );
    assert_eq!(failed.payload["snapshot_event_id"], json!(main.event_id));
    assert_eq!(failed.payload["http_status"], 413);
    assert_eq!(finished.payload["reason"], "runtime_step_failed");
    assert_eq!(
        finished.payload["model_failure_attempt_id"],
        failed.payload["attempt_id"]
    );
}

#[tokio::test]
async fn ctx01_different_covered_body_misses_even_when_provider_returns_identical_summary() {
    let f = deepseek_fixture(
        vec![
            l2_reply("same content"),
            text("one"),
            l2_reply("same content"),
            text("two"),
        ],
        None,
        None,
    )
    .await;
    context_turn(&f, "first", true).await;
    context_turn(&f, "second", true).await;
    {
        let requests = f.mock.requests.lock().unwrap();
        assert_eq!(requests.len(), 4);
        assert_ne!(requests[0], requests[2]);
    }
    let history = events(&f).await;
    let applications: Vec<_> = context_events(&history, "context.summary").collect();
    assert_eq!(applications.len(), 2);
    assert_eq!(
        applications[0].payload["summary_asset"],
        applications[1].payload["summary_asset"]
    );
    assert_ne!(
        applications[0].payload["covered_event_ids"],
        applications[1].payload["covered_event_ids"]
    );
    assert!(applications.iter().all(|e| e.payload["reused"] == false));
    check_frozen_export(&f);
}

#[tokio::test]
async fn ctx01_restart_with_same_body_and_selection_does_not_verify_transport_identity() {
    let mut f = deepseek_fixture(
        vec![
            l2_reply("before restart"),
            text("main one"),
            l2_reply("after restart"),
            text("main two"),
        ],
        None,
        Some(NEAR_TAIL),
    )
    .await;
    context_turn(&f, "first", false).await;
    install_declared_deepseek(&mut f, 128).await;
    f.runtime.activate();
    context_turn(&f, "second", false).await;
    {
        let requests = f.mock.requests.lock().unwrap();
        assert_eq!(requests.len(), 4);
        assert_eq!(
            requests[0], requests[2],
            "actual auxiliary bodies remained identical"
        );
    }
    let history = events(&f).await;
    let candidates: Vec<_> =
        context_events(&history, crate::compaction::L2_CANDIDATE_EVENT).collect();
    assert_eq!(candidates.len(), 2);
    assert_eq!(
        candidates[0].payload["request_sha256"],
        candidates[1].payload["request_sha256"]
    );
    assert_ne!(
        candidates[0].payload["transport_instance_id"],
        candidates[1].payload["transport_instance_id"]
    );
    check_frozen_export(&f);
}

#[tokio::test]
async fn ctx01_summary_cache_misses_on_selection_and_generation_config_even_with_same_wire_body() {
    for change_selection in [true, false] {
        let f = deepseek_fixture(
            vec![l2_reply("cached in first turn"), text("main one")],
            None,
            Some(NEAR_TAIL),
        )
        .await;
        context_turn(&f, "first", false).await;
        let (run, mut step) = admission_owner(&f).await;
        step.settings.max_requests = 1;
        // Hold coverage, actual summary body and the materialized transport
        // fixed, but change one non-wire part of the prospective identity.
        if change_selection {
            step.model.selection.model_id = "different-logical-model".into();
        } else {
            step.model.config.idle_timeout_ms += 1;
        }
        let outcome = f
            .runtime
            .snapshot_main(f.session, run, &mut step, Vec::new(), None, None)
            .await;
        assert!(outcome.is_err(), "one remaining slot cannot cover a miss");
        let history = events(&f).await;
        let blocked = context_events(&history, "audit.note")
            .find(|e| e.payload["action"] == "context_blocked")
            .unwrap();
        assert_eq!(blocked.payload["reason"], "l2_request_budget_reserved");
        assert_eq!(f.mock.requests.lock().unwrap().len(), 2);
    }
}

#[tokio::test]
async fn ctx05_256k_window_with_64k_output_never_sends_an_oversized_request() {
    let mut f = summary_window_fixture(vec![text("small-window reply")]).await;
    install_declared_window(&mut f, 256_000, 64_000).await;
    f.runtime.activate();
    // 210K UTF-8 bytes: the old byte-only gate allowed this under a 256K
    // window, while 210K + 64K output already exceeds the provider window.
    f.runtime
        .append(
            f.session,
            "user.message",
            old_user_payload("中".repeat(200_000)),
        )
        .await
        .unwrap();
    context_turn(&f, "small window input", false).await;
    {
        let requests = f.mock.requests.lock().unwrap();
        for request in requests.iter() {
            let body = req_tokens(request);
            assert!(
                body.saturating_add(64_000).saturating_add(256) <= 256_000,
                "oversized provider request: {} tokens",
                body
            );
        }
    }
    assert!(controls(&f).await.budget_exhausted);
    assert!(
        f.mock.requests.lock().unwrap().is_empty(),
        "protected 210K CJK history must fail locally without sending"
    );
    let history = events(&f).await;
    assert_eq!(
        context_events(&history, "run.finished")
            .last()
            .unwrap()
            .payload["reason"],
        "context_window_exceeded"
    );
}

#[tokio::test]
async fn ctx05_500k_64k_compacts_and_admits_a_main_request() {
    let mut f = summary_window_fixture(vec![
        l2_reply("mid-window summary"),
        text("main after 500k summary"),
    ])
    .await;
    install_declared_window(&mut f, 500_000, 64_000).await;
    for content in [
        "a".repeat(720_000),
        "b".repeat(680_000),
        "c".repeat(560_000),
        "recent one".into(),
        "recent two".into(),
    ] {
        f.runtime
            .append(f.session, "user.message", old_user_payload(content))
            .await
            .unwrap();
    }
    f.runtime.activate();
    context_turn(&f, "trigger 500k compaction", false).await;
    assert!(!controls(&f).await.budget_exhausted);
    let history = events(&f).await;
    assert!(context_events(&history, "context.summary").next().is_some());
    {
        let requests = f.mock.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        for request in requests.iter() {
            let body = req_tokens(request);
            assert!(
                body.saturating_add(64_000).saturating_add(256) <= 500_000,
                "oversized 500k provider request: {body} tokens"
            );
        }
    }
    check_frozen_export(&f);
}

#[tokio::test]
async fn ctx05_soft_pressure_triggers_before_hard_gate_with_raw_fallback() {
    let mut f = summary_window_fixture(vec![
        text("not valid summary json"),
        text("raw fallback ok"),
    ])
    .await;
    // 256K / 64K: strict = 191,744, soft_pressure = 172,570.
    install_declared_window(&mut f, 256_000, 64_000).await;
    for content in [
        "a".repeat(320_000),
        "b".repeat(320_000),
        "c".repeat(80_000),
        "recent one".into(),
        "recent two".into(),
    ] {
        f.runtime
            .append(f.session, "user.message", old_user_payload(content))
            .await
            .unwrap();
    }
    f.runtime.activate();
    context_turn(&f, "soft pressure turn", false).await;
    assert!(
        !controls(&f).await.budget_exhausted,
        "soft pressure must fall back to the fitting raw request on summary failure"
    );
    let history = events(&f).await;
    let snapshots: Vec<_> = context_events(&history, "request.snapshot").collect();
    assert_eq!(snapshots.len(), 2);
    assert_eq!(snapshots[0].payload["purpose"], "context_summary");
    assert_eq!(snapshots[1].payload["purpose"], "main");
    assert!(snapshots[1].payload.get("context_plan_summary").is_none());
    let requests = f.mock.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    let main_body = req_tokens(&requests[1]);
    assert!(
        (172_570..=191_744).contains(&main_body),
        "tokens={main_body}"
    );
}

#[tokio::test]
async fn ctx05_dead_zone_window_fallback_admits_v4_plan_monotonically() {
    let mut f = summary_window_fixture(vec![
        l2_reply("summary of prefix"),
        text("main admitted via v4 fallback"),
    ])
    .await;
    // 300K / 8192: strict = 291,552, fallback = 294,552; former v3 dead zone [291_553, 299_744].
    install_declared_window(&mut f, 300_000, 8_192).await;
    for content in [
        "甲".repeat(200_000),
        "乙".repeat(292_500),
        "recent one".into(),
        "recent two".into(),
    ] {
        f.runtime
            .append(f.session, "user.message", old_user_payload(content))
            .await
            .unwrap();
    }
    f.runtime.activate();
    context_turn(&f, "dead zone check", false).await;
    assert!(!controls(&f).await.budget_exhausted);
    let history = events(&f).await;
    let main = context_events(&history, "request.snapshot")
        .find(|event| event.payload["purpose"] == "main")
        .expect("main snapshot admitted");
    assert_eq!(
        main.payload["context_plan_format_version"],
        crate::compaction::PLAN_FORMAT_VERSION_V7
    );
    let after = main.payload["context_estimate_tokens"].as_u64().unwrap() - 8_192 - 256;
    assert!(
        (291_553..=294_552).contains(&after),
        "expected after_input in dead-zone fallback band, got {after}"
    );
    assert!(after + 8_192 + 256 <= 303_000);
    check_frozen_export(&f);
}

#[tokio::test]
async fn ctx05_operator_cap_bounds_l2_summary_requests_and_reuses_wider_prior() {
    // Part A: 1M / 64K model with 256K operator cap bounds L2 summary requests too.
    let mut f = summary_window_fixture(vec![
        l2_reply("summary of a"),
        l2_reply("summary of a and b"),
        text("main under cap"),
    ])
    .await;
    install_declared_window(&mut f, 1_000_000, 64_000).await;
    let mut settings = f.runtime.live_settings();
    settings.context_budget_tokens = Some(256_000);
    settings.max_requests = 3;
    f.runtime.install_runtime_settings(settings);
    for content in [
        "a".repeat(480_000),
        "b".repeat(480_000),
        "c".repeat(400_000),
        "recent one".into(),
        "recent two".into(),
    ] {
        f.runtime
            .append(f.session, "user.message", old_user_payload(content))
            .await
            .unwrap();
    }
    f.runtime.activate();
    context_turn(&f, "bounded summary under cap", false).await;
    assert!(!controls(&f).await.budget_exhausted);
    {
        let requests = f.mock.requests.lock().unwrap();
        assert_eq!(requests.len(), 3, "two cap-bounded summaries plus main");
        for (idx, request) in requests.iter().enumerate() {
            let body = req_tokens(request);
            assert!(
                body.saturating_add(64_000).saturating_add(256) <= 256_000,
                "request {idx} exceeded operator cap: {body} tokens"
            );
        }
    }
    check_frozen_export(&f);

    // Part B: lowering operator_cap after a wider direct summary reuses it on the same transport.
    let mut f2 = summary_window_fixture(vec![
        l2_reply("wide direct summary"),
        text("seed reply"),
        text("reused under lower cap"),
    ])
    .await;
    install_declared_window(&mut f2, 1_000_000, 128).await;
    let mut s2 = f2.runtime.live_settings();
    s2.context_budget_tokens = Some(700_000);
    s2.compaction.l1_keep_recent_messages = 2;
    f2.runtime.install_runtime_settings(s2);
    for content in [
        "a".repeat(600_000),
        "b".repeat(360_000),
        "recent one".into(),
    ] {
        f2.runtime
            .append(f2.session, "user.message", old_user_payload(content))
            .await
            .unwrap();
    }
    f2.runtime.activate();
    context_turn(&f2, "seed wider summary", true).await;
    assert!(!controls(&f2).await.budget_exhausted);

    let mut lowered = f2.runtime.live_settings();
    lowered.context_budget_tokens = Some(245_000);
    lowered.max_requests = 1;
    f2.runtime.install_runtime_settings(lowered);
    f2.runtime
        .append(
            f2.session,
            "user.message",
            old_user_payload("z".repeat(680_000)),
        )
        .await
        .unwrap();
    context_turn(&f2, "continue under lowered cap", false).await;
    assert!(!controls(&f2).await.budget_exhausted);
    let history = events(&f2).await;
    let last_summary = context_events(&history, "context.summary").last().unwrap();
    assert_eq!(last_summary.payload["reused"], true);
    assert_eq!(last_summary.payload["covered_count"], 2);
    {
        let requests = f2.mock.requests.lock().unwrap();
        assert_eq!(requests.len(), 3, "no new summary request sent");
        assert!(req_tokens(&requests[2]) + 128 + 256 <= 245_000);
    }
    check_frozen_export(&f2);
}

#[tokio::test]
async fn ctx04_insufficient_extension_records_retry_audit() {
    let f = l2_extension_retry_fixture(
        vec![
            l2_reply("first narrow"),
            l2_reply("second still over budget"),
            text("unused"),
        ],
        &[180_000, 140_000, 180_000, 150_000, 1_000],
        3,
    )
    .await;
    context_turn(&f, "still over after extension", false).await;
    assert!(controls(&f).await.budget_exhausted);
    let history = events(&f).await;
    let candidates: Vec<_> =
        context_events(&history, crate::compaction::L2_CANDIDATE_EVENT).collect();
    assert_eq!(candidates.len(), 2);
    let blocked = context_events(&history, "audit.note")
        .find(|event| event.payload["action"] == "context_blocked")
        .expect("context_blocked recorded");
    let retry = &blocked.payload["detail"]["l2"]["extension_retry"];
    assert_eq!(retry["attempted"], true);
    assert_eq!(retry["outcome"], "not_adopted");
    assert_eq!(retry["shorter"], true);
    assert_eq!(retry["candidate_event_id"], json!(candidates[1].event_id));
    assert!(
        retry["after_body_bytes"].as_u64().unwrap()
            < blocked.payload["detail"]["after_body_bytes"]
                .as_u64()
                .unwrap()
    );
}

async fn fitting_prefix_advances(manual: bool, a_len: usize, quote_count: usize, d_len: usize) {
    let mut f = summary_window_fixture(vec![
        l2_reply("verified old summary"),
        text("seed main"),
        l2_reply("continued summary"),
        text("next main"),
    ])
    .await;
    install_declared_window(&mut f, 256_000, 128).await;
    let mut settings = f.runtime.live_settings();
    settings.compaction.l1_keep_recent_messages = 2;
    f.runtime.install_runtime_settings(settings);
    for content in [
        "a".repeat(a_len),
        "\"".repeat(quote_count),
        "d".repeat(d_len),
    ] {
        f.runtime
            .append(f.session, "user.message", old_user_payload(content))
            .await
            .unwrap();
    }
    f.runtime.activate();
    context_turn(&f, "seed", true).await;
    context_turn(&f, "next input", manual).await;
    assert!(!controls(&f).await.budget_exhausted);
    let history = events(&f).await;
    let candidates: Vec<_> =
        context_events(&history, crate::compaction::L2_CANDIDATE_EVENT).collect();
    assert_eq!(candidates.len(), 2, "must extend fitting prefix");
    assert_eq!(
        candidates[1].payload["extension"]["previous_candidate_id"],
        json!(candidates[0].event_id)
    );
    assert!(
        candidates[1].payload["extension"]["covered"]
            .as_u64()
            .unwrap()
            > 1
    );
    let main = context_events(&history, "request.snapshot")
        .filter(|event| event.payload["purpose"] == "main")
        .last()
        .unwrap();
    let before = main.payload["context_estimate_before_tokens"]
        .as_u64()
        .unwrap();
    assert!(before <= 256_000, "raw turn must fit the window: {before}");
    assert_eq!(f.mock.requests.lock().unwrap().len(), 4);
    check_frozen_export(&f);
}

#[tokio::test]
async fn ctx03_fitting_prefix_advances_on_manual_compact() {
    fitting_prefix_advances(true, 480_000, 160_000, 16).await;
}

#[tokio::test]
async fn ctx03_fitting_prefix_advances_under_continued_soft_pressure() {
    fitting_prefix_advances(false, 72_000, 240_000, 440_000).await;
}

#[tokio::test]
async fn ctx05_256k_64k_compacts_and_admits_a_main_request() {
    let mut f = summary_window_fixture(vec![
        l2_reply("small-window summary"),
        text("main after summary"),
    ])
    .await;
    install_declared_window(&mut f, 256_000, 64_000).await;
    for content in [
        "a".repeat(320_000),
        "b".repeat(280_000),
        "c".repeat(240_000),
        "recent one".into(),
        "recent two".into(),
    ] {
        f.runtime
            .append(f.session, "user.message", old_user_payload(content))
            .await
            .unwrap();
    }
    f.runtime.activate();
    context_turn(&f, "trigger small-window compaction", false).await;
    assert!(!controls(&f).await.budget_exhausted);
    let history = events(&f).await;
    assert!(context_events(&history, "context.summary").next().is_some());
    let requests = f.mock.requests.lock().unwrap();
    assert!(!requests.is_empty());
    for request in requests.iter() {
        let body = req_tokens(request);
        assert!(
            body.saturating_add(64_000).saturating_add(256) <= 256_000,
            "oversized provider request: {} tokens",
            body
        );
    }
}

#[tokio::test]
async fn ctx01_archive_rejects_modified_or_omitted_fresh_summary_usage() {
    let f = deepseek_fixture(vec![l2_reply("settled"), text("main")], None, None).await;
    context_turn(&f, "first", true).await;
    let built = crate::bundle::build_export(
        &f.runtime.store.lock().unwrap(),
        f.session,
        crate::bundle::ExportOptions::default(),
        &CancellationToken::new(),
    )
    .unwrap();
    assert_eq!(
        crate::bundle::verify_bundle(&built.bytes).unwrap()["verified"],
        true
    );
    crate::bundle::assert_fresh_summary_usage_binding(&built.bytes);
}

#[tokio::test]
async fn ctx01_recall_accepts_plan_v4_window_fallback_snapshot() {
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
        .expect("plan v4 main snapshot");
    assert_eq!(main.payload["projection_version"], 4);
    assert_eq!(
        main.payload["context_plan_format_version"],
        crate::compaction::PLAN_FORMAT_VERSION_V7
    );

    let run: Uuid = serde_json::from_value(main.payload["run_id"].clone()).unwrap();
    let step: Uuid = serde_json::from_value(main.payload["step_id"].clone()).unwrap();
    let store = f.runtime.store.lock().unwrap();
    let search = crate::recall::execute(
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
    .expect("recall must accept projection_version=4 with context_plan_format_version=3");
    let matches = search["matches"].as_array().unwrap();
    assert!(!matches.is_empty());
    assert_eq!(matches[0]["representation"], "summary_only");
    let view_ref = search["view_ref"].as_str().unwrap().to_owned();
    let event_id = matches[0]["event_id"].clone();
    let read = crate::recall::execute(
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
        }],
        &|| Ok(()),
    )
    .expect("context.event.get must read L2-covered event from plan v3 view");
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
        max_requests: 2,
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
        runtime.request_compact(session).await.unwrap()["queued"],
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
    let built = crate::bundle::build_export(
        &runtime.store.lock().unwrap(),
        session,
        crate::bundle::ExportOptions::default(),
        &CancellationToken::new(),
    )
    .unwrap();
    assert_eq!(
        crate::bundle::verify_bundle(&built.bytes).unwrap()["verified"],
        true
    );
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
        f.runtime.request_compact(f.session).await.unwrap()["already_queued"],
        false
    );
    let mut manual_started = false;
    let initial_plan = f
        .runtime
        .prepare_main_request(f.session, run, &step, &[], &mut manual_started)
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
        f.runtime.request_compact(f.session).await.unwrap()["already_queued"],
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
            .manual_compact,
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
            text("turn4 reused l2"),
        ],
        RuntimeSettings {
            max_requests: 4,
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
        "甲".repeat(80_000),
        "乙".repeat(80_000),
        "丙".repeat(55_000),
        "丁".repeat(30_000),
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

    let history = events(&f).await;
    let summary_snapshots: Vec<_> = history
        .iter()
        .filter(|e| e.kind == "request.snapshot" && e.payload["purpose"] == "context_summary")
        .collect();
    assert_eq!(
        summary_snapshots.len(),
        1,
        "larger tail tool result B must not evict pinned L1 transform A and bust the L2 cache"
    );
    let summaries: Vec<_> = history
        .iter()
        .filter(|e| e.kind == "context.summary")
        .collect();
    assert!(
        summaries.len() >= 2,
        "expected initial L2 summary plus cached reuse"
    );
    assert_eq!(summaries[0].payload["reused"], false);
    assert_eq!(summaries.last().unwrap().payload["reused"], true);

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

fn structured_overflow_400() -> (u16, Value) {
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
async fn provider_overflow_recovers_once_via_bounded_l2_and_replays() {
    let f = fixture(
        vec![
            structured_overflow_400(),
            l2_reply("compact summary after provider overflow"),
            text("recovered response"),
        ],
        RuntimeSettings {
            max_requests: 3,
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
            max_requests: 3,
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
            max_requests: 6,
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
async fn provider_overflow_skips_recovery_when_request_budget_is_insufficient() {
    let f = fixture(
        vec![
            structured_overflow_400(),
            l2_reply("must not spend last request on summary"),
        ],
        RuntimeSettings {
            max_requests: 2,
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

    context_turn(&f, "tight request cap", false).await;

    assert_eq!(f.mock.requests.lock().unwrap().len(), 1);
    let history = events(&f).await;
    assert!(
        !history
            .iter()
            .any(|e| { e.kind == "request.snapshot" && e.payload["purpose"] == "context_summary" })
    );
    let finished = history
        .iter()
        .rev()
        .find(|e| e.kind == "run.finished")
        .expect("run.finished");
    assert_eq!(finished.payload["status"], "failed");
    assert!(!controls(&f).await.budget_exhausted);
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
            max_requests: 5,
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
    for content in ["中".repeat(108_000), "recent".into()] {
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
async fn l1_pinning_falls_back_to_unpinned_when_parallel_tail_group_blocks_l2() {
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
            // Turn 4: Pass 1 (pinned) can extend over tiny messages before the
            // parallel pair, then fails gate because big1+big2 exceed the
            // 120K summary budget; Pass 2 (unpinned, capped to remaining 1 new
            // summary) truncates big1 & big2 and succeeds within <= 2 summaries.
            l2_reply("pass1 pinned extension before blocked pair"),
            l2_reply("pass2 unpinned summary after truncating big1 and big2"),
            text("turn4 succeeded without deadlock"),
        ],
        RuntimeSettings {
            max_requests: 4,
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
    for content in ["甲".repeat(12_500), "乙".repeat(12_000), "recent".into()] {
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

    // Tighten budget to 130K: each big result (~70 KB) is below tier-0 (~123 KB),
    // yet together (~140 KB) they exceed both summary_input_budget and strict gate.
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
        "unpinned L1 fallback must break parallel multi-tool deadlock"
    );
    let history = events(&f).await;
    let turn4_summaries = history
        .iter()
        .filter(|e| e.kind == "request.snapshot" && e.payload["purpose"] == "context_summary")
        .count()
        - summaries_before_turn4;
    assert!(
        (1..=2).contains(&turn4_summaries),
        "Turn 4 must stay within the max-2 new summary bound, got {turn4_summaries}"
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
    assert_eq!(
        chosen, big_ids,
        "fallback must select the two large tail results"
    );
    check_frozen_export(&f);
    assert_eq!(
        f.runtime.replay(f.session).await.unwrap()["replayable"],
        true
    );
}

#[tokio::test]
async fn provider_overflow_allows_l1_only_recovery_at_max_requests_two() {
    let f = fixture(
        vec![
            calls(&[("lst", "file.list", json!({"path":"entries","limit":256}))]),
            text("listed"),
            structured_overflow_400(),
            text("recovered via l1 only"),
        ],
        RuntimeSettings {
            max_requests: 2,
            compaction: crate::compaction::CompactionSettings {
                enabled: true,
                l1_enabled: true,
                l2_enabled: true,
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
    let dir = f.workspace.join("entries");
    std::fs::create_dir(&dir).unwrap();
    for idx in 0..80 {
        std::fs::write(dir.join(format!("{idx:04}-{}", "n".repeat(150))), b"").unwrap();
    }
    f.runtime.hydrate(f.session).await.unwrap();
    f.runtime.bind_session_model(f.session).await.unwrap();
    f.runtime.activate();

    context_turn(&f, "list entries", false).await;
    f.runtime
        .append(f.session, "user.message", old_user_payload("spacer".into()))
        .await
        .unwrap();
    // With max_requests = 2, snapshot #1 leaves remaining_requests == 1, so overflow
    // recovery skips issuing a new L2 summary and succeeds via an L1-only v3 snapshot.
    context_turn(&f, "trigger l1-only overflow recovery", false).await;

    assert_eq!(f.mock.requests.lock().unwrap().len(), 4);
    let history = events(&f).await;
    assert!(
        !history
            .iter()
            .any(|e| { e.kind == "request.snapshot" && e.payload["purpose"] == "context_summary" })
    );
    let last_main = history
        .iter()
        .rev()
        .find(|e| e.kind == "request.snapshot" && e.payload["purpose"] == "main")
        .expect("recovery main snapshot");
    assert_eq!(last_main.payload["projection_version"], 3);
    assert!(history.iter().any(|e| {
        e.kind == "audit.note" && e.payload["action"] == "provider_overflow_recovery"
    }));
    check_frozen_export(&f);
    assert_eq!(
        f.runtime.replay(f.session).await.unwrap()["replayable"],
        true
    );
}

#[tokio::test]
async fn provider_overflow_on_wake_reminder_does_not_duplicate_injection() {
    let f = fixture(
        vec![
            calls(&[(
                "plan-1",
                "task.plan.set",
                json!({
                    "expected_revision": 0,
                    "items": [{"title": "finish pending item", "status": "pending"}]
                }),
            )]),
            text("first turn stopped early"),
            // Continuation run woken by tasknode.self_stop receives overflow on snapshot #1.
            structured_overflow_400(),
            l2_reply("summary before wake reminder"),
            calls(&[(
                "plan-2",
                "task.plan.set",
                json!({
                    "expected_revision": 1,
                    "items": [{"title": "finish pending item", "status": "done"}]
                }),
            )]),
            text("continuation completed"),
        ],
        RuntimeSettings {
            max_requests: 5,
            max_steps: 4,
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
    for content in ["o".repeat(8_000), "p".repeat(8_000)] {
        f.runtime
            .append(f.session, "user.message", old_user_payload(content))
            .await
            .unwrap();
    }
    f.runtime.activate();

    context_turn(&f, "start planned task", false).await;

    let history = events(&f).await;
    let wake_snapshots: Vec<_> = history
        .iter()
        .filter(|e| {
            e.kind == "request.snapshot" && e.payload["reminder"]["rule_id"] == "tasknode.self_stop"
        })
        .collect();
    assert_eq!(
        wake_snapshots.len(),
        1,
        "only snapshot #1 may carry pre-commit wake reminder metadata"
    );
    let note = history
        .iter()
        .find(|e| e.kind == "audit.note" && e.payload["action"] == "provider_overflow_recovery")
        .expect("provider_overflow_recovery audit.note");
    assert_eq!(
        note.payload["failed_snapshot_event_id"],
        json!(wake_snapshots[0].event_id)
    );
    let recovery_id: Uuid =
        serde_json::from_value(note.payload["recovery_snapshot_event_id"].clone()).unwrap();
    let recovery = history
        .iter()
        .find(|e| e.event_id == recovery_id)
        .expect("recovery snapshot");
    assert!(recovery.payload.get("reminder").is_none());
    assert!(recovery.payload.get("auxiliary_messages_asset").is_none());
    // Ensure the wire body sent for snapshot #2 includes the committed reminder exactly once.
    let reminder_count = {
        let requests = f.mock.requests.lock().unwrap();
        requests[4]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|m| {
                m["content"]
                    .as_str()
                    .is_some_and(|s| s.contains("Plan revision 1 still has unfinished work"))
            })
            .count()
    };
    assert_eq!(
        reminder_count, 1,
        "wake reminder must appear exactly once on recovery"
    );
    check_frozen_export(&f);
    assert_eq!(
        f.runtime.replay(f.session).await.unwrap()["replayable"],
        true
    );
}

#[tokio::test]
async fn l1_pinning_preserves_pass1_l2_summary_insufficient_on_pass2_budget_cap() {
    // Covers both spent == 1 (max_requests = 2 -> remaining_requests = 1 on Pass 2)
    // and spent == 2 (C1 + C2 exhausted -> max_new_summaries = 0 on Pass 2 with ample
    // remaining_requests). Both must preserve `l2_summary_insufficient` (and C2
    // `extension_retry` when spent == 2) instead of overwriting with
    // `l2_request_budget_reserved` / `context_window_exceeded`.
    for (case_name, max_requests, extra_chunks, expected_extension_retry) in [
        (
            "spent_1_max_requests_2",
            2u32,
            vec!["丙".repeat(60_000)],
            false,
        ),
        (
            "spent_2_c1_plus_c2",
            6u32,
            vec!["丙".repeat(110_000), "丁".repeat(110_000)],
            true,
        ),
    ] {
        let mut replies = vec![
            calls(&[("s", "file.list", json!({"path":"small","limit":256}))]),
            text("small listed"),
            l2_reply("initial pinned summary"),
            text("turn2 done"),
            calls(&[("m", "file.list", json!({"path":"med","limit":256}))]),
            text("med listed"),
            l2_reply("pass1 c1 still insufficient"),
        ];
        if expected_extension_retry {
            replies.push(l2_reply("pass1 c2 still insufficient"));
        }
        let mut f = fixture(
            replies,
            RuntimeSettings {
                max_requests: 6,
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
            "甲".repeat(80_000),
            "乙".repeat(80_000),
            "戊".repeat(30_000),
            "recent".into(),
        ] {
            f.runtime
                .append(f.session, "user.message", old_user_payload(content))
                .await
                .unwrap();
        }
        context_turn(&f, "seed l2 pin", false).await;
        assert!(!controls(&f).await.budget_exhausted, "{case_name}: turn2");

        // Turn 3: larger tool result `med` (~24 KB > ~7 KB) outside covered prefix.
        context_turn(&f, "list med", false).await;
        assert!(!controls(&f).await.budget_exhausted, "{case_name}: turn3");

        // Turn 4: add un-summarized chunks + an un-compactable recent message
        // (180 KB inside keep_recent_messages = 2) so Pass 1 spends 1 or 2 summary
        // calls and still fails `l2_summary_insufficient`, then Pass 2 hits the
        // budget cap with `altered_selection == true`.
        let mut settings = f.runtime.live_settings();
        settings.max_requests = max_requests;
        f.runtime.install_runtime_settings(settings);
        for chunk in extra_chunks {
            f.runtime
                .append(f.session, "user.message", old_user_payload(chunk))
                .await
                .unwrap();
        }
        f.runtime
            .append(
                f.session,
                "user.message",
                old_user_payload("己".repeat(192_000)),
            )
            .await
            .unwrap();
        context_turn(&f, "impossible recent", false).await;

        let history = events(&f).await;
        let blocked = history
            .iter()
            .rev()
            .find(|e| e.kind == "audit.note" && e.payload["action"] == "context_blocked")
            .unwrap_or_else(|| panic!("{case_name}: expected context_blocked"));
        assert_eq!(
            blocked.payload["reason"], "l2_summary_insufficient",
            "{case_name}: blocked={}",
            blocked.payload
        );
        if expected_extension_retry {
            assert_eq!(
                blocked.payload["detail"]["l2"]["extension_retry"]["attempted"], true,
                "{case_name}: must preserve Pass 1 C2 extension_retry audit: {}",
                blocked.payload
            );
        }
        let finished = history
            .iter()
            .rev()
            .find(|e| e.kind == "run.finished")
            .expect("run.finished");
        assert_eq!(
            finished.payload["reason"], "l2_summary_insufficient",
            "{case_name}: Window gate must preserve l2_summary_insufficient on run.finished"
        );
    }
}

#[tokio::test]
async fn script_v2_800kb_ascii_in_1m_window_does_not_trigger_compaction() {
    let mut f = summary_window_fixture(vec![text("fits comfortably")]).await;
    install_declared_window(&mut f, 1_000_000, 131_072).await;
    // 800 KB ASCII code/JSON (~200K tok) + 10K Chinese chars (10K tok) ~= 210K tok,
    // which used to trip the old 1-byte-per-token hard gate on 1M / 131K (strict 868K).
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
        crate::compaction::ESTIMATOR_SCRIPT_V2
    );
    let est_input = snap.payload["context_estimate_tokens"].as_u64().unwrap() - 131_072 - 256;
    assert!(
        (209_000..=215_000).contains(&est_input),
        "est_input={est_input}"
    );
}

#[tokio::test]
async fn protocol_usage_anchor_drives_proactive_pressure_and_suppresses_overestimate() {
    // Direction A: provider reports real prompt_tokens above soft pressure (90% of strict)
    // even though script_v2 heuristic is much lower -> next turn proactively compacts.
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
