use super::*;

fn event(seq: u64, kind: &str, payload: Value) -> JournalEvent {
    JournalEvent {
        schema_version: 1,
        event_id: Uuid::new_v4(),
        session_id: Uuid::nil(),
        seq: seq.to_string(),
        kind: kind.into(),
        created_at: "2026-11-01T00:00:00Z".into(),
        payload,
        checksum: None,
    }
}

fn snapshot(seq: u64, bytes: Option<u64>) -> JournalEvent {
    let mut payload = json!({});
    if let Some(bytes) = bytes {
        payload["request_body_asset"] = json!({"sha256": "0".repeat(64), "bytes": bytes});
    }
    event(seq, "request.snapshot", payload)
}

fn response(
    seq: u64,
    step: &str,
    snapshot_event: Option<&JournalEvent>,
    usage: Option<Value>,
) -> JournalEvent {
    let mut payload = json!({"step_id": step, "purpose": "main"});
    if let Some(snapshot) = snapshot_event {
        payload["snapshot_event_id"] = json!(snapshot.event_id);
    }
    if let Some(usage) = usage {
        payload["usage"] = usage;
    }
    event(seq, "model.response", payload)
}

fn at(mut event: JournalEvent, created_at: &str) -> JournalEvent {
    event.created_at = created_at.into();
    event
}

fn with_budget(context_budget_tokens: usize) -> RuntimeSettings {
    RuntimeSettings {
        context_budget_tokens: Some(context_budget_tokens),
        ..RuntimeSettings::default()
    }
}

fn configuration(window: Option<u64>, source: &str) -> Value {
    match window {
        Some(window) => json!({"capabilities": {
            "context_window": window,
            "context_window_source": source,
            "max_output_tokens": 128_000,
            "max_output_source": source,
        }}),
        None => json!({"capabilities": null}),
    }
}

#[test]
fn missing_usage_is_null_counted_and_never_zero() {
    let snapshot = snapshot(1, Some(400));
    let projected = project(
        &[
            snapshot.clone(),
            response(2, "step-1", Some(&snapshot), None),
        ],
        &configuration(None, "unavailable"),
        &with_budget(32768),
    );
    assert_eq!(projected["requests"], 1);
    assert_eq!(projected["missing_usage"], 1);
    assert!(projected["totals"].is_null());
    assert!(projected["last"].is_null());
    assert_eq!(projected["steps"].as_array().unwrap().len(), 1);
    assert!(projected["steps"][0]["usage"].is_null());
    // 400 recorded request bytes / 4, floored; the body is never read.
    assert_eq!(projected["steps"][0]["estimated_input_tokens"], 100);
    let budget = &projected["budget"];
    assert!(budget["context_budget_tokens"].is_null());
    assert_eq!(budget["configured_context_budget_tokens"], 32768);
    assert_eq!(budget["context_budget_source"], "unavailable");
    assert!(budget["context_window"].is_null());
    assert!(budget["last_prompt_tokens"].is_null());
    assert!(budget["remaining_context_tokens"].is_null());
    assert!(budget["remaining_input_tokens"].is_null());
    assert!(budget["input_limit_tokens"].is_null());
    assert_eq!(budget["source"], "unavailable");
}

#[test]
fn partial_usage_aggregates_only_present_numbers() {
    let projected = project(
        &[
            response(1, "a", None, Some(json!({"prompt_tokens": 10}))),
            response(
                2,
                "b",
                None,
                Some(json!({"prompt_tokens": 3, "total_tokens": 7})),
            ),
            response(3, "c", None, Some(json!({"prompt_tokens": "not-a-number"}))),
        ],
        &configuration(None, "unavailable"),
        &with_budget(1000),
    );
    assert_eq!(projected["requests"], 3);
    // The third response has no usable numeric counter at all.
    assert_eq!(projected["missing_usage"], 1);
    assert_eq!(projected["totals"]["prompt_tokens"], 13);
    assert_eq!(projected["totals"]["completion_tokens"], 0);
    assert_eq!(projected["totals"]["total_tokens"], 7);
    assert!(projected["totals"]["cached_tokens"].is_null());
    assert!(projected["totals"]["reasoning_tokens"].is_null());
    assert!(projected["totals"]["cache_hit_tokens"].is_null());
    assert_eq!(projected["budget"]["last_prompt_tokens"], 3);
    // "last" is the newest raw usage object, even when it is not usable.
    assert_eq!(projected["last"]["seq"], "3");
    assert_eq!(
        projected["last"]["usage"],
        json!({"prompt_tokens": "not-a-number"})
    );
}

#[test]
fn nested_cache_and_reasoning_counters_are_summed_per_event() {
    let first = json!({
        "prompt_tokens": 100, "completion_tokens": 10, "total_tokens": 110,
        "prompt_tokens_details": {"cached_tokens": 80},
        "completion_tokens_details": {"reasoning_tokens": 6},
    });
    let second = json!({
        "prompt_tokens": 50, "completion_tokens": 5, "total_tokens": 55,
        "prompt_cache_hit_tokens": 40,
    });
    let projected = project(
        &[
            response(1, "a", None, Some(first)),
            response(2, "b", None, Some(second.clone())),
        ],
        &configuration(Some(8192), "declared"),
        &with_budget(4096),
    );
    assert_eq!(projected["missing_usage"], 0);
    assert_eq!(projected["totals"]["prompt_tokens"], 150);
    assert_eq!(projected["totals"]["completion_tokens"], 15);
    assert_eq!(projected["totals"]["total_tokens"], 165);
    // OpenAI detail and DeepSeek alias both feed one cached counter per event.
    assert_eq!(projected["totals"]["cached_tokens"], 120);
    assert_eq!(projected["totals"]["reasoning_tokens"], 6);
    assert_eq!(projected["totals"]["cache_hit_tokens"], 40);
    assert_eq!(projected["last"]["seq"], "2");
    assert_eq!(projected["last"]["usage"], second);
    assert_eq!(projected["budget"]["remaining_context_tokens"], 4096 - 50);
}

#[test]
fn request_duration_and_purpose_come_from_durable_events() {
    let main_snapshot = at(snapshot(1, Some(400)), "2026-11-01T00:00:00Z");
    let mut main = at(
        response(
            2,
            "main-step",
            Some(&main_snapshot),
            Some(json!({"completion_tokens":20})),
        ),
        "2026-11-01T00:00:02.250Z",
    );
    main.payload["run_id"] = json!("run-main");
    let approval_snapshot = at(snapshot(3, None), "2026-11-01T00:00:03Z");
    let mut approval = at(
        response(
            4,
            "judge-step",
            Some(&approval_snapshot),
            Some(json!({"completion_tokens":5})),
        ),
        "2026-11-01T00:00:03.500Z",
    );
    approval.payload["purpose"] = json!("auto_approval");
    let projected = project(
        &[main_snapshot, main, approval_snapshot, approval],
        &configuration(None, "unavailable"),
        &with_budget(1000),
    );
    let steps = projected["steps"].as_array().unwrap();
    assert_eq!(steps[0]["purpose"], "main");
    assert_eq!(steps[0]["run_id"], "run-main");
    assert_eq!(steps[0]["request_duration_ms"], 2250);
    assert_eq!(steps[1]["purpose"], "auto_approval");
    assert!(steps[1]["run_id"].is_null());
    assert_eq!(steps[1]["request_duration_ms"], 500);
    assert_eq!(projected["last"]["request_duration_ms"], 500);
}

#[test]
fn missing_malformed_or_backwards_timestamps_keep_duration_unknown() {
    let malformed = at(snapshot(1, None), "not-a-time");
    let missing = response(
        2,
        "missing",
        Some(&malformed),
        Some(json!({"completion_tokens":1})),
    );
    let valid = at(snapshot(3, None), "2026-11-01T00:00:02Z");
    let backwards = at(
        response(
            4,
            "backwards",
            Some(&valid),
            Some(json!({"completion_tokens":1})),
        ),
        "2026-11-01T00:00:01Z",
    );
    let no_snapshot = response(5, "no-snapshot", None, Some(json!({"completion_tokens":1})));
    let projected = project(
        &[malformed, missing, valid, backwards, no_snapshot],
        &configuration(None, "unavailable"),
        &with_budget(1000),
    );
    for step in projected["steps"].as_array().unwrap() {
        assert!(step["request_duration_ms"].is_null(), "{step}");
    }
}

