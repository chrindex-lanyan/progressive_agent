use super::*;
#[test]
fn account_refresh_preserves_retry_after_without_extending_inference_retries() {
    use inference_error::{MAX_RETRY_AFTER, retry_after, uncapped_retry_after};
    assert_eq!(retry_after("137"), Some(MAX_RETRY_AFTER));
    assert_eq!(
        uncapped_retry_after("137"),
        Some(std::time::Duration::from_secs(137))
    );
    assert_eq!(uncapped_retry_after("unknown"), None);
}

#[test]
fn ids_and_envelopes() {
    assert!(validate_request(&request("x", "system.info", json!({}))).is_ok());
    assert!(validate_request(&notification("system.info", json!({}))).is_ok());
    assert!(validate_request(&json!({"jsonrpc":"2.0","id":true,"method":"x"})).is_err());
    assert!(validate_request(&json!({"jsonrpc":"1.0","id":1,"method":"x"})).is_err());
    assert!(validate_request(&request(1, "x", json!(3))).is_err());
}
#[test]
fn oversized_response_error_keeps_only_an_id_that_fits() {
    let id = json!("list:metadata");
    for (id, expected) in [
        (id.clone(), id),
        (Value::String("x".repeat(MAX_FRAME_BYTES)), Value::Null),
    ] {
        let line = response_too_large_line(id);
        assert!(line.len() <= MAX_FRAME_BYTES);
        let frame: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(frame["id"], expected);
        assert_eq!(frame["error"]["code"], -32041);
    }
}
#[test]
fn client_control_is_not_business_payload() {
    let reference = Uuid::from_u128(1);
    let forwarded = ForwardRequest {
        client_ref: reference,
        request: request(1, "session.list", json!({})),
    };
    let value = serde_json::to_value(forwarded).unwrap();
    assert_eq!(value["client_ref"], reference.to_string());
    assert!(value["request"]["params"].get("client_ref").is_none());
    assert!(
        serde_json::from_value::<ClientReference>(json!({"client_ref":reference,"role":"root"}))
            .is_err()
    );
}
