use super::*;
#[test]
fn duplicate_envelopes_nested_members_and_escaped_names_are_rejected() {
    for value in [
        r#"{"method":"system.info","method":"session.create"}"#,
        r#"{"params":{"title":"a","title":"b"}}"#,
        r#"[{"a":1,"\u0061":2}]"#,
        r#"{"result":{},"result":null}"#,
    ] {
        assert!(parse(value.as_bytes()).is_err(), "{value}");
    }
}
#[test]
fn valid_values_preserve_types_and_distinct_object_scopes() {
    let raw=br#"{"values":[null,true,false,1,-2,1.25,18446744073709551615,"text"],"a":{"x":1},"b":{"x":2}}"#;
    assert_eq!(
        parse(raw).unwrap(),
        serde_json::from_slice::<Value>(raw).unwrap()
    );
    for invalid in [b"NaN".as_slice(), b"1e999", b"{} {}", br#""\ud800""#] {
        assert!(parse(invalid).is_err());
    }
    assert!(parse(format!("{}0{}", "[".repeat(150), "]".repeat(150)).as_bytes()).is_err());
}
