//! Model-facing call metadata. Provider/journal arguments stay byte-for-byte
//! intact; only the execution and presentation views remove this field.
use super::{AssetRef, RuntimeService, Uuid, core_tool_name, parse, problem, verified_asset};
use serde::de::{MapAccess, Visitor};
use serde_json::{Value, json, value::RawValue};
use std::borrow::Cow;

pub(crate) const VERSION_FIELD: &str = "tool_description_version";

/// A session generation, not a per-call preference. Unmarked sessions retain
/// V1; unmarked request snapshots can also contain the earlier native schemas.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Version {
    Legacy = 0,
    RequiredV1 = 1,
    OptionalV2 = 2,
}

impl Version {
    pub(crate) fn from_marker(payload: &Value) -> Result<Option<Self>, crate::wire::RpcError> {
        match crate::storage::tool_description_version(payload)
            .map_err(|_| problem("unsupported tool description version"))?
        {
            None => Ok(None),
            Some(0) => Ok(Some(Self::Legacy)),
            Some(1) => Ok(Some(Self::RequiredV1)),
            Some(2) => Ok(Some(Self::OptionalV2)),
            _ => Err(problem("unsupported tool description version")),
        }
    }

    pub(crate) fn from_creation(
        event: &crate::journal::JournalEvent,
    ) -> Result<Self, crate::wire::RpcError> {
        if event.kind != "session.created" || event.seq != "1" {
            return Err(problem("missing tool description session generation"));
        }
        Ok(Self::from_marker(&event.payload)?.unwrap_or(Self::RequiredV1))
    }

    pub(super) fn from_snapshot(
        store: &super::Storage,
        snapshot: &super::JournalEvent,
    ) -> Result<Self, crate::wire::RpcError> {
        if let Some(version) = Self::from_marker(&snapshot.payload)? {
            return Ok(version);
        }
        Ok(
            if frozen_tools(store, snapshot)?
                .iter()
                .any(has_current_schema)
            {
                Self::RequiredV1
            } else {
                Self::Legacy
            },
        )
    }
}

pub(super) fn session_version(
    store: &super::Storage,
    session: Uuid,
) -> Result<Version, crate::wire::RpcError> {
    let creation = store
        .events(session, 0, 1)?
        .into_iter()
        .next()
        .ok_or_else(|| problem("missing tool description session generation"))?;
    Version::from_creation(&creation)
}

impl RuntimeService {
    pub(super) async fn tool_description_version(
        &self,
        session: Uuid,
    ) -> Result<Version, crate::wire::RpcError> {
        self.db(move |store| session_version(store, session)).await
    }

    /// Resolve once for an entire response batch, not once per unlabeled slot.
    pub(super) async fn required_descriptions(
        &self,
        session: Uuid,
        snapshot: Uuid,
    ) -> Result<std::collections::HashSet<String>, crate::wire::RpcError> {
        self.db(move |store| {
            let event = store
                .event_status(session, snapshot)?
                .filter(|event| event.kind == "request.snapshot")
                .ok_or_else(|| problem("missing tool description snapshot"))?;
            snapshot_requirements(store, &event)
        })
        .await
    }
}

fn snapshot_requirements(
    store: &super::Storage,
    snapshot: &super::JournalEvent,
) -> Result<std::collections::HashSet<String>, crate::wire::RpcError> {
    // The owning request is authoritative even in mixed-generation history.
    // V2 never requires decorative text, so no tools asset is needed here.
    if Version::from_marker(&snapshot.payload)? == Some(Version::OptionalV2) {
        return Ok(std::collections::HashSet::new());
    }
    Ok(frozen_tools(store, snapshot)?
        .iter()
        .filter(|entry| has_current_schema(entry))
        .filter_map(|entry| entry["function"]["name"].as_str())
        .map(|name| core_tool_name(name).to_owned())
        .collect())
}

pub(super) fn frozen_tools(
    store: &super::Storage,
    snapshot: &super::JournalEvent,
) -> Result<Vec<Value>, crate::wire::RpcError> {
    let reference: AssetRef = parse(snapshot.payload["tools_asset"].clone())?;
    serde_json::from_slice(&verified_asset(
        &|reference| store.read_asset(reference),
        &reference,
    )?)
    .map_err(|_| problem("invalid frozen tool definitions"))
}