#[test]
fn steps_keep_the_newest_twenty_with_request_estimates() {
    let mut history = Vec::new();
    for index in 0..25u64 {
        let snapshot = snapshot(index * 2 + 1, Some(400));
        history.push(response(
            index * 2 + 2,
            &format!("step-{index}"),
            Some(&snapshot),
            Some(json!({"prompt_tokens": 1, "total_tokens": 2})),
        ));
        history.push(snapshot);
    }
    let projected = project(
        &history,
        &configuration(None, "unavailable"),
        &with_budget(32768),
    );
    assert_eq!(projected["requests"], 25);
    let steps = projected["steps"].as_array().unwrap();
    assert_eq!(steps.len(), 20);
    assert_eq!(steps[0]["seq"], "12");
    assert_eq!(steps[19]["seq"], "50");
    assert_eq!(steps[19]["step_id"], "step-24");
    assert_eq!(steps[19]["estimated_input_tokens"], 100);
    assert_eq!(projected["last"]["seq"], "50");
    assert_eq!(projected["totals"]["total_tokens"], 50);
}

#[test]
fn estimate_is_null_without_a_snapshot_or_a_body_asset() {
    let no_bytes = snapshot(1, None);
    let no_reference = response(2, "a", None, Some(json!({"total_tokens": 1})));
    let with_asset = snapshot(3, Some(7));
    let projected = project(
        &[
            no_bytes.clone(),
            response(4, "b", Some(&no_bytes), Some(json!({"total_tokens": 1}))),
            no_reference,
            with_asset.clone(),
            response(6, "c", Some(&with_asset), Some(json!({"total_tokens": 1}))),
        ],
        &configuration(None, "unavailable"),
        &with_budget(100),
    );
    let steps = projected["steps"].as_array().unwrap();
    assert_eq!(steps.len(), 3);
    assert!(steps[0]["estimated_input_tokens"].is_null());
    assert!(steps[1]["estimated_input_tokens"].is_null());
    assert_eq!(steps[2]["estimated_input_tokens"], 1); // 7 / 4 = 1
}

#[test]
fn malformed_usage_never_panics_and_never_fakes_numbers() {
    let usages = [
        json!("oops"),
        json!(12),
        json!([1, 2]),
        Value::Null,
        json!({"prompt_tokens": -3, "total_tokens": 1.5, "prompt_tokens_details": "x"}),
        json!({"accepted_prediction_tokens": 5}),
    ];
    let history: Vec<_> = usages
        .into_iter()
        .enumerate()
        .map(|(index, usage)| response(index as u64 + 1, "m", None, Some(usage)))
        .collect();
    let projected = project(
        &history,
        &configuration(None, "unavailable"),
        &with_budget(100),
    );
    assert_eq!(projected["requests"], 6);
    assert_eq!(projected["missing_usage"], 6);
    assert!(projected["totals"].is_null());
    assert!(projected["last"]["usage"].is_object());
    let steps = projected["steps"].as_array().unwrap();
    assert!(steps[0]["usage"].is_null());
    assert!(steps[3]["usage"].is_null());
    assert!(steps[5]["usage"].is_object());
    // The projection itself is always representable from a history read.
    serde_json::to_value(&projected).unwrap();
    assert!(!serde_json::to_string(&projected).unwrap().contains("oops"));
}

#[test]
fn local_input_headroom_is_distinct_from_window_and_blocked_attempts() {
    let old_request = snapshot(1, Some(2_000_000));
    let history = [
        old_request.clone(),
        response(
            2,
            "a",
            Some(&old_request),
            Some(json!({"prompt_tokens":799_118})),
        ),
        event(
            3,
            "audit.note",
            json!({
                "action":"context_blocked", "reason":"provider_continuation_protected",
                "detail":{"pressure_input_tokens":801_600}
            }),
        ),
    ];
    let config = configuration(Some(1_000_000), "declared");
    let projected = project(&history, &config, &RuntimeSettings::default());
    let budget = &projected["budget"];
    assert_eq!(budget["remaining_context_tokens"], 200_882);
    assert_eq!(budget["input_limit_tokens"], 871_744);
    assert_eq!(budget["remaining_input_tokens"], 72_626);
    assert_eq!(projected["requests"], 1);
    let blocked = &projected["compaction"]["history"][0];
    assert_eq!(blocked["mode"], "automatic");
    assert!(blocked["run_id"].is_null());
    assert_eq!(blocked["trigger"], "hard_gate");
    assert_eq!(blocked["outcome"], "blocked");
    assert_eq!(blocked["reason"], "provider_continuation_protected");

    let capped = project(&history, &config, &with_budget(900_000));
    assert_eq!(
        capped["budget"]["input_limit_tokens"],
        900_000 - 128_000 - 256
    );
    assert_eq!(capped["budget"]["remaining_input_tokens"], 0);
}

#[test]
fn local_input_limit_uses_current_reserve_without_repricing_old_requests() {
    let settings = RuntimeSettings::default();
    let mut config = json!({
        "selection": {"provider_id":"gateway","model_id":"default"},
        "capabilities": {
            "context_window":100_000, "max_output_tokens":32_768, "max_output_source":"declared"
        },
        "output_reserve_tokens":8_192
    });
    let initial = project(&[], &config, &settings);
    assert_eq!(initial["budget"]["input_limit_tokens"], 91_552);
    assert_eq!(initial["budget"]["max_output_tokens"], 32_768);

    let history = [event(
        1,
        "request.snapshot",
        json!({
            "selection":config["selection"],
            "provider_config":{"max_output_tokens":8_192},
            "context_estimator":crate::compaction::ESTIMATOR,
            "context_estimate_tokens":50_000 + 8_192 + 256
        }),
    )];
    config["output_reserve_tokens"] = json!(32_768);
    let changed = project(&history, &config, &settings);
    assert_eq!(changed["budget"]["current_input_tokens"], 50_000);
    assert_eq!(changed["budget"]["input_limit_tokens"], 66_976);
    assert_eq!(changed["budget"]["remaining_input_tokens"], 16_976);
    assert_eq!(
        changed["compaction"]["predicted_trigger"]["strict_limit_tokens"],
        66_976
    );

    config
        .as_object_mut()
        .unwrap()
        .remove("output_reserve_tokens");
    assert_eq!(
        project(&history, &config, &settings)["budget"]["input_limit_tokens"],
        91_552
    );
    assert_eq!(
        project(&[], &config, &settings)["budget"]["input_limit_tokens"],
        66_976
    );
}

