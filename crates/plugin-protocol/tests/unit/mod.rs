use super::*;
#[test]
fn ids_and_envelopes() {
    assert!(validate_request(&request("x", "system.info", json!({}))).is_ok());
    assert!(validate_request(&notification("system.info", json!({}))).is_ok());
    assert!(validate_request(&json!({"jsonrpc":"2.0","id":true,"method":"x"})).is_err());
    assert!(validate_request(&json!({"jsonrpc":"1.0","id":1,"method":"x"})).is_err());
    assert!(validate_request(&request(1, "x", json!(3))).is_err());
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
