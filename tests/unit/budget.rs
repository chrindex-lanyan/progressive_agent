use super::*;

fn event(kind: &str, payload: Value) -> JournalEvent {
    JournalEvent {
        schema_version: 2,
        event_id: Uuid::new_v4(),
        session_id: Uuid::new_v4(),
        seq: "1".into(),
        kind: kind.into(),
        created_at: "2026-11-07T00:00:00Z".into(),
        payload,
        checksum: None,
    }
}
fn price() -> ModelPrice {
    ModelPrice {
        selection: ModelSelection {
            provider_id: "local".into(),
            model_id: "test".into(),
        },
        version: "v1".into(),
        currency: "USD".into(),
        input_per_million: 2.0,
        output_per_million: 4.0,
        cached_input_per_million: Some(0.5),
    }
}
fn admission() -> Admission {
    Admission {
        request_id: Uuid::new_v4(),
        run_id: Uuid::new_v4(),
        purpose: "main".into(),
        selection: price().selection,
        request_bytes: 100,
        output_tokens: 20,
        reserved_tokens: 120,
        max_requests: Some(2),
        max_tokens: Some(200),
        price: Some(price()),
    }
}
fn opened() -> JournalEvent {
    event("budget.opened", json!(LegacyUsage::default()))
}

#[test]
fn concurrent_reservations_and_missing_usage_never_spend_twice() {
    let a = admission();
    let mut history = vec![opened(), event("budget.admitted", json!(a))];
    let ledger = Ledger::from_events(&history).unwrap();
    assert_eq!(
        ledger.refusal(Some(2), Some(200), 120),
        Some("cumulative_token_budget")
    );
    history.push(event(
        "budget.settled",
        json!({"request_id":a.request_id,"status":"failed","usage":null}),
    ));
    let ledger = Ledger::from_events(&history).unwrap();
    assert_eq!(ledger.charged_tokens(), 120);
    let p = ledger.projection(&BudgetSettings::default(), &history);
    assert_eq!(p["unknown_usage_requests"], 1);
    assert_eq!(p["reported_tokens"], 0);
    assert_eq!(p["cost_status"], "unknown");
    assert_eq!(p["failed_requests"], 1);
}

#[test]
fn observed_retries_match_unique_admissions_across_evidence_order() {
    let mut a = admission();
    a.max_tokens = None;
    let mut member = a.clone();
    member.request_id = Uuid::new_v4();
    member.purpose = "member".into();
    let retry = |id, run, ordinal| {
        event(
            "model.request.started",
            json!({"attempt_id":id,"run_id":run,"attempt":ordinal}),
        )
    };
    let mut history = vec![
        retry(a.request_id, a.run_id, 1),
        opened(),
        event("budget.admitted", json!(a)),
        event("budget.admitted", json!(member)),
        retry(member.request_id, member.run_id, 1),
        retry(Uuid::new_v4(), a.run_id, 2),
        retry(a.request_id, Uuid::new_v4(), 2),
        event(
            "model.request.started",
            json!({"attempt_id":member.request_id}),
        ),
    ];
    let ledger = Ledger::from_events(&history).unwrap();
    let projection = ledger.projection(&BudgetSettings::default(), &history);
    assert_eq!(projection["recorded_retry_requests"], 1);
    assert_eq!(projection["requests"], 2);
    assert_eq!(projection["charged_tokens"], 240);
    assert_eq!(projection["by_purpose"], json!({"main":1,"member":1}));
    let count = |history: &[JournalEvent]| {
        ledger.projection(&BudgetSettings::default(), history)["recorded_retry_requests"].clone()
    };
    assert_eq!(count(&history[1..]), 0);
    history.push(retry(a.request_id, a.run_id, 1));
    assert_eq!(count(&history), 1);
}

#[test]
fn settlement_releases_reservation_and_frozen_price_is_used() {
    let a = admission();
    let history = vec![
        opened(),
        event("budget.admitted", json!(a)),
        event(
            "budget.settled",
            json!({"request_id":a.request_id,"status":"completed","usage":{"prompt_tokens":10,"completion_tokens":5,"total_tokens":15,"prompt_cache_hit_tokens":4}}),
        ),
    ];
    let ledger = Ledger::from_events(&history).unwrap();
    assert_eq!(ledger.charged_tokens(), 15);
    assert_eq!(ledger.refusal(Some(2), Some(200), 120), None);
    let mut new_price = price();
    new_price.input_per_million = 10000.0;
    let p = ledger.projection(
        &BudgetSettings {
            prices: vec![new_price],
            ..Default::default()
        },
        &history,
    );
    assert!((p["cost_estimates"][0]["total"].as_f64().unwrap() - 0.000034).abs() < 1e-12);
}