#[test]
fn budget_uses_current_window_source_and_latest_valid_prompt() {
    let history = [
        response(
            1,
            "a",
            None,
            Some(json!({"prompt_tokens": 1000, "total_tokens": 1000})),
        ),
        response(
            2,
            "b",
            None,
            Some(json!({"prompt_tokens": 300, "total_tokens": 300})),
        ),
    ];
    let declared = project(
        &history,
        &configuration(Some(4096), "declared"),
        &with_budget(2048),
    );
    assert_eq!(declared["budget"]["context_budget_tokens"], 2048);
    assert_eq!(declared["budget"]["configured_context_budget_tokens"], 2048);
    assert_eq!(declared["budget"]["context_budget_source"], "operator_cap");
    assert_eq!(declared["budget"]["context_window"], 4096);
    assert_eq!(declared["budget"]["last_prompt_tokens"], 300);
    assert_eq!(declared["budget"]["remaining_context_tokens"], 1748);
    assert_eq!(declared["budget"]["source"], "declared");
    assert_eq!(declared["budget"]["context_window_source"], "declared");
    assert_eq!(declared["budget"]["max_output_tokens"], 128_000);
    assert_eq!(declared["budget"]["max_output_source"], "declared");

    let legacy = project(
        &history,
        &configuration(Some(32768), "legacy_harness_budget"),
        &with_budget(8192),
    );
    assert_eq!(legacy["budget"]["remaining_context_tokens"], 7892);
    assert_eq!(legacy["budget"]["context_budget_source"], "operator_cap");
    assert_eq!(legacy["budget"]["source"], "legacy_harness_budget");
    assert_eq!(
        legacy["budget"]["context_window_source"],
        "legacy_harness_budget"
    );
    assert_eq!(
        legacy["budget"]["max_output_source"],
        "legacy_harness_budget"
    );

    let unbound = project(
        &history,
        &configuration(None, "unavailable"),
        &with_budget(1024),
    );
    assert!(unbound["budget"]["context_budget_tokens"].is_null());
    assert_eq!(unbound["budget"]["configured_context_budget_tokens"], 1024);
    assert_eq!(unbound["budget"]["context_budget_source"], "unavailable");
    assert!(unbound["budget"]["context_window"].is_null());
    assert_eq!(unbound["budget"]["last_prompt_tokens"], 300);
    assert!(unbound["budget"]["remaining_context_tokens"].is_null());
    assert_eq!(unbound["budget"]["source"], "unavailable");
    assert_eq!(unbound["budget"]["context_window_source"], "unavailable");
    assert!(unbound["budget"]["max_output_tokens"].is_null());
    assert_eq!(unbound["budget"]["max_output_source"], "unavailable");

    let exhausted = project(
        &history,
        &configuration(Some(4096), "declared"),
        &with_budget(2048),
    );
    assert_eq!(exhausted["budget"]["remaining_context_tokens"], 1748);
    let tiny = project(
        &[response(
            1,
            "a",
            None,
            Some(json!({"prompt_tokens": 9000, "total_tokens": 9000})),
        )],
        &configuration(Some(4096), "declared"),
        &with_budget(2048),
    );
    assert_eq!(tiny["budget"]["remaining_context_tokens"], 0);
}

#[test]
fn budget_source_distinguishes_operator_cap_model_window_and_unavailable() {
    let history = [response(
        1,
        "main",
        None,
        Some(json!({"prompt_tokens": 1000, "total_tokens": 1000})),
    )];
    for settings in [
        RuntimeSettings::default(),
        RuntimeSettings {
            context_budget_tokens: Some(2_000_000),
            ..RuntimeSettings::default()
        },
    ] {
        let projected = project(
            &history,
            &configuration(Some(128_000), "declared"),
            &settings,
        );
        assert_eq!(projected["budget"]["context_budget_tokens"], 128_000);
        assert_eq!(projected["budget"]["context_budget_source"], "model_window");
        assert_eq!(projected["budget"]["remaining_context_tokens"], 127_000);
    }
    let fallback = project(
        &history,
        &configuration(Some(1_000_000), "default_fallback"),
        &RuntimeSettings::default(),
    );
    assert_eq!(
        fallback["budget"]["context_window_source"],
        "default_fallback"
    );
    assert_eq!(fallback["budget"]["source"], "default_fallback");
    assert_eq!(fallback["budget"]["max_output_source"], "default_fallback");
    assert_eq!(fallback["budget"]["max_output_tokens"], 128_000);

    let uncapped = project(
        &history,
        &configuration(Some(128_000), "declared"),
        &RuntimeSettings::default(),
    );
    assert!(uncapped["budget"]["configured_context_budget_tokens"].is_null());
    let capped = project(
        &history,
        &configuration(Some(128_000), "declared"),
        &with_budget(32_768),
    );
    assert_eq!(capped["budget"]["context_budget_tokens"], 32_768);
    assert_eq!(capped["budget"]["configured_context_budget_tokens"], 32_768);
    assert_eq!(capped["budget"]["context_budget_source"], "operator_cap");
    let unbound = project(
        &history,
        &configuration(None, "unavailable"),
        &RuntimeSettings::default(),
    );
    assert!(unbound["budget"]["context_budget_tokens"].is_null());
    assert!(unbound["budget"]["configured_context_budget_tokens"].is_null());
    assert!(unbound["budget"]["remaining_context_tokens"].is_null());
    assert_eq!(unbound["budget"]["context_budget_source"], "unavailable");
}

#[test]
fn automatic_approval_responses_are_counted_and_last_skips_null_usage() {
    let mut approval = response(3, "judge", None, Some(json!({"total_tokens": 4})));
    approval.payload["purpose"] = json!("auto_approval");
    let projected = project(
        &[
            response(1, "main", None, Some(json!({"total_tokens": 2}))),
            response(2, "main", None, Some(Value::Null)),
            approval,
        ],
        &configuration(None, "unavailable"),
        &with_budget(100),
    );
    assert_eq!(projected["requests"], 3);
    assert_eq!(projected["missing_usage"], 1);
    assert_eq!(projected["totals"]["total_tokens"], 6);
    // The newest raw usage object is the approval response.
    assert_eq!(projected["last"]["seq"], "3");
    assert_eq!(projected["steps"][1]["usage"], Value::Null);
}

#[test]
fn compaction_projection_reports_plan_and_summary_without_text() {
    let asset = json!({"sha256":"a".repeat(64),"bytes":8});
    let snapshot = event(
        1,
        "request.snapshot",
        json!({
            "projection_version":4,
            "context_plan_format_version":2,
            "purpose":"main",
            "context_estimate_before_tokens":200,
            "context_estimate_tokens":100,
            "context_plan_summary":{
                "reason":"budget",
                "l1":{"transforms":2,"replaced_bytes":50},
                "l2":{
                    "summary_asset":asset,
                    "summary_bytes":8,
                    "summary_estimated_tokens":2,
                    "covered":{"count":2},
                    "insertion_index":1,
                    "keep_recent_messages":2,
                    "l1_keep_recent_messages":2
                }
            }
        }),
    );
    let summary = event(
        2,
        "context.summary",
        json!({
            "purpose":"context_summary",
            "status":"ok",
            "mode":"manual",
            "covered_count":2,
            "summary_asset":{"sha256":"a".repeat(64),"bytes":8},
            "usage":{"prompt_tokens":3,"completion_tokens":1}
        }),
    );
    let summary_request = event(3, "request.snapshot", json!({"purpose":"context_summary"}));
    let projected = project(
        &[snapshot, summary_request, summary],
        &configuration(None, "unavailable"),
        &with_budget(1000),
    );
    let compaction = &projected["compaction"];
    assert_eq!(compaction["mode"], "manual");
    assert_eq!(compaction["summary_requests"], 1);
    assert_eq!(compaction["plan"]["projection_version"], 4);
    assert_eq!(compaction["plan"]["format_version"], 2);
    assert_eq!(compaction["plan"]["l1"]["applied"], 2);
    assert_eq!(compaction["plan"]["l1"]["replaced_bytes"], 50);
    assert_eq!(compaction["plan"]["l2"]["count"], 2);
    assert!(compaction["plan"]["l2"]["remaining_count"].is_null());
    assert_eq!(compaction["plan"]["l2"]["covered_count"], 2);
    assert_eq!(compaction["plan"]["l2"]["keep_recent_messages"], 2);
    assert_eq!(compaction["plan"]["l2"]["l1_keep_recent_messages"], 2);
    assert_eq!(compaction["last_summary"]["mode"], "manual");
    assert_eq!(compaction["last_summary"]["covered_count"], 2);
    assert_eq!(compaction["last_summary"]["before_estimate_tokens"], 200);
    assert_eq!(compaction["last_summary"]["after_estimate_tokens"], 100);
    assert_eq!(compaction["last_summary"]["usage"]["prompt_tokens"], 3);
    assert_eq!(compaction["last_summary"]["summary_asset"]["bytes"], 8);
    assert!(compaction["last_summary"].get("content").is_none());
    assert!(compaction["last_summary"].get("summary_text").is_none());
}