pub(super) fn frozen_main_offers(
    store: &super::Storage,
    snapshot: &super::JournalEvent,
    run: uuid::Uuid,
    step: uuid::Uuid,
    name: &str,
) -> Result<bool, crate::wire::RpcError> {
    if snapshot.kind != "request.snapshot"
        || snapshot.payload["purpose"] != "main"
        || snapshot.payload["run_id"] != serde_json::json!(run)
        || snapshot.payload["step_id"] != serde_json::json!(step)
        || snapshot.payload["tool_name_mapping"][super::wire_tool_name(name)] != name
    {
        return Ok(false);
    }
    let tools = frozen_tools(store, snapshot)?;
    Ok(super::RuntimeService::tool_name_mapping(&tools) == snapshot.payload["tool_name_mapping"])
}

pub(super) fn required_for(entry: &Value, name: &str) -> bool {
    entry["function"]["name"]
        .as_str()
        .is_some_and(|wire| core_tool_name(wire) == name)
        && has_current_schema(entry)
}

const FIELD: &str = "description";
const MAX_CHARS: usize = 80;

fn schema() -> Value {
    json!({"type":"string","minLength":1,"maxLength":MAX_CHARS,
        "description":"Brief user-facing purpose or reason for this call, in the user's language. Do not copy the command or include secrets."})
}

pub(super) fn add_schema(definition: &mut Value) {
    let parameters = &mut definition["function"]["parameters"];
    parameters["properties"][FIELD] = schema();
    if parameters["required"].is_null() {
        parameters["required"] = json!([]);
    }
    let required = parameters["required"]
        .as_array_mut()
        .expect("tool required array");
    if !required.iter().any(|key| key == FIELD) {
        required.push(json!(FIELD));
    }
}

/// Only opaque primary command/job actions accept model-written V2 labels.
/// Other tools keep deterministic UI titles; this list is stable per version.
pub(super) fn optional_title_tool(name: &str) -> bool {
    matches!(core_tool_name(name), "command.execute" | "job.start")
}

pub(super) fn apply_schema(definition: &mut Value, version: Version) {
    match version {
        Version::Legacy => {}
        Version::RequiredV1 => add_schema(definition),
        Version::OptionalV2 => {
            let name = definition["function"]["name"]
                .as_str()
                .unwrap_or("")
                .to_owned();
            let optional = optional_title_tool(&name);
            if optional || has_current_schema(definition) {
                let parameters = &mut definition["function"]["parameters"];
                if let Some(properties) = parameters["properties"].as_object_mut() {
                    properties.remove(FIELD);
                }
                if let Some(required) = parameters["required"].as_array_mut() {
                    required.retain(|key| key != FIELD);
                }
            }
            if optional {
                definition["function"]["parameters"]["properties"][FIELD] = json!({
                    "type":"string", "minLength":1, "maxLength":32,
                    "description":"Optional short action label in the user's language. No secrets or reasoning."
                });
            }
        }
    }
}

/// Evaluate a display label already extracted by `split`. Historical rules stay frozen.
pub(super) fn display_title_allowed(name: &str, title: &str, version: Version) -> bool {
    version != Version::OptionalV2
        || (optional_title_tool(name)
            && !title.trim().is_empty()
            && title.chars().count() <= 32
            && !title.chars().any(char::is_control))
}

/// Apply only to a presentation copy, never provider or journal arguments.
/// The marker also tells the UI not to turn raw paths/queries into card titles.
pub(super) fn restrict_display(message: &mut Value, version: Version) {
    if version != Version::OptionalV2 {
        return;
    }
    if let Some(calls) = message.get_mut("tool_calls").and_then(Value::as_array_mut) {
        for call in calls {
            let allowed = call["function"]["name"].as_str().is_some_and(|name| {
                call["display_description"]
                    .as_str()
                    .is_some_and(|title| display_title_allowed(name, title, version))
            });
            if let Some(object) = call.as_object_mut() {
                if !allowed {
                    object.remove("display_description");
                }
                object.insert("display_title_policy".into(), json!("optional_v2"));
            }
        }
    }
}

pub(super) fn has_current_schema(definition: &Value) -> bool {
    // Legacy command/job already carried a differently worded schema.
    definition["function"]["parameters"]["properties"][FIELD] == schema()
        && definition["function"]["parameters"]["required"]
            .as_array()
            .is_some_and(|required| required.iter().any(|key| key == FIELD))
}

struct Arguments<'a>(Vec<(String, &'a RawValue)>);

impl<'de> serde::Deserialize<'de> for Arguments<'de> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Object;
        impl<'de> Visitor<'de> for Object {
            type Value = Arguments<'de>;
            fn expecting(&self, fmt: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                fmt.write_str("a tool argument object")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut entries = Vec::new();
                while let Some(entry) = map.next_entry()? {
                    entries.push(entry);
                }
                Ok(Arguments(entries))
            }
        }
        deserializer.deserialize_map(Object)
    }
}

