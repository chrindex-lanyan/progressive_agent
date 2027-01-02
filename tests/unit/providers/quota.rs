use super::*;
use crate::providers::chat::http_error;

fn snapshot() -> Snapshot {
    serde_json::from_value(json!({
        "windows":[
            {"period":"week","remaining_percent":76.0,"reset_at_ms":90_000},
            {"period":"five_hour","remaining_percent":0.0,"reset_at_ms":5_000,
                "models":["m3"], "provider_message":"private"},
            {"period":"other","minutes":7,"model_specific":true,"unlimited":true,"models":["m4"]}
        ],
        "credits":2.75, "user_id":"private"
    }))
    .unwrap()
}

#[test]
fn subscription_snapshot_is_scoped_to_wire_model_and_only_exposes_display_fields() {
    let mut entry = Entry::default();
    entry.record(Ok(snapshot()), 1_000);
    let mut report = json!({});
    entry.present(&mut report, "m3", 1_000);
    assert_eq!(
        report,
        json!({
            "updated_at_ms":1000, "stale":false, "credits":2.75,
            "windows":[
                {"period":"week","remaining_percent":76.0,"reset_at_ms":90_000},
                {"period":"five_hour","remaining_percent":0.0,"reset_at_ms":5_000}
            ]
        })
    );
    entry.present(&mut report, "m4", 1_000);
    assert_eq!(
        report["windows"][1],
        json!({
            "period":"other","minutes":7,"model_specific":true,"unlimited":true
        })
    );
    assert_eq!(report["windows"].as_array().unwrap().len(), 2);
}

#[test]
fn expiry_and_forced_refresh_coalesce_without_background_polling() {
    let mut entry = Entry::default();
    let first = Instant::now();
    assert!(entry.needs_query(first, false, 1_000));
    entry.record(Ok(snapshot()), 1_000);
    let after = entry.last_query.unwrap() + Duration::from_millis(1);
    assert!(!entry.needs_query(first, true, 1_000));
    assert!(!entry.needs_query(after, false, 2_000));
    assert!(entry.needs_query(after, true, 2_000));
    assert!(entry.needs_query(after, false, 5_000));
    // A provider that keeps returning a previous reset does not trigger a tight loop.
    entry.record(Ok(snapshot()), 6_000);
    let after = entry.last_query.unwrap() + Duration::from_secs(1);
    assert!(!entry.needs_query(after, false, 7_000));
    assert!(entry.needs_query(after + Duration::from_secs(60), false, 67_000));
}

#[test]
fn server_backoff_preserves_only_unexpired_values_and_does_not_change_inference() {
    let mut entry = Entry::default();
    entry.record(Ok(snapshot()), 1_000);
    let failure = http_error(429).with_retry_after(Duration::from_secs(137));
    assert_eq!(failure.retry_after(), Some(Duration::from_secs(60)));
    entry.record(Err(failure), 2_000);
    let after = entry.last_query.unwrap() + Duration::from_secs(80);
    assert!(!entry.needs_query(after, true, 82_000));
    assert!(entry.needs_query(after + Duration::from_secs(57), false, 139_000));
    let mut report = json!({});
    entry.present(&mut report, "m3", 82_000);
    assert_eq!(report["error"], "rate_limited");
    assert_eq!(report["retry_at_ms"], 139_000);
    assert_eq!(report["stale"], true);
    assert_eq!(report["updated_at_ms"], 1_000);
    assert_eq!(report["windows"][0]["remaining_percent"], 76.0);
    assert!(report["windows"][1]["remaining_percent"].is_null());
    entry.record(Ok(snapshot()), 139_000);
    assert!(entry.retry_at_ms.is_none() && entry.error.is_none());
}

#[test]
fn only_matching_accounts_are_invalidated() {
    let registry = ProviderRegistry::new(ProviderCatalog::default()).unwrap();
    let a = Account::OAuth("first".into());
    let b = Account::OAuth("second".into());
    let plan = Account::Plan("first".into());
    let first = registry
        .quota
        .slot(&a, CredentialFingerprint::PluginAccount);
    let second = registry
        .quota
        .slot(&b, CredentialFingerprint::PluginAccount);
    let key = registry
        .quota
        .slot(&plan, CredentialFingerprint::Environment);
    registry.clear_oauth_quota("first");
    assert!(!registry.quota.current(&a, &first));
    assert!(registry.quota.current(&b, &second));
    assert!(registry.quota.current(&plan, &key));
}

#[test]
fn failures_are_sanitized_and_cannot_be_mistaken_for_exhaustion() {
    for (failure, reason) in [
        (http_error(401), "unauthorized"),
        (http_error(403), "unauthorized"),
        (fail("configuration", "quota_unauthorized"), "unauthorized"),
        (
            fail("configuration", "oauth_session_expired"),
            "unauthorized",
        ),
        (fail("protocol", "invalid_json"), "invalid_response"),
        (
            fail("protocol", "quota_invalid_response"),
            "invalid_response",
        ),
        (fail("timeout", "plugin_timeout"), "timeout"),
        (fail("transport", "private"), "unavailable"),
    ] {
        let mut entry = Entry::default();
        entry.record(Err(failure), 1_000);
        let mut result = json!({"windows":[]});
        entry.present(&mut result, "model", 1_000);
        assert_eq!(result, json!({"windows":[], "error":reason}));
    }
}