#[test]
fn standalone_checkpoint_keeps_reported_usage_and_survives_skipped_commands() {
    let mut config = configuration(Some(1_000_000), "declared");
    config["selection"] = json!({"provider_id":"local","model_id":"one"});
    let settings = RuntimeSettings::default();
    let main = event(
        1,
        "request.snapshot",
        json!({
            "purpose":"main", "selection":config["selection"],
            "provider_config":{"max_output_tokens":256_000}
        }),
    );
    let result = response(
        2,
        "first",
        Some(&main),
        Some(json!({"prompt_tokens":500_000})),
    );
    let checkpoint = event(
        3,
        crate::projection::CHECKPOINT_KIND,
        json!({
            "purpose":"main", "projection_version":4, "manual_compact":true,
            "selection":config["selection"], "provider_config":{"max_output_tokens":128_000},
            "context_estimator":crate::compaction::ESTIMATOR,
            "context_estimate_tokens":128_000 + 256 + 70_000,
            "context_event_ids":["previous-checkpoint","a","b","c","d"],
            "context_plan_summary":{"l2":{"covered":{"count":3},"insertion_index":1}}
        }),
    );
    let mut history = vec![main, result, checkpoint];
    // The checkpoint itself is durable even before context.summary arrives.
    let committed = project(&history, &config, &settings);
    assert_eq!(committed["compaction"]["mode"], "manual");
    assert_eq!(committed["compaction"]["plan"]["l2"]["remaining_count"], 2);
    let id = history[2].event_id;
    history.push(event(
        4,
        "context.summary",
        json!({
            "status":"ok", "mode":"manual", "covered_count":3,
            "main_snapshot_event_id":id, "reused":false
        }),
    ));
    for reason in [
        "l2_protected_tool",
        "l2_input_limit",
        "l2_recent_window",
        "l2_no_new_history",
    ] {
        history.push(event(
            history.len() as u64 + 1,
            "audit.note",
            json!({
                "action":"manual_compact_failed", "reason":reason
            }),
        ));
    }
    history.push(event(
        9,
        "request.snapshot",
        json!({"purpose":"context_summary"}),
    ));
    let usage = project(&history, &config, &settings);
    assert_eq!(usage["requests"], 1);
    assert_eq!(usage["steps"].as_array().unwrap().len(), 1);
    assert_eq!(usage["budget"]["last_prompt_tokens"], 500_000);
    assert!(usage["budget"]["reported_input_tokens"].is_null());
    assert_eq!(usage["budget"]["compacted_input_tokens"], 70_000);
    assert_eq!(usage["budget"]["remaining_context_tokens"], 930_000);
    assert_eq!(usage["budget"]["remaining_input_tokens"], 801_744);
    let comp = &usage["compaction"];
    assert_eq!(comp["predicted_trigger"]["current_input_tokens"], 70_000);
    // The new checkpoint reserves 128K, not the previous request's 256K.
    assert_eq!(comp["predicted_trigger"]["strict_limit_tokens"], 800_000);
    assert_eq!(
        comp["predicted_trigger"]["current_source"],
        "checkpoint_estimate"
    );
    assert_eq!(comp["last_summary"]["mode"], "manual");
    assert_eq!(comp["history_total"], 5);
    let rows = comp["history"].as_array().unwrap();
    assert!(
        rows[..4]
            .iter()
            .all(|row| row["outcome"] == "skipped" && row["mode"] == "manual")
    );
    assert_eq!(rows[4]["outcome"], "applied");
    assert_eq!(rows[0]["reason"], "l2_no_new_history");

    // The compact state projection retains just the ID count.
    history[2]
        .payload
        .as_object_mut()
        .unwrap()
        .remove("context_event_ids");
    history[2].payload["context_event_count"] = json!(5);
    assert_eq!(project(&history, &config, &settings), usage);
    let changed = project_with_checkpoint(&history, &config, &settings, |_| false);
    assert!(changed["budget"]["compacted_input_tokens"].is_null());
    assert_eq!(changed["budget"]["remaining_context_tokens"], 500_000);
    let mut disabled = settings.clone();
    disabled.compaction.l2_enabled = false;
    assert!(project(&history, &config, &disabled)["budget"]["compacted_input_tokens"].is_null());
    let mut switched = config.clone();
    switched["selection"]["model_id"] = json!("two");
    assert!(project(&history, &switched, &settings)["budget"]["compacted_input_tokens"].is_null());

    history.push(event(10, "request.snapshot", json!({"purpose":"main"})));
    let resumed = project(&history, &config, &settings);
    assert!(resumed["budget"]["compacted_input_tokens"].is_null());
    assert_eq!(resumed["budget"]["last_prompt_tokens"], 500_000);
}

#[test]
fn manual_l1_reuse_counts_the_request_without_replacing_the_checkpoint_plan() {
    let checkpoint = event(
        1,
        crate::projection::CHECKPOINT_KIND,
        json!({
            "purpose":"main", "projection_version":4, "manual_compact":true,
            "context_estimate_tokens":70_000, "context_event_count":12,
            "context_plan_summary":{"l1":{"transforms":2},"l2":{"covered":{"count":8}}}
        }),
    );
    let reuse = event(
        2,
        "request.snapshot",
        json!({
            "purpose":"main", "projection_version":3, "manual_l1_reuse":true,
            "l1_preview_delta":{"added":0,"reused":1},
            "context_plan_summary":{"l1":{"transforms":1}}
        }),
    );
    let result = response(
        3,
        "next",
        Some(&reuse),
        Some(json!({"prompt_tokens":75_000})),
    );
    let projected = project(
        &[checkpoint, reuse, result],
        &configuration(Some(1_000_000), "declared"),
        &RuntimeSettings::default(),
    );
    assert_eq!(projected["requests"], 1);
    assert_eq!(projected["budget"]["last_prompt_tokens"], 75_000);
    assert!(projected["budget"]["compacted_input_tokens"].is_null());
    let comp = &projected["compaction"];
    assert_eq!(comp["mode"], "manual");
    assert_eq!(comp["history_total"], 1);
    assert_eq!(comp["history"][0]["seq"], "1");
    assert_eq!(comp["plan"]["l1"]["applied"], 2);
    assert_eq!(comp["plan"]["l2"]["remaining_count"], 4);
}

#[test]
fn compaction_projection_is_null_without_compaction_events() {
    let projected = project(&[], &configuration(None, "unavailable"), &with_budget(1000));
    let compaction = &projected["compaction"];
    assert!(compaction["mode"].is_null());
    assert_eq!(compaction["summary_requests"], 0);
    assert!(compaction["last_summary"].is_null());
    assert!(compaction["plan"].is_null());

    let v3 = event(
        1,
        "request.snapshot",
        json!({
            "projection_version":3,
            "context_plan_format_version":1,
            "purpose":"main",
            "context_estimate_before_tokens":10,
            "context_estimate_tokens":5,
            "context_plan_summary":{
                "l1":{"transforms":1,"replaced_bytes":3},
                "l2":null
            }
        }),
    );
    let projected = project(
        &[v3],
        &configuration(None, "unavailable"),
        &with_budget(1000),
    );
    let compaction = &projected["compaction"];
    assert_eq!(compaction["mode"], "automatic");
    assert_eq!(compaction["plan"]["projection_version"], 3);
    assert_eq!(compaction["plan"]["l1"]["applied"], 1);
    assert!(compaction["plan"]["l2"].is_null());
    assert!(compaction["last_summary"].is_null());
}

