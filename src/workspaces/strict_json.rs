//! Preserve the ingress contract: duplicate members are rejected at every depth.
use serde::{
    Deserialize, Deserializer,
    de::{self, MapAccess, SeqAccess, Visitor},
};
use serde_json::{Map, Value};
use std::fmt;

struct UniqueValue(Value);
impl<'de> Deserialize<'de> for UniqueValue {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct UniqueVisitor;
        impl<'de> Visitor<'de> for UniqueVisitor {
            type Value = UniqueValue;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("JSON without duplicate members")
            }
            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(UniqueValue(Value::Null))
            }
            fn visit_bool<E: de::Error>(self, v: bool) -> Result<Self::Value, E> {
                Ok(UniqueValue(v.into()))
            }
            fn visit_i64<E: de::Error>(self, v: i64) -> Result<Self::Value, E> {
                Ok(UniqueValue(v.into()))
            }
            fn visit_u64<E: de::Error>(self, v: u64) -> Result<Self::Value, E> {
                Ok(UniqueValue(v.into()))
            }
            fn visit_f64<E: de::Error>(self, v: f64) -> Result<Self::Value, E> {
                serde_json::Number::from_f64(v)
                    .map(|v| UniqueValue(Value::Number(v)))
                    .ok_or_else(|| E::custom("invalid JSON number"))
            }
            fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
                Ok(UniqueValue(v.into()))
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let mut values = Vec::new();
                while let Some(UniqueValue(value)) = seq.next_element()? {
                    values.push(value);
                }
                Ok(UniqueValue(Value::Array(values)))
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut values = Map::new();
                while let Some(key) = map.next_key::<String>()? {
                    if values.contains_key(&key) {
                        return Err(de::Error::custom("duplicate JSON member"));
                    }
                    let UniqueValue(value) = map.next_value()?;
                    values.insert(key, value);
                }
                Ok(UniqueValue(Value::Object(values)))
            }
        }
        deserializer.deserialize_any(UniqueVisitor)
    }
}

pub(crate) fn parse(bytes: &[u8]) -> Result<Value, serde_json::Error> {
    serde_json::from_slice::<UniqueValue>(bytes).map(|value| value.0)
}

#[cfg(test)]
mod tests {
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
}