#[test]
fn price_requires_complete_usage_and_optional_cache_counter() {
    assert_eq!(price().estimate(&json!({"total_tokens":10})), None);
    assert_eq!(
        price().estimate(&json!({"prompt_tokens":10,"completion_tokens":1})),
        None
    );
    assert_eq!(
        price().estimate(
            &json!({"prompt_tokens":10,"completion_tokens":1,"prompt_cache_hit_tokens":11})
        ),
        None
    );
}

#[test]
fn price_and_limit_validation_rejects_ambiguous_or_unbounded_values() {
    assert!(
        BudgetSettings {
            max_tokens: Some(0),
            ..Default::default()
        }
        .validate()
        .is_err()
    );
    assert!(
        BudgetSettings {
            prices: vec![price(), price()],
            ..Default::default()
        }
        .validate()
        .is_err()
    );
    let mut p = price();
    p.input_per_million = f64::NAN;
    assert!(p.validate().is_err());
}

#[test]
fn ledger_rejects_reordered_duplicate_and_over_budget_evidence() {
    let a = admission();
    let mut history = vec![opened(), event("budget.admitted", json!(a))];
    history.push(event("budget.admitted", json!(a)));
    assert!(Ledger::from_events(&history).is_err());
    let mut b = admission();
    b.request_id = Uuid::new_v4();
    *history.last_mut().unwrap() = event("budget.admitted", json!(b));
    assert!(Ledger::from_events(&history).is_err());
    assert!(
        Ledger::from_events(&[
            opened(),
            event(
                "budget.settled",
                json!({"request_id":a.request_id,"status":"completed","usage":null})
            )
        ])
        .is_err()
    );
}

#[test]
fn legacy_retries_summaries_and_unknown_are_not_zero() {
    let snapshot = Uuid::new_v4();
    let history = vec![
        event(
            "model.request.started",
            json!({"snapshot_event_id":snapshot}),
        ),
        event(
            "model.request.started",
            json!({"snapshot_event_id":snapshot}),
        ),
        event(
            "context.summary",
            json!({"snapshot_event_id":snapshot,"status":"ok","usage":{"prompt_tokens":3,"completion_tokens":2}}),
        ),
    ];
    let mut requests = LegacyRequests::default();
    for event in &history {
        requests.observe(event);
    }
    let legacy = requests.finish();
    assert_eq!(legacy.requests, 2);
    assert_eq!(legacy.reported_tokens, 5);
    assert_eq!(legacy.unknown_usage_requests, 1);
    let ledger = Ledger {
        legacy,
        ..Default::default()
    };
    assert_eq!(
        ledger.refusal(None, Some(10000), 10),
        Some("cumulative_legacy_usage_unknown")
    );
    assert_eq!(
        ledger.refusal(Some(2), None, 10),
        Some("cumulative_request_budget")
    );
}

#[test]
fn not_sent_can_release_tokens_but_never_refunds_request_admission() {
    let a = admission();
    let history = vec![
        opened(),
        event("budget.admitted", json!(a)),
        event(
            "budget.settled",
            json!({"request_id":a.request_id,"status":"not_sent","usage":null}),
        ),
    ];
    let ledger = Ledger::from_events(&history).unwrap();
    assert_eq!(ledger.request_count(), 1);
    assert_eq!(ledger.charged_tokens(), 0);
    assert_eq!(
        ledger.projection(&Default::default(), &history)["unpriced_requests"],
        0
    );
}

#[test]
fn reported_overrun_is_preserved_and_blocks_next_request() {
    let a = admission();
    let history = vec![
        opened(),
        event("budget.admitted", json!(a)),
        event(
            "budget.settled",
            json!({"request_id":a.request_id,"status":"completed","usage":{"total_tokens":500}}),
        ),
    ];
    let ledger = Ledger::from_events(&history).unwrap();
    assert_eq!(ledger.charged_tokens(), 500);
    assert_eq!(
        ledger.refusal(None, Some(200), 1),
        Some("cumulative_token_budget")
    );
    assert_eq!(
        total_tokens(&json!({"total_tokens":2,"prompt_tokens":10,"completion_tokens":5})),
        Some(15)
    );
}

#[test]
fn retired_historical_purposes_reconcile_cleanly() {
    for purpose in ["subagent", "auto_approval", "kb_organization"] {
        let mut a = admission();
        a.purpose = purpose.into();
        let history = vec![
            opened(),
            event("budget.admitted", json!(a)),
            event(
                "budget.settled",
                json!({"request_id": a.request_id, "status": "completed", "usage": {"total_tokens": 12}}),
            ),
        ];
        let ledger = Ledger::from_events(&history).unwrap();
        assert_eq!(ledger.request_count(), 1);
        assert_eq!(ledger.charged_tokens(), 12);
    }
}