#[test]
fn cache_rate_pairs_counts_per_response_without_diluting_missing_reports() {
    let projected = project(
        &[
            response(
                1,
                "a",
                None,
                Some(json!({"prompt_tokens":100,"prompt_cache_hit_tokens":40})),
            ),
            response(2, "b", None, Some(json!({"prompt_tokens":200}))),
            response(3, "c", None, Some(json!({"prompt_cache_hit_tokens":10}))),
            response(
                4,
                "d",
                None,
                Some(json!({"prompt_tokens":50,"prompt_tokens_details":{"cached_tokens":0}})),
            ),
            response(
                5,
                "e",
                None,
                Some(json!({"prompt_tokens":5,"prompt_cache_hit_tokens":6})),
            ),
        ],
        &configuration(None, "unavailable"),
        &with_budget(1000),
    );
    assert_eq!(projected["totals"]["prompt_tokens"], 355);
    assert_eq!(projected["totals"]["cached_tokens"], 56);
    assert_eq!(
        projected["totals"]["cache_rate_tokens"],
        json!({"cached_tokens":40,"prompt_tokens":150})
    );
}

#[test]
fn cache_rate_separates_auxiliary_usage_from_main_attempts() {
    let summary = event(
        2,
        "model.failed",
        json!({
            "purpose": "context_summary",
            "usage": {"prompt_tokens": 900, "prompt_cache_hit_tokens": 0}
        }),
    );
    let config = configuration(None, "unavailable");
    let settings = with_budget(1000);
    let auxiliary = project(std::slice::from_ref(&summary), &config, &settings);
    assert!(auxiliary["totals"]["cache_rate_tokens"].is_null());
    assert_eq!(auxiliary["totals"]["prompt_tokens"], 900);

    let history = [
        event(
            1,
            "model.response",
            json!({
                "usage": {"prompt_tokens": 100, "prompt_cache_hit_tokens": 99}
            }),
        ),
        summary,
        event(
            3,
            "model.failed",
            json!({
                "purpose": "main",
                "usage": {"prompt_tokens": 110, "prompt_tokens_details": {"cached_tokens": 101}}
            }),
        ),
    ];
    let projected = project(&history, &config, &settings);
    assert_eq!(projected["totals"]["prompt_tokens"], 1110);
    assert_eq!(projected["budget"]["last_prompt_tokens"], 110);
    assert_eq!(
        projected["totals"]["cache_rate_tokens"],
        json!({"cached_tokens":200,"prompt_tokens":210})
    );
}

#[test]
fn auxiliary_responses_do_not_overwrite_last_main_prompt_tokens() {
    let mut summary = response(
        2,
        "summary",
        None,
        Some(json!({"prompt_tokens": 500, "completion_tokens": 100, "total_tokens": 600})),
    );
    summary.payload["purpose"] = json!("context_summary");
    let projected = project(
        &[
            response(
                1,
                "main-1",
                None,
                Some(
                    json!({"prompt_tokens": 100_000, "completion_tokens": 200, "total_tokens": 100_200}),
                ),
            ),
            summary,
        ],
        &configuration(Some(1_000_000), "declared"),
        &RuntimeSettings::default(),
    );
    assert_eq!(projected["totals"]["prompt_tokens"], 100_500);
    assert_eq!(projected["budget"]["last_prompt_tokens"], 100_000);
    assert_eq!(projected["budget"]["remaining_context_tokens"], 900_000);
}