/// External tools own all fields unless the frozen schema requires PA's
/// legacy title. In particular, description can be a required business input.
pub(super) fn split_call<'a>(
    name: &str,
    raw: &'a str,
    legacy_title: bool,
) -> (Cow<'a, str>, Option<String>) {
    if !legacy_title && super::approval::is_external_tool_name(name) {
        return (Cow::Borrowed(raw), None);
    }
    split(raw)
}

pub(crate) fn split(raw: &str) -> (Cow<'_, str>, Option<String>) {
    let Ok(Arguments(entries)) = serde_json::from_str(raw) else {
        return (Cow::Borrowed(raw), None);
    };
    let mut descriptions = entries.iter().filter(|(key, _)| key == FIELD);
    let Some((_, description)) = descriptions.next() else {
        return (Cow::Borrowed(raw), None);
    };
    let title = if descriptions.next().is_none() {
        serde_json::from_str::<String>(description.get())
            .ok()
            .filter(|text| {
                !text.trim().is_empty()
                    && text.chars().count() <= MAX_CHARS
                    && !text.chars().any(char::is_control)
            })
    } else {
        None
    };
    // Preserve nested raw values and repeated business keys. Going through
    // Value would silently collapse duplicates before strict SSH/image parsers.
    let mut business = String::from("{");
    for (key, value) in entries.into_iter().filter(|(key, _)| key != FIELD) {
        if business.len() != 1 {
            business.push(',');
        }
        business.push_str(&serde_json::to_string(&key).expect("encode JSON key"));
        business.push(':');
        business.push_str(value.get());
    }
    business.push('}');
    (Cow::Owned(business), title)
}