#[test]
fn compaction_history_and_predicted_trigger_are_projected_without_summary_body() {
    let mut snap = snapshot(10, Some(450_000));
    snap.payload["purpose"] = json!("main");
    snap.payload["projection_version"] = json!(4);
    snap.payload["context_estimate_before_tokens"] = json!(920_000);
    snap.payload["context_estimate_tokens"] = json!(310_000);
    snap.payload["context_plan_summary"] = json!({
        "l1": {"transforms": [1, 2], "replaced_bytes": 12000},
        "l2": {"covered": {"count": 18}, "summary_asset": {"sha256": "abc123", "bytes": 512}}
    });
    let summary = event(
        11,
        "context.summary",
        json!({
            "status": "ok",
            "mode": "manual",
            "reused": true,
            "main_snapshot_event_id": snap.event_id,
            "covered_count": 18,
            "summary_asset": {"sha256": "abc123", "bytes": 512},
            "secret_text": "NEVER_SURFACE"
        }),
    );
    let failed = event(
        12,
        "context.summary",
        json!({"status": "failed", "mode": "automatic", "reason": "summary_timeout"}),
    );
    let projected = project(
        &[snap, summary, failed],
        &configuration(Some(1_000_000), "declared"),
        &RuntimeSettings::default(),
    );
    let comp = &projected["compaction"];
    assert_eq!(comp["predicted_trigger"]["enabled"], true);
    assert_eq!(comp["predicted_trigger"]["current_request_bytes"], 450_000);
    assert!(
        comp["predicted_trigger"]["soft_pressure_bytes"]
            .as_u64()
            .unwrap()
            > 0
    );
    assert_eq!(comp["history_total"], 2);
    let rows = comp["history"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    // Newest first
    assert_eq!(rows[0]["seq"], "12");
    assert_eq!(rows[0]["outcome"], "failed");
    assert_eq!(rows[0]["reason"], "summary_timeout");
    assert_eq!(rows[1]["seq"], "10");
    assert_eq!(rows[1]["mode"], "manual");
    assert_eq!(rows[1]["outcome"], "reused");
    assert_eq!(rows[1]["saved_bytes"], 610_000);
    assert!(!comp.to_string().contains("NEVER_SURFACE"));
}

#[test]
fn predicted_trigger_prefers_protocol_prompt_tokens_and_calibrates() {
    let selection = json!({"provider_id": "deepseek", "model_id": "deepseek-chat"});
    let mut s1 = snapshot(1, Some(105_706));
    s1.payload["purpose"] = json!("main");
    s1.payload["selection"] = selection.clone();
    s1.payload["provider_config"] = json!({"max_output_tokens": 131_072});
    s1.payload["context_estimator"] = json!(crate::compaction::ESTIMATOR);
    s1.payload["context_estimate_tokens"] = json!(28_000 + 131_072 + 256);

    let r1 = event(
        2,
        "model.response",
        json!({
            "purpose": "main",
            "snapshot_event_id": s1.event_id,
            "usage": {"prompt_tokens": 31_686, "completion_tokens": 50, "total_tokens": 31_736}
        }),
    );

    let projected = project(
        &[s1.clone(), r1.clone()],
        &configuration(Some(1_000_000), "declared"),
        &RuntimeSettings::default(),
    );
    let trig = &projected["compaction"]["predicted_trigger"];
    assert_eq!(trig["unit"], "tokens");
    assert_eq!(trig["strict_limit_tokens"], 800_000);
    assert_eq!(trig["soft_pressure_tokens"], 500_000);
    assert_eq!(trig["current_input_tokens"], 31_686);
    assert_eq!(trig["current_source"], "protocol");
    assert_eq!(trig["soft_pressure_percent"], 6.3);
    assert_eq!(projected["last"]["estimated_input_tokens"], 28_000);

    // Custom soft_trigger_pct updates predicted soft threshold without moving 80% hard limit.
    let mut custom_settings = RuntimeSettings::default();
    custom_settings.compaction.soft_trigger_pct = Some(38);
    let projected_custom = project(
        &[s1.clone(), r1.clone()],
        &configuration(Some(1_000_000), "declared"),
        &custom_settings,
    );
    let trig_custom = &projected_custom["compaction"]["predicted_trigger"];
    assert_eq!(trig_custom["strict_limit_tokens"], 800_000);
    assert_eq!(trig_custom["soft_pressure_tokens"], 380_000);
    assert_eq!(trig_custom["soft_pressure_percent"], 8.3);

    // Next snapshot in flight before response arrives: calibrated = 31_686 + (38_000 - 28_000) = 41_686.
    let mut s2 = snapshot(3, Some(145_000));
    s2.payload["purpose"] = json!("main");
    s2.payload["selection"] = selection;
    s2.payload["provider_config"] = json!({"max_output_tokens": 131_072});
    s2.payload["context_estimator"] = json!(crate::compaction::ESTIMATOR);
    s2.payload["context_estimate_tokens"] = json!(38_000 + 131_072 + 256);

    let projected2 = project(
        &[s1, r1, s2],
        &configuration(Some(1_000_000), "declared"),
        &RuntimeSettings::default(),
    );
    let trig2 = &projected2["compaction"]["predicted_trigger"];
    assert_eq!(projected2["budget"]["reported_input_tokens"], 31_686);
    assert_eq!(trig2["current_input_tokens"], 41_686);
    assert_eq!(
        projected2["budget"]["remaining_input_tokens"],
        1_000_000 - 131_072 - 256 - 41_686
    );
    assert_eq!(trig2["current_source"], "protocol_calibrated");
}

#[test]
fn model_switch_does_not_apply_the_old_prompt_to_a_new_window() {
    let mut config = configuration(Some(128_000), "declared");
    config["output_reserve_tokens"] = json!(8_192);
    config["selection"] = json!({"provider_id":"gateway","model_id":"small"});
    let mut main = snapshot(1, Some(1_500_000));
    main.payload["selection"] = json!({"provider_id":"gateway","model_id":"large"});
    let reply = response(
        2,
        "old",
        Some(&main),
        Some(json!({"prompt_tokens":500_000})),
    );
    for history in [vec![main.clone()], vec![main, reply]] {
        let usage = project(&history, &config, &RuntimeSettings::default());
        let budget = &usage["budget"];
        assert_eq!(budget["context_window"], 128_000);
        assert_eq!(budget["input_limit_tokens"], 128_000 - 8_192 - 256);
        for field in [
            "current_input_tokens",
            "reported_input_tokens",
            "remaining_context_tokens",
            "remaining_input_tokens",
        ] {
            assert!(budget[field].is_null(), "{field}: {budget}");
        }
        let trigger = &usage["compaction"]["predicted_trigger"];
        assert!(trigger["current_input_tokens"].is_null());
        assert!(trigger["current_request_bytes"].is_null());
        if history.len() == 2 {
            assert_eq!(budget["last_prompt_tokens"], 500_000);
        }
    }
}

#[test]
fn empty_prompt_counter_is_not_reported_against_a_previous_snapshot() {
    let mut first = snapshot(1, Some(100_000));
    first.payload["selection"] = json!({"provider_id":"gateway","model_id":"one"});
    let mut second = snapshot(3, Some(120_000));
    second.payload["selection"] = first.payload["selection"].clone();
    let reply = response(
        2,
        "first",
        Some(&first),
        Some(json!({"prompt_tokens":30_000})),
    );
    let empty = response(4, "second", Some(&second), Some(json!({"prompt_tokens":0})));
    let usage = project(
        &[first, reply, second, empty],
        &configuration(Some(1_000_000), "declared"),
        &RuntimeSettings::default(),
    );
    assert_eq!(usage["totals"]["prompt_tokens"], 30_000);
    assert!(usage["budget"]["reported_input_tokens"].is_null());
    assert_eq!(usage["budget"]["current_input_estimated"], true);
    assert!(usage["budget"]["current_input_tokens"].as_u64().unwrap() > 0);
}

#[test]
fn calibration_follows_the_wire_model_and_protocol_behind_a_catalog_entry() {
    let mut first = snapshot(1, None);
    first.payload = json!({
        "purpose":"main","selection":{"provider_id":"gateway","model_id":"default"},
        "provider_config":{"profile":"open_ai","model":"alpha","idle_timeout_ms":2000},
        "context_estimator":crate::compaction::ESTIMATOR,"context_estimate_tokens":28_000+256
    });
    let reply = event(
        2,
        "model.response",
        json!({
            "purpose":"main","snapshot_event_id":first.event_id,"usage":{"prompt_tokens":31_000}
        }),
    );
    for (profile, model, expected) in [
        ("open_ai", "alpha", 41_000),
        ("open_ai", "beta", 38_000),
        ("open_ai_responses", "alpha", 38_000),
    ] {
        let mut next = snapshot(3, None);
        next.payload = first.payload.clone();
        next.payload["context_estimate_tokens"] = json!(38_000 + 256);
        next.payload["provider_config"] =
            json!({"profile":profile,"model":model,"idle_timeout_ms":2200});
        let usage = project(
            &[first.clone(), reply.clone(), next],
            &configuration(Some(100_000), "declared"),
            &RuntimeSettings::default(),
        );
        assert_eq!(usage["budget"]["current_input_tokens"], expected);
        assert_eq!(
            usage["compaction"]["predicted_trigger"]["current_input_tokens"],
            expected
        );
        assert_eq!(usage["budget"]["last_prompt_tokens"], 31_000);
        assert_eq!(
            usage["budget"]["reported_input_tokens"],
            if expected == 41_000 {
                json!(31_000)
            } else {
                Value::Null
            }
        );
    }
}

#[test]
fn predicted_trigger_scopes_anchors_by_projection_version() {
    let selection = json!({"provider_id": "deepseek", "model_id": "deepseek-chat"});
    let mut s1 = snapshot(1, Some(2_600_000));
    s1.payload["purpose"] = json!("main");
    s1.payload["projection_version"] = json!(2);
    s1.payload["selection"] = selection.clone();
    s1.payload["provider_config"] = json!({"max_output_tokens": 131_072});
    s1.payload["context_estimator"] = json!(crate::compaction::ESTIMATOR);
    s1.payload["context_estimate_tokens"] = json!(670_000 + 131_072 + 256);

    let r1 = event(
        2,
        "model.response",
        json!({
            "purpose": "main",
            "snapshot_event_id": s1.event_id,
            "usage": {"prompt_tokens": 783_000, "completion_tokens": 50, "total_tokens": 783_050}
        }),
    );

    let mut s2 = snapshot(3, Some(2_200_000));
    s2.payload["purpose"] = json!("main");
    s2.payload["projection_version"] = json!(3);
    s2.payload["selection"] = selection.clone();
    s2.payload["provider_config"] = json!({"max_output_tokens": 131_072});
    s2.payload["context_estimator"] = json!(crate::compaction::ESTIMATOR);
    s2.payload["context_estimate_tokens"] = json!(560_000 + 131_072 + 256);

    let r2 = event(
        4,
        "model.response",
        json!({
            "purpose": "main",
            "snapshot_event_id": s2.event_id,
            "usage": {"prompt_tokens": 610_000, "completion_tokens": 50, "total_tokens": 610_050}
        }),
    );

    // Next in-flight pv=2 snapshot must calibrate against pv=2 anchor (783K + 5K = 788K),
    // not the pv=3 anchor (610K + 115K = 725K).
    let mut s3 = snapshot(5, Some(2_620_000));
    s3.payload["purpose"] = json!("main");
    s3.payload["projection_version"] = json!(2);
    s3.payload["selection"] = selection;
    s3.payload["provider_config"] = json!({"max_output_tokens": 131_072});
    s3.payload["context_estimator"] = json!(crate::compaction::ESTIMATOR);
    s3.payload["context_estimate_tokens"] = json!(675_000 + 131_072 + 256);

    let projected = project(
        &[s1, r1, s2, r2, s3],
        &configuration(Some(1_000_000), "declared"),
        &RuntimeSettings::default(),
    );
    let trig = &projected["compaction"]["predicted_trigger"];
    assert_eq!(trig["current_input_tokens"], 788_000);
    assert_eq!(trig["current_source"], "protocol_calibrated");
}

#[test]
fn compaction_history_folds_unchanged_pv3_and_reports_pure_input_tokens() {
    let mk_pv3 = |seq: u64, transforms: u64, replaced: u64, before_total: u64, after_total: u64| {
        let mut s = snapshot(seq, Some(2_000_000));
        s.payload["purpose"] = json!("main");
        s.payload["projection_version"] = json!(3);
        s.payload["provider_config"] = json!({"max_output_tokens": 131_072});
        s.payload["context_estimator"] = json!(crate::compaction::ESTIMATOR);
        s.payload["context_estimate_before_tokens"] = json!(before_total);
        s.payload["context_estimate_tokens"] = json!(after_total);
        s.payload["context_plan_summary"] = json!({
            "l1": {"transforms": transforms, "replaced_bytes": replaced},
            "l2": null
        });
        s
    };
    // before_total = 900_000 -> input_before = 900_000 - 131_072 - 256 = 768_672 <= strict_limit 800_000
    // so trigger must be "soft_pressure", NOT falsely labeled "hard_gate", and displayed tokens must
    // exclude output_reserve + 256 to match the pure-input threshold scale.
    let s1 = mk_pv3(10, 57, 250_000, 900_000, 790_000);
    let s2 = mk_pv3(11, 57, 250_000, 902_000, 792_000);
    let s3 = mk_pv3(12, 58, 260_000, 905_000, 793_000);

    let projected = project(
        &[s1, s2, s3],
        &configuration(Some(1_000_000), "declared"),
        &RuntimeSettings::default(),
    );
    let plan = &projected["compaction"]["plan"];
    assert_eq!(plan["before_estimate_tokens"], 905_000 - 131_072 - 256);
    assert_eq!(plan["after_estimate_tokens"], 793_000 - 131_072 - 256);

    // s2 reuses s1's exact L1 signature and folds into s1 with reused_steps=1.
    let rows = projected["compaction"]["history"].as_array().unwrap();
    assert_eq!(projected["compaction"]["history_total"], 2);
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["seq"], "12");
    assert_eq!(rows[0]["outcome"], "applied");
    assert_eq!(rows[0]["trigger"], "soft_pressure");
    assert_eq!(rows[0]["before_bytes"], 905_000 - 131_072 - 256);
    assert_eq!(rows[0]["after_bytes"], 793_000 - 131_072 - 256);
    assert_eq!(rows[0]["saved_bytes"], 112_000);
    assert!(rows[0].get("reused_steps").is_none());

    assert_eq!(rows[1]["seq"], "10");
    assert_eq!(rows[1]["outcome"], "applied");
    assert_eq!(rows[1]["trigger"], "soft_pressure");
    assert_eq!(rows[1]["before_bytes"], 900_000 - 131_072 - 256);
    assert_eq!(rows[1]["after_bytes"], 790_000 - 131_072 - 256);
    assert_eq!(rows[1]["saved_bytes"], 110_000);
    assert_eq!(rows[1]["reused_steps"], 1);
    assert_eq!(rows[1]["latest_seq"], "11");
    assert_eq!(rows[1]["l1_transforms"], 57);
    assert!(rows[1].get("l1_added").is_none());
    assert!(rows[1].get("l1_reused").is_none());
}

#[test]
fn compaction_history_tracks_visible_previews_across_a_checkpoint_and_equal_size_swaps() {
    let checkpoint = event(
        1,
        "request.snapshot",
        json!({
            "purpose":"main", "projection_version":4,
            "context_plan_summary":{
                "l1":{"transforms":64},
                "l2":{"covered":{"count":69},"summary_asset":{"sha256":"summary"}}
            },
            "l1_preview_delta":{"added":51,"reused":0}
        }),
    );
    let id = checkpoint.event_id;
    let tail = |seq: u64, parent: Uuid, added: u64| {
        event(
            seq,
            "request.snapshot",
            json!({
                "purpose":"main", "projection_version":3,
                (crate::projection::CHECKPOINT_FIELD): parent,
                "context_plan_summary":{"l1":{"transforms":51,"replaced_bytes":300_000}},
                "l1_preview_delta":{"added":added,"reused":51-added}
            }),
        )
    };
    let history = [
        checkpoint,
        tail(2, id, 0),
        tail(3, id, 0),
        tail(4, id, 3),
        tail(5, id, 0),
        tail(6, Uuid::new_v4(), 0),
    ];
    let comp = compaction_projection(&history, None);
    let rows = comp["history"].as_array().unwrap();
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[2]["seq"], "1");
    assert_eq!(rows[2]["l1_transforms"], 64);
    assert_eq!(rows[2]["l1_added"], 51);
    assert_eq!(rows[2]["l1_reused"], 0);
    assert_eq!(rows[2]["reused_steps"], 2);
    assert_eq!(rows[1]["seq"], "4");
    assert_eq!(rows[1]["l1_added"], 3);
    assert_eq!(rows[1]["l1_reused"], 48);
    assert_eq!(rows[1]["reused_steps"], 1);
    assert_eq!(rows[0]["seq"], "6");
    assert_eq!(rows[0]["l1_added"], 0);
    assert_eq!(rows[0]["l1_reused"], 51);
}

#[test]
fn compaction_history_folds_consecutive_pv4_reuses_and_breaks_on_failure() {
    let mk_pv4 = |seq: u64, sha: &str, reused: bool| {
        let mut s = snapshot(seq, Some(1_000_000));
        s.payload["purpose"] = json!("main");
        s.payload["projection_version"] = json!(4);
        s.payload["provider_config"] = json!({"max_output_tokens": 128_000});
        s.payload["context_estimator"] = json!(crate::compaction::ESTIMATOR);
        s.payload["context_estimate_before_tokens"] = json!(650_000 + 128_000 + 256);
        s.payload["context_estimate_tokens"] = json!(220_000 + 128_000 + 256);
        s.payload["context_plan_summary"] = json!({
            "l1": {"transforms": 4, "replaced_bytes": 40_000},
            "l2": {"covered": {"count": 20}, "summary_asset": {"sha256": sha, "bytes": 512}}
        });
        let summary = event(
            seq + 1,
            "context.summary",
            json!({
                "status": "ok",
                "mode": "automatic",
                "reused": reused,
                "main_snapshot_event_id": s.event_id,
                "covered_count": 20,
                "summary_asset": {"sha256": sha, "bytes": 512},
            }),
        );
        (s, summary)
    };
    let (s1, sum1) = mk_pv4(10, "sha_a", false);
    let (s2, sum2) = mk_pv4(12, "sha_a", true);
    let (s3, sum3) = mk_pv4(14, "sha_a", true);
    let failed = event(
        16,
        "context.summary",
        json!({"status": "failed", "mode": "automatic", "reason": "summary_timeout"}),
    );
    let (s4, sum4) = mk_pv4(18, "sha_a", true);

    let projected = project(
        &[s1, sum1, s2, sum2, s3, sum3, failed, s4, sum4],
        &configuration(Some(1_000_000), "declared"),
        &RuntimeSettings::default(),
    );
    let rows = projected["compaction"]["history"].as_array().unwrap();
    assert_eq!(rows.len(), 3);
    // Newest first: post-failure reuse (not folded across failure), failure row, initial applied + 2 reuses.
    assert_eq!(rows[0]["seq"], "18");
    assert_eq!(rows[0]["outcome"], "reused");
    assert_eq!(rows[0]["before_bytes"], 650_000);
    assert_eq!(rows[0]["after_bytes"], 220_000);
    assert_eq!(rows[1]["seq"], "16");
    assert_eq!(rows[1]["outcome"], "failed");
    assert_eq!(rows[2]["seq"], "10");
    assert_eq!(rows[2]["outcome"], "applied");
    assert_eq!(rows[2]["reused_steps"], 2);
    assert_eq!(rows[2]["latest_seq"], "14");
}