pub(crate) fn business_arguments(raw: &str) -> Cow<'_, str> {
    split(raw).0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn batch_title_requirements_use_owning_snapshot_and_skip_v2_assets() {
        let root = tempfile::tempdir().unwrap();
        let mut store =
            super::super::Storage::open(&root.path().join("data"), root.path()).unwrap();
        let session = store
            .create_session(Uuid::new_v4(), "title fixture")
            .unwrap();
        let mut snapshot = store.events(session.id, 0, 1).unwrap().remove(0);
        snapshot.kind = "request.snapshot".into();
        // No tools_asset exists: V2 must not attempt to read it.
        snapshot.payload = json!({VERSION_FIELD:2});
        assert!(snapshot_requirements(&store, &snapshot).unwrap().is_empty());
        snapshot.payload[VERSION_FIELD] = json!(3);
        assert_eq!(
            snapshot_requirements(&store, &snapshot)
                .unwrap_err()
                .message,
            "unsupported tool description version"
        );
        let mut required = json!({"function":{"name":"file_read","parameters":{
            "properties":{},"required":[]}}});
        add_schema(&mut required);
        let optional = json!({"function":{"name":"job_start","parameters":{
            "properties":{},"required":[]}}});
        let tools = store
            .put_asset(&serde_json::to_vec(&json!([required, optional])).unwrap())
            .unwrap();
        // A new V2 session does not override an unmarked/V1 owning request.
        for marker in [None, Some(json!(1))] {
            snapshot.payload = json!({"tools_asset":tools});
            if let Some(marker) = marker {
                snapshot.payload[VERSION_FIELD] = marker;
            }
            assert_eq!(
                snapshot_requirements(&store, &snapshot).unwrap(),
                std::collections::HashSet::from(["file.read".to_owned()])
            );
        }
    }

    #[test]
    fn title_generations_keep_v1_and_strip_only_v2_decoration() {
        let original = json!({"function":{"name":"command_execute","parameters":{
            "properties":{"description":{"type":"string"},"scripts":{"type":"array"}},
            "required":["description","scripts"]}}});
        let mut v1 = original.clone();
        apply_schema(&mut v1, Version::RequiredV1);
        assert!(has_current_schema(&v1));
        assert_eq!(v1["function"]["parameters"]["properties"][FIELD], schema());
        let mut v2 = original.clone();
        apply_schema(&mut v2, Version::OptionalV2);
        assert!(!has_current_schema(&v2));
        assert_eq!(v2["function"]["parameters"]["required"], json!(["scripts"]));
        assert_eq!(
            v2["function"]["parameters"]["properties"][FIELD]["maxLength"],
            32
        );
        assert_eq!(
            v2["function"]["parameters"]["properties"]["scripts"],
            original["function"]["parameters"]["properties"]["scripts"]
        );
        for name in ["file_read", "file_write"] {
            let mut definition = v1.clone();
            definition["function"]["name"] = json!(name);
            apply_schema(&mut definition, Version::OptionalV2);
            assert!(
                definition["function"]["parameters"]["properties"]
                    .get(FIELD)
                    .is_none()
            );
            assert_eq!(
                definition["function"]["parameters"]["required"],
                json!(["scripts"])
            );
        }
        let mut legacy = original.clone();
        apply_schema(&mut legacy, Version::Legacy);
        assert_eq!(legacy, original);
        assert_eq!(Version::from_marker(&json!({})).unwrap(), None);
        assert_eq!(
            Version::from_marker(&json!({VERSION_FIELD:2})).unwrap(),
            Some(Version::OptionalV2)
        );
        for marker in [json!(3), json!(-1), json!("2"), Value::Null] {
            assert!(Version::from_marker(&json!({VERSION_FIELD:marker})).is_err());
        }
    }

    #[test]
    fn v2_display_uses_only_short_allowlisted_labels_without_mutating_history() {
        let original = json!({"tool_calls":[
            {"function":{"name":"file_read"},"display_description":"private path"},
            {"function":{"name":"command_execute"},"display_description":"检查构建"},
            {"function":{"name":"job_start"},"display_description":"界".repeat(33)}
        ]});
        let mut legacy = original.clone();
        restrict_display(&mut legacy, Version::RequiredV1);
        assert_eq!(legacy, original);
        let mut display = original.clone();
        restrict_display(&mut display, Version::OptionalV2);
        let calls = display["tool_calls"].as_array().unwrap();
        assert!(calls[0].get("display_description").is_none());
        assert_eq!(calls[1]["display_description"], "检查构建");
        assert!(calls[2].get("display_description").is_none());
        assert!(
            calls
                .iter()
                .all(|call| call["display_title_policy"] == "optional_v2")
        );
        assert_eq!(
            original["tool_calls"][0]["display_description"],
            "private path"
        );
    }

    #[test]
    fn tool_description_split_preserves_business_values_and_strict_duplicate_detection() {
        let raw = r#"{ "path": "old", "description": "Read example", "path":"latest", "nested":{"description":"business"}}"#;
        let (business, title) = split(raw);
        assert_eq!(title.as_deref(), Some("Read example"));
        assert_eq!(
            business,
            r#"{"path":"old","path":"latest","nested":{"description":"business"}}"#
        );
        assert!(matches!(split(r#"{ "path": "old" }"#).0, Cow::Borrowed(_)));
        assert!(
            split(r#"{"description":"a","description":"b"}"#)
                .1
                .is_none()
        );
    }

    #[test]
    fn external_schema_and_preview_keep_business_fields() {
        for name in ["plugin_demo__ping", "mcp__demo__ping"] {
            let def = json!({"function":{"name":name,"parameters":{
                "properties":{"description":{"type":"string"},"names":{"items":{"enum":["file.read"]}}},
                "required":["description"]
            }}});
            let wire =
                super::super::wire_definitions_with_version(vec![def.clone()], Version::OptionalV2);
            assert_eq!(wire, vec![def]);
            let raw = r#"{"description":"business input"}"#;
            let original = json!({"tool_calls":[{"function":{"name":name,"arguments":raw}}]});
            for version in [Version::RequiredV1, Version::OptionalV2] {
                let (preview, _, _) =
                    super::super::presentation_message_sections(&original, true, Some(version));
                let call = &preview["tool_calls"][0];
                if version == Version::OptionalV2 {
                    assert_eq!(call["function"]["arguments"], raw);
                    assert!(call.get("display_description").is_none());
                } else {
                    assert_eq!(call["function"]["arguments"], "{}");
                    assert_eq!(call["display_description"], "business input");
                }
            }
        }
    }

    #[test]
    fn tool_description_survives_argument_preview_truncation() {
        let raw = json!({"content":"界".repeat(12_000),"description":"保存示例","path":"示例.txt"})
            .to_string();
        let original = json!({"tool_calls":[{"function":{"name":"file_write","arguments":raw}}]});
        let (presentation, clipped) = super::super::presentation_message(&original, true);
        assert!(clipped);
        let call = &presentation["tool_calls"][0];
        assert_eq!(call["display_description"], "保存示例");
        assert_eq!(call["display_path"], "示例.txt");
        assert!(original["tool_calls"][0].get("display_path").is_none());
        let (other, _) = super::super::presentation_message(&original, false);
        assert!(other["tool_calls"][0].get("display_path").is_none());
        assert!(
            call["function"]["arguments"].as_str().unwrap().len()
                <= super::super::TRANSCRIPT_TOOL_ARGS_BYTES
        );
        assert!(
            original["tool_calls"][0]
                .get("display_description")
                .is_none()
        );
    }
}