#[test]
fn compaction_projection_handles_legacy_estimators_manual_reuse_and_model_switch_reserve() {
    // 1. Legacy `_plus_output_plus_256` estimator still subtracts reserve + 256 so
    //    700K input + 128K reserve + 256 = 828_256 stays classified as soft_pressure (< 800K).
    let mut legacy = snapshot(10, Some(2_000_000));
    legacy.payload["purpose"] = json!("main");
    legacy.payload["projection_version"] = json!(3);
    legacy.payload["selection"] = json!({"provider_id": "big", "model_id": "m1"});
    legacy.payload["provider_config"] = json!({"max_output_tokens": 128_000});
    legacy.payload["context_estimator"] = json!("bytes_3_2_plus_output_plus_256");
    legacy.payload["context_estimate_before_tokens"] = json!(700_000 + 128_000 + 256);
    legacy.payload["context_estimate_tokens"] = json!(420_000 + 128_000 + 256);
    legacy.payload["context_plan_summary"] = json!({
        "l1": {"transforms": 8, "replaced_bytes": 40_000},
        "l2": null
    });

    // 2. Explicit manual /compact reusing an automatic L2 summary must NOT fold into the automatic row.
    let mk_pv4 = |seq: u64, mode: &str, reused: bool| {
        let mut s = snapshot(seq, Some(1_000_000));
        s.payload["purpose"] = json!("main");
        s.payload["projection_version"] = json!(4);
        s.payload["selection"] = json!({"provider_id": "big", "model_id": "m1"});
        s.payload["provider_config"] = json!({"max_output_tokens": 128_000});
        s.payload["context_estimator"] = json!(crate::compaction::ESTIMATOR);
        s.payload["context_estimate_before_tokens"] = json!(600_000 + 128_000 + 256);
        s.payload["context_estimate_tokens"] = json!(200_000 + 128_000 + 256);
        s.payload["context_plan_summary"] = json!({
            "l1": {"transforms": 2, "replaced_bytes": 10_000},
            "l2": {"covered": {"count": 12}, "summary_asset": {"sha256": "sha_same", "bytes": 256}}
        });
        let summary = event(
            seq + 1,
            "context.summary",
            json!({
                "status": "ok",
                "mode": mode,
                "reused": reused,
                "main_snapshot_event_id": s.event_id,
                "covered_count": 12,
                "summary_asset": {"sha256": "sha_same", "bytes": 256},
            }),
        );
        (s, summary)
    };
    let (s_auto, sum_auto) = mk_pv4(20, "automatic", false);
    let (s_manual, sum_manual) = mk_pv4(22, "manual", true);

    // 3. Switching to a smaller 128K default_fallback model must ignore the previous
    //    model's 128K reserve and clamp fallback max_output_tokens to window/4 = 32K.
    let switched_config = json!({
        "selection": {"provider_id": "small", "model_id": "m2"},
        "capabilities": {
            "context_window": 128_000,
            "context_window_source": "declared",
            "max_output_tokens": 131_072,
            "max_output_source": "default_fallback",
        }
    });
    let projected = project(
        &[legacy, s_auto, sum_auto, s_manual, sum_manual],
        &switched_config,
        &RuntimeSettings::default(),
    );
    let rows = projected["compaction"]["history"].as_array().unwrap();
    assert_eq!(
        rows.len(),
        3,
        "manual reuse must remain a separate history row"
    );
    assert_eq!(rows[0]["seq"], "22");
    assert_eq!(rows[0]["mode"], "manual");
    assert_eq!(rows[0]["outcome"], "reused");
    assert_eq!(rows[1]["seq"], "20");
    assert_eq!(rows[1]["mode"], "automatic");
    assert!(rows[1].get("reused_steps").is_none());
    assert_eq!(rows[2]["seq"], "10");
    assert_eq!(rows[2]["before_bytes"], 700_000);
    assert_eq!(rows[2]["after_bytes"], 420_000);

    // strict_limit for 128K window with clamped 32K reserve = min(128K - 32K - 256, 80%*128K) = 95_744.
    assert_eq!(
        projected["compaction"]["predicted_trigger"]["strict_limit_tokens"],
        95_744
    );
}

#[test]
fn predicted_trigger_never_falls_back_from_pv2_to_compacted_pv4_anchor() {
    let selection = json!({"provider_id": "deepseek", "model_id": "deepseek-chat"});
    let mut s1 = snapshot(1, Some(400_000));
    s1.payload["purpose"] = json!("main");
    s1.payload["projection_version"] = json!(4);
    s1.payload["selection"] = selection.clone();
    s1.payload["provider_config"] = json!({"max_output_tokens": 131_072});
    s1.payload["context_estimator"] = json!(crate::compaction::ESTIMATOR);
    s1.payload["context_estimate_tokens"] = json!(100_000 + 131_072 + 256);

    let r1 = event(
        2,
        "model.response",
        json!({
            "purpose": "main",
            "snapshot_event_id": s1.event_id,
            "usage": {"prompt_tokens": 75_000, "completion_tokens": 50, "total_tokens": 75_050}
        }),
    );

    // An in-flight raw pv=2 snapshot with no prior pv=2 anchor must NOT subtract 25K
    // using the pv=4 anchor; it stays on the uncalibrated script_heuristic (210_000).
    let mut s2 = snapshot(3, Some(861_000));
    s2.payload["purpose"] = json!("main");
    s2.payload["projection_version"] = json!(2);
    s2.payload["selection"] = selection;
    s2.payload["provider_config"] = json!({"max_output_tokens": 131_072});
    s2.payload["context_estimator"] = json!(crate::compaction::ESTIMATOR);
    s2.payload["context_estimate_tokens"] = json!(210_000 + 131_072 + 256);

    let projected = project(
        &[s1, r1, s2],
        &configuration(Some(1_000_000), "declared"),
        &RuntimeSettings::default(),
    );
    let trig = &projected["compaction"]["predicted_trigger"];
    assert_eq!(trig["current_input_tokens"], 210_000);
    assert_eq!(trig["current_source"], "script_heuristic");
}

#[test]
fn automatic_skips_fold_only_for_the_same_reason_without_masking_other_outcomes() {
    let skip = |seq, reason: &str| {
        event(
            seq,
            "audit.note",
            json!({
                "action":"automatic_compact_skipped", "reason":reason
            }),
        )
    };
    let history = [
        skip(1, "l2_recent_window"),
        snapshot(2, Some(123)),
        skip(3, "l2_recent_window"),
        skip(4, "l2_protected_tool"),
        event(
            5,
            "audit.note",
            json!({"action":"manual_compact_failed","reason":"l2_protected_tool"}),
        ),
        skip(6, "l2_protected_tool"),
        event(
            7,
            "audit.note",
            json!({"action":"automatic_compact_failed","reason":"l2_summary_invalid_output"}),
        ),
        skip(8, "l2_protected_tool"),
    ];
    let comp = compaction_projection(&history, None);
    let rows = comp["history"].as_array().unwrap();
    assert_eq!(rows.len(), 6);
    assert_eq!(rows[5]["skip_count"], 2);
    assert_eq!(rows[5]["latest_seq"], "3");
    assert_eq!(rows[4]["reason"], "l2_protected_tool");
    assert_eq!(rows[3]["mode"], "manual");
    assert_eq!(rows[1]["outcome"], "failed");
    assert_eq!(rows[0]["outcome"], "skipped");
    assert_eq!(comp["summary_requests"], 0);
}

#[test]
fn automatic_skips_with_unchanged_l1_fold_by_reason_and_step() {
    let mut history = vec![];
    for (index, reason) in ["l2_recent_window", "l2_recent_window", "l2_protected_tool"]
        .iter()
        .enumerate()
    {
        let step = Uuid::new_v4();
        let seq = index as u64 * 2 + 1;
        history.push(event(
            seq,
            "audit.note",
            json!({
                "action":"automatic_compact_skipped","step_id":step,"reason":reason
            }),
        ));
        history.push(event(
            seq + 1,
            "request.snapshot",
            json!({
                "purpose":"main","step_id":step,"projection_version":3,
                "context_plan_summary":{"l1":{"transforms":1,"replaced_bytes":20000}}
            }),
        ));
    }
    let comp = compaction_projection(&history, None);
    let rows = comp["history"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[1]["outcome"], "applied");
    assert_eq!(rows[1]["l2_skip"], "l2_recent_window");
    assert_eq!(rows[1]["reused_steps"], 1);
    assert_eq!(rows[0]["l2_skip"], "l2_protected_tool");
}
