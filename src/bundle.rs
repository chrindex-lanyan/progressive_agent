//! Bounded M1 evidence bundles. Verification is not authentication or execution authority.
//! No extraction, registry/environment lookup, model/tool invocation, or state import.
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::{self, Cursor, Read, Seek, SeekFrom, Write};

use chrono::{SecondsFormat, Utc};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use zip::{CompressionMethod, ZipArchive, ZipWriter, write::SimpleFileOptions};

use crate::journal::{
    ApprovalRecord, AssetRef, InputRecord, ModelSelection, RunRecord, SessionControls,
    SessionMetadata, VerificationRecord, event_impact,
};
use crate::storage::{JournalEvent, SessionInfo, Storage};
use crate::wire::RpcError;

pub const MAX_BUNDLE_BYTES: usize = 16 * 1024 * 1024;
const MAX_ENTRY_BYTES: usize = 16 * 1024 * 1024;
const MAX_TOTAL_BYTES: usize = 128 * 1024 * 1024;
const MAX_ENTRIES: usize = 4096;
const MAX_EVENTS: usize = 65_536;
const MAX_LINE_BYTES: usize = 1024 * 1024;

/// Full preserves evidence; metadata-only omits content, not all sensitive metadata.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RedactionMode {
    #[default]
    Full,
    MetadataOnly,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct ExportOptions {
    pub redaction: RedactionMode,
}

pub struct BuiltExport {
    pub bytes: Vec<u8>,
    pub filename: String,
    pub replay: Value,
    pub cutoff_seq: String,
    pub event_count: u64,
    pub redacted: bool,
}
impl std::fmt::Debug for BuiltExport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BuiltExport")
            .field("byte_count", &self.bytes.len())
            .field("filename", &self.filename)
            .field("cutoff_seq", &self.cutoff_seq)
            .field("event_count", &self.event_count)
            .field("redacted", &self.redacted)
            .finish_non_exhaustive()
    }
}

const FULL_NOTICE: &str =
    "Session evidence only; observations grant no execution or import authority; not a full backup";
const METADATA_NOTICE: &str = "Metadata may remain sensitive; content omitted; not an authoritative journal, exact replay, or full backup";
const ZIP_INPUT_CHUNK: usize = 64 * 1024;

#[cfg(test)]
thread_local! {
    // Deterministic, thread-local cooperative cancellation; never a production switch.
    static CANCEL_HOOK: std::cell::Cell<Option<(&'static str, usize)>> = const { std::cell::Cell::new(None) };
}
fn checkpoint(cancel: &CancellationToken, stage: &'static str) -> Result<(), RpcError> {
    let _ = stage;
    #[cfg(test)]
    CANCEL_HOOK.with(|hook| {
        if let Some((target, remaining)) = hook.get()
            && target == stage
        {
            if remaining <= 1 {
                hook.set(None);
                cancel.cancel();
            } else {
                hook.set(Some((target, remaining - 1)));
            }
        }
    });
    if cancel.is_cancelled() {
        return Err(RpcError::new(crate::wire::CONFLICT, "export cancelled")
            .with_data(json!({"code":"export_cancelled"})));
    }
    Ok(())
}
fn read_step<T>(
    cancel: &CancellationToken,
    read: impl FnOnce() -> Result<T, RpcError>,
) -> Result<T, RpcError> {
    checkpoint(cancel, "read")?;
    let result = read();
    checkpoint(cancel, "read_done")?;
    result
}

#[derive(Serialize, Deserialize, Clone)]
pub struct ExportResult {
    pub archive: AssetRef,
    pub filename: String,
    pub replay: Value,
}

#[derive(Serialize, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
struct Manifest {
    version: u32,
    session_id: Uuid,
    projection_version: u32,
    exported_at: String,
    entries: Vec<Entry>,
    // Absent in legacy v1. v2 requires every field explicitly.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    scope: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cutoff_seq: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    event_count: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    redaction: Option<RedactionMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    redacted: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    not_full_backup: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    authoritative_journal: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    notice: Option<String>,
}

#[derive(Serialize, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
struct Entry {
    name: String,
    bytes: u64,
    sha256: String,
    required: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct State {
    version: u32,
    session_id: Uuid,
    controls: SessionControls,
    inputs: Vec<InputRecord>,
    runs: Vec<RunRecord>,
    approvals: Vec<ApprovalRecord>,
    // Observations only, never restored or interpreted as execution permission.
    #[serde(default)]
    session_metadata: Option<SessionMetadata>,
    #[serde(default)]
    verifications: Vec<VerificationRecord>,
}

/// Deliberately not JournalEvent: there is no payload, checksum or authority.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SummaryEvent {
    event_id: Uuid,
    seq: String,
    kind: String,
    created_at: String,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Summary {
    version: u32,
    scope: String,
    session_id: Uuid,
    workspace_id: Uuid,
    cutoff_seq: String,
    event_count: u64,
    created_at: String,
    updated_at: String,
    events: Vec<SummaryEvent>,
}

fn utc_time(value: &str) -> Result<String, RpcError> {
    chrono::DateTime::parse_from_rfc3339(value)
        .map(|time| {
            time.with_timezone(&Utc)
                .to_rfc3339_opts(SecondsFormat::Millis, true)
        })
        .map_err(|_| bad("invalid bundle timestamp"))
}
fn validate_range(
    manifest: &Manifest,
    session: Uuid,
    count: usize,
    cutoff: &str,
) -> Result<(), RpcError> {
    if manifest.version == 2
        && (manifest.scope.as_deref() != Some("session")
            || manifest.session_id != session
            || manifest.event_count != Some(count as u64)
            || manifest.cutoff_seq.as_deref() != Some(cutoff))
    {
        return Err(bad(
            "manifest scope, session, cutoff or event count mismatch",
        ));
    }
    Ok(())
}

fn bad(message: &'static str) -> RpcError {
    // Never reflect payloads, parser errors, filesystem paths or provider credentials.
    RpcError::invalid_params(message)
}
fn hash(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}
fn valid_hash(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
// Deserialize every JSON object through this visitor before constructing DTOs.
// Value alone silently keeps the last duplicate key, including nested objects.
struct StrictValue(Value);
impl<'de> Deserialize<'de> for StrictValue {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct StrictVisitor;
        impl<'de> serde::de::Visitor<'de> for StrictVisitor {
            type Value = StrictValue;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("JSON without duplicate object keys")
            }
            fn visit_bool<E: serde::de::Error>(self, v: bool) -> Result<Self::Value, E> {
                Ok(StrictValue(v.into()))
            }
            fn visit_i64<E: serde::de::Error>(self, v: i64) -> Result<Self::Value, E> {
                Ok(StrictValue(v.into()))
            }
            fn visit_u64<E: serde::de::Error>(self, v: u64) -> Result<Self::Value, E> {
                Ok(StrictValue(v.into()))
            }
            fn visit_f64<E: serde::de::Error>(self, v: f64) -> Result<Self::Value, E> {
                serde_json::Number::from_f64(v)
                    .map(|n| StrictValue(Value::Number(n)))
                    .ok_or_else(|| E::custom("invalid JSON number"))
            }
            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
                Ok(StrictValue(v.into()))
            }
            fn visit_string<E: serde::de::Error>(self, v: String) -> Result<Self::Value, E> {
                Ok(StrictValue(v.into()))
            }
            fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
                Ok(StrictValue(Value::Null))
            }
            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<Self::Value, A::Error> {
                let mut values = Vec::new();
                while let Some(StrictValue(value)) = seq.next_element()? {
                    values.push(value);
                }
                Ok(StrictValue(Value::Array(values)))
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<Self::Value, A::Error> {
                let mut values = serde_json::Map::new();
                while let Some(key) = map.next_key::<String>()? {
                    if values.contains_key(&key) {
                        return Err(serde::de::Error::custom("duplicate JSON key"));
                    }
                    let StrictValue(value) = map.next_value()?;
                    values.insert(key, value);
                }
                Ok(StrictValue(Value::Object(values)))
            }
        }
        deserializer.deserialize_any(StrictVisitor)
    }
}
fn decode<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, RpcError> {
    // from_slice retains serde_json's default recursion limit and rejects trailing input.
    let StrictValue(value) =
        serde_json::from_slice(bytes).map_err(|_| bad("invalid bundle JSON schema"))?;
    serde_json::from_value(value).map_err(|_| bad("invalid bundle JSON schema"))
}
fn parse<T: DeserializeOwned>(value: &Value) -> Result<T, RpcError> {
    serde_json::from_value(value.clone()).map_err(|_| bad("invalid bundle field schema"))
}
fn keys(value: &Value, allowed: &[&str]) -> Result<(), RpcError> {
    let object = value
        .as_object()
        .ok_or_else(|| bad("expected bundle object"))?;
    if object.keys().any(|key| !allowed.contains(&key.as_str())) {
        return Err(bad("unsupported bundle field schema"));
    }
    Ok(())
}
fn timestamp(value: &str) -> Result<(), RpcError> {
    chrono::DateTime::parse_from_rfc3339(value)
        .map(|_| ())
        .map_err(|_| bad("invalid bundle timestamp"))
}

/// A seekable bounded sink: ZIP headers/central directory and JSON serialization
/// are bounded during writes, not merely checked after allocating the output.
struct Bounded {
    inner: Cursor<Vec<u8>>,
    limit: usize,
}
impl Bounded {
    fn new(limit: usize) -> Self {
        Self {
            inner: Cursor::new(Vec::new()),
            limit,
        }
    }
    fn bytes(self) -> Vec<u8> {
        self.inner.into_inner()
    }
}
impl Write for Bounded {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if self
            .inner
            .position()
            .checked_add(bytes.len() as u64)
            .is_none_or(|end| end > self.limit as u64)
        {
            return Err(io::Error::other("bundle size limit"));
        }
        self.inner.write(bytes)
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
impl Seek for Bounded {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        let next = match pos {
            SeekFrom::Start(n) => i128::from(n),
            SeekFrom::Current(n) => i128::from(self.inner.position()) + i128::from(n),
            SeekFrom::End(n) => self.inner.get_ref().len() as i128 + i128::from(n),
        };
        if next < 0 || next > self.limit as i128 {
            return Err(io::Error::other("bundle seek limit"));
        }
        self.inner.seek(SeekFrom::Start(next as u64))
    }
}
fn encode<T: Serialize>(value: &T) -> Result<Vec<u8>, RpcError> {
    let mut sink = Bounded::new(MAX_ENTRY_BYTES);
    serde_json::to_writer(&mut sink, value)
        .map_err(|_| bad("bundle JSON exceeds limit or cannot serialize"))?;
    Ok(sink.bytes())
}
fn canonical(value: &Value) -> Value {
    match value {
        Value::Object(object) => {
            let mut entries: Vec<_> = object.iter().collect();
            entries.sort_by(|a, b| a.0.cmp(b.0));
            Value::Object(
                entries
                    .into_iter()
                    .map(|(k, v)| (k.clone(), canonical(v)))
                    .collect(),
            )
        }
        Value::Array(values) => Value::Array(values.iter().map(canonical).collect()),
        _ => value.clone(),
    }
}
fn event_hash(event: &JournalEvent) -> Result<String, RpcError> {
    let mut unsigned = event.clone();
    unsigned.checksum = None;
    let value = serde_json::to_value(unsigned).map_err(|_| bad("invalid event encoding"))?;
    Ok(hash(&encode(&canonical(&value))?))
}
fn has_restricted_original(event: &JournalEvent) -> bool {
    event.payload.get("root_image").is_some()
        || event
            .payload
            .get(crate::projection::shared_images::RECEIPT)
            .is_some()
}

fn validate_history(
    session: &SessionInfo,
    history: &[JournalEvent],
    cancel: &CancellationToken,
) -> Result<(), RpcError> {
    if session.id.is_nil()
        || session.workspace_id.is_nil()
        || history.is_empty()
        || history.len() > MAX_EVENTS
    {
        return Err(bad("invalid session identity or history count"));
    }
    timestamp(&session.created_at)?;
    timestamp(&session.updated_at)?;
    let mut ids = HashSet::new();
    for (index, event) in history.iter().enumerate() {
        checkpoint(cancel, "validate_event")?;
        if event.session_id != session.id
            || event.event_id.is_nil()
            || !ids.insert(event.event_id)
            || event.seq != (index + 1).to_string()
            || !event.payload.is_object()
        {
            return Err(bad("invalid event identity, sequence or payload"));
        }
        timestamp(&event.created_at)?;
        if (index == 0) != (event.kind == "session.created") {
            return Err(bad("invalid creation event position"));
        }
        match event.schema_version {
            1 if index == 0 && event.checksum.is_none() => {}
            2 => {
                if index != 0 && event_impact(&event.kind).is_none() {
                    return Err(bad("unknown event kind or impact"));
                }
                if event.checksum.as_deref() != Some(event_hash(event)?.as_str()) {
                    return Err(bad("event checksum mismatch"));
                }
            }
            _ => return Err(bad("unsupported event schema")),
        }
    }
    let first = &history[0];
    if first.schema_version == 1 {
        keys(&first.payload, &["operation_id", "session"])?;
    } else {
        keys(
            &first.payload,
            &[
                "operation_id",
                "session",
                "selection",
                "automatic_title",
                "tool_description_version",
            ],
        )?;
        if let Some(selection) = first.payload.get("selection") {
            validate_model_selection(selection)?;
        }
    }
    crate::storage::tool_description_version(&first.payload)
        .map_err(|_| bad("unsupported tool description version"))?;
    let operation: Uuid = parse(&first.payload["operation_id"])?;
    let frozen: SessionInfo = parse(&first.payload["session"])?;
    crate::storage::validate_title_provenance(first, &frozen)
        .map_err(|_| bad("invalid automatic session title history"))?;
    let title = crate::storage::projected_session_title(history)
        .map_err(|_| bad("invalid automatic session title history"))?;
    if operation.is_nil()
        || frozen.id != session.id
        || frozen.workspace_id != session.workspace_id
        || frozen.interactive != session.interactive
        || title != session.title
        || frozen.created_at != session.created_at
        || frozen.status != "idle"
        || frozen.updated_at != frozen.created_at
        || first.created_at != session.created_at
    {
        return Err(bad("creation event differs from session metadata"));
    }
    Ok(())
}

fn validate_model_selection(value: &Value) -> Result<(), RpcError> {
    keys(value, &["provider_id", "model_id"])?;
    let selection: ModelSelection = parse(value)?;
    for id in [&selection.provider_id, &selection.model_id] {
        if id.is_empty()
            || id.len() > 128
            || !id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"_.-".contains(&byte))
        {
            return Err(bad("invalid model selection"));
        }
    }
    Ok(())
}

type Dependencies = BTreeMap<String, (AssetRef, bool)>;

/// Retention preserves required/optional classification after validating history.
/// The caller separately verifies exact replay before expiring diagnostics.
#[cfg(target_os = "linux")]
pub(crate) fn retained_assets(
    session: &SessionInfo,
    history: &[JournalEvent],
    inputs: &[crate::journal::InputRecord],
    read: &dyn Fn(&AssetRef) -> Result<Vec<u8>, RpcError>,
) -> Result<Vec<(AssetRef, bool)>, RpcError> {
    let cancel = CancellationToken::new();
    validate_history(session, history, &cancel)?;
    let mut deps = dependencies(history, read, &cancel)?;
    input_attachment_dependencies(&mut deps, session.id, inputs, history, read)?;
    Ok(deps.into_values().collect())
}

fn input_attachment_dependencies(
    deps: &mut Dependencies,
    session: Uuid,
    inputs: &[crate::journal::InputRecord],
    history: &[JournalEvent],
    read: &dyn Fn(&AssetRef) -> Result<Vec<u8>, RpcError>,
) -> Result<(), RpcError> {
    crate::storage::input_documents::verify_history(
        session,
        inputs,
        history,
        read,
        &mut |asset| {
            checked_asset(read, asset)?;
            add(deps, &json!(asset), true)
        },
    )?;
    let records: BTreeMap<_, _> = inputs.iter().map(|input| (input.id, input)).collect();
    for input in inputs {
        if input.session_id != session {
            return Err(bad("image input session mismatch"));
        }
        crate::images::validate_inputs(&input.images).map_err(bad)?;
        if !input.images.is_empty() && input.origin != crate::journal::InputOrigin::User {
            return Err(bad("images outside direct user input"));
        }
        for image in &input.images {
            image
                .inline(&checked_asset(read, &image.asset)?)
                .map_err(bad)?;
            add(deps, &json!(image.asset), true)?;
        }
        if !input.images.is_empty()
            && input.consumed_by.is_some()
            && !history
                .iter()
                .any(|event| event.kind == "user.message" && event.event_id == input.id)
        {
            return Err(bad("consumed image input has no source event"));
        }
    }
    for event in history.iter().filter(|event| event.kind == "user.message") {
        let input = records.get(&event.event_id);
        if event.payload.get("images").is_some()
            || input.is_some_and(|input| !input.images.is_empty())
        {
            let input = input.ok_or_else(|| bad("image source input is missing"))?;
            let original = match (
                event.payload.get("original_content"),
                event.payload.get("original_content_asset"),
            ) {
                (Some(Value::String(text)), None) => text.clone(),
                (None, Some(asset)) => String::from_utf8(checked_asset(read, &reference(asset)?)?)
                    .map_err(|_| bad("invalid original image input text"))?,
                _ => return Err(bad("missing original image input text")),
            };
            if input.origin != crate::journal::InputOrigin::User
                || event.payload["images"] != json!(input.images)
                || event.payload["operation_id"] != json!(input.operation_id)
                || utc_time(
                    event.payload["created_at"]
                        .as_str()
                        .ok_or_else(|| bad("invalid image creation time"))?,
                )? != utc_time(&input.created_at)?
                || original != input.content
            {
                return Err(bad("image input and source event disagree"));
            }
            if let Some(snapshot) = input.consumed_by {
                let snapshot = history
                    .iter()
                    .find(|candidate| {
                        candidate.event_id == snapshot && candidate.kind == "request.snapshot"
                    })
                    .ok_or_else(|| bad("image input consumer snapshot is missing"))?;
                if !snapshot.payload["input_ids"]
                    .as_array()
                    .is_some_and(|ids| ids.contains(&json!(input.id)))
                {
                    return Err(bad("image input consumer snapshot disagrees"));
                }
            }
        }
    }
    Ok(())
}

fn reference(value: &Value) -> Result<AssetRef, RpcError> {
    keys(value, &["sha256", "bytes"])?;
    let reference: AssetRef = parse(value)?;
    if !valid_hash(&reference.sha256) || reference.bytes > MAX_ENTRY_BYTES as u64 {
        return Err(bad("invalid or oversized asset reference"));
    }
    Ok(reference)
}
fn add(deps: &mut Dependencies, value: &Value, required: bool) -> Result<(), RpcError> {
    let reference = reference(value)?;
    if let Some((old, old_required)) = deps.get_mut(&reference.sha256) {
        if old.bytes != reference.bytes {
            return Err(bad("conflicting asset lengths"));
        }
        *old_required |= required;
    } else {
        if deps.len() >= MAX_ENTRIES - 4 {
            return Err(bad("too many bundle dependencies"));
        }
        deps.insert(reference.sha256.clone(), (reference, required));
    }
    Ok(())
}
fn checked_asset(
    read: &dyn Fn(&AssetRef) -> Result<Vec<u8>, RpcError>,
    reference: &AssetRef,
) -> Result<Vec<u8>, RpcError> {
    let bytes = read(reference).map_err(|_| bad("required bundle asset unavailable"))?;
    if bytes.len() as u64 != reference.bytes || hash(&bytes) != reference.sha256 {
        return Err(bad("required bundle asset hash or length mismatch"));
    }
    Ok(bytes)
}
fn event_message(
    event: &JournalEvent,
    read: &dyn Fn(&AssetRef) -> Result<Vec<u8>, RpcError>,
) -> Result<Value, RpcError> {
    match (
        event.payload.get("message"),
        event.payload.get("message_asset"),
    ) {
        (Some(message), None) if message.is_object() => Ok(message.clone()),
        (None, Some(asset)) => decode(&checked_asset(read, &reference(asset)?)?),
        _ => Err(bad("ambiguous or missing authoritative message")),
    }
}
fn uuid_fields(value: &Value, fields: &[&str]) -> Result<(), RpcError> {
    for field in fields {
        if parse::<Uuid>(&value[*field])?.is_nil() {
            return Err(bad("nil bundle field identity"));
        }
    }
    Ok(())
}
fn validate_message(message: &Value) -> Result<(), RpcError> {
    crate::images::message_images(message).map_err(bad)?;
    crate::providers::continuation::validate_message(message)
        .map_err(|_| bad("invalid complete provider continuation"))?;
    keys(
        message,
        &[
            "role",
            "content",
            "reasoning_content",
            "tool_calls",
            "tool_call_id",
            "provider_continuation",
            "image_inputs",
        ],
    )?;
    if !message["role"]
        .as_str()
        .is_some_and(|r| matches!(r, "system" | "user" | "assistant" | "tool"))
    {
        return Err(bad("invalid message role"));
    }
    for field in ["content", "reasoning_content"] {
        if message
            .get(field)
            .is_some_and(|v| !v.is_string() && !v.is_null())
        {
            return Err(bad("invalid complete message text"));
        }
    }
    if message["role"] != "assistant" && !message["content"].is_string() {
        return Err(bad("missing complete message text"));
    }
    if message.get("tool_call_id").is_some_and(|v| !v.is_string()) {
        return Err(bad("invalid tool message identity"));
    }
    if let Some(calls) = message.get("tool_calls") {
        if message["role"] != "assistant" {
            return Err(bad("tool calls outside assistant message"));
        }
        let calls = calls
            .as_array()
            .ok_or_else(|| bad("invalid complete tool calls"))?;
        let mut ids = HashSet::new();
        for call in calls {
            keys(call, &["id", "type", "function"])?;
            keys(&call["function"], &["name", "arguments"])?;
            let id = call["id"]
                .as_str()
                .ok_or_else(|| bad("invalid complete tool id"))?;
            if id.is_empty()
                || !ids.insert(id)
                || call["type"] != "function"
                || call["function"]["name"]
                    .as_str()
                    .is_none_or(|name| name.is_empty())
                || !call["function"]["arguments"].is_string()
            {
                return Err(bad("invalid complete tool call"));
            }
        }
    }
    Ok(())
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BundleCallSlot {
    index: usize,
    provider_tool_id: String,
    call_id: Uuid,
    primary_result_event_id: Uuid,
    name: String,
    provider_tool_name: String,
    raw_arguments: String,
}
fn validate_snapshot_reminder(
    reminder: &Value,
    snapshot_run: &Value,
    messages: &[Value],
) -> Result<(), RpcError> {
    match reminder["rule_id"].as_str() {
        Some("tasknode.self_stop") => {
            keys(
                reminder,
                &[
                    "wake_id",
                    "event_id",
                    "run_id",
                    "rule_id",
                    "trigger",
                    "source_turn_id",
                    "tasknode_revision",
                    "kind",
                    "text",
                    "target_agent_id",
                    "created_at",
                    "injected_at",
                    "timezone",
                ],
            )?;
            uuid_fields(
                reminder,
                &[
                    "wake_id",
                    "event_id",
                    "run_id",
                    "source_turn_id",
                    "target_agent_id",
                ],
            )?;
            if reminder["run_id"] != *snapshot_run
                || reminder["trigger"] != "self_stop"
                || reminder["kind"] != "tasknode"
                || reminder["timezone"] != "UTC"
                || !reminder["tasknode_revision"].is_u64()
            {
                return Err(bad("invalid snapshot reminder identity"));
            }
        }
        Some("tasknode.interval") => {
            keys(
                reminder,
                &[
                    "event_id",
                    "run_id",
                    "rule_id",
                    "trigger",
                    "occurrence_id",
                    "due_at",
                    "interval_sec",
                    "source_turn_id",
                    "tasknode_revision",
                    "kind",
                    "text",
                    "target_agent_id",
                    "created_at",
                    "injected_at",
                    "timezone",
                ],
            )?;
            uuid_fields(
                reminder,
                &["event_id", "run_id", "source_turn_id", "target_agent_id"],
            )?;
            let interval_sec = reminder["interval_sec"]
                .as_u64()
                .ok_or_else(|| bad("invalid interval reminder period"))?;
            if reminder["run_id"] != *snapshot_run
                || reminder["source_turn_id"] != *snapshot_run
                || reminder["trigger"] != "interval"
                || reminder["kind"] != "time"
                || reminder["timezone"] != "UTC"
                || !reminder["tasknode_revision"].is_u64()
                || !(crate::plan::MIN_PLAN_REMINDER_INTERVAL_SEC
                    ..=crate::plan::MAX_PLAN_REMINDER_INTERVAL_SEC)
                    .contains(&interval_sec)
                || reminder["occurrence_id"].as_str().is_none()
                || reminder["occurrence_id"] != reminder["due_at"]
                || reminder["occurrence_id"]
                    .as_str()
                    .is_some_and(str::is_empty)
            {
                return Err(bad("invalid interval snapshot reminder identity"));
            }
            timestamp(
                reminder["due_at"]
                    .as_str()
                    .ok_or_else(|| bad("invalid occurrence due time"))?,
            )?;
        }
        _ => return Err(bad("unsupported snapshot reminder rule")),
    }
    let text = reminder["text"]
        .as_str()
        .ok_or_else(|| bad("invalid snapshot reminder text"))?;
    if text.is_empty() || text.len() > 4096 {
        return Err(bad("invalid snapshot reminder text"));
    }
    let created = reminder["created_at"]
        .as_str()
        .ok_or_else(|| bad("invalid snapshot reminder creation time"))?;
    let injected = reminder["injected_at"]
        .as_str()
        .ok_or_else(|| bad("invalid snapshot reminder injection time"))?;
    timestamp(created)?;
    timestamp(injected)?;
    let expected = crate::context::render_harness_message(
        crate::context::HarnessOrigin::SystemReminder,
        created,
        injected,
        text,
    )
    .map_err(|_| bad("cannot rebuild snapshot reminder"))?;
    if messages.len() != 1 || messages[0] != expected {
        return Err(bad("snapshot reminder auxiliary mismatch"));
    }
    Ok(())
}

fn validate_slots(
    payload: &Value,
    message: &Value,
    read: &dyn Fn(&AssetRef) -> Result<Vec<u8>, RpcError>,
    identities: &mut HashSet<Uuid>,
) -> Result<(), RpcError> {
    let slots: Vec<BundleCallSlot> =
        match (payload.get("call_slots"), payload.get("call_slots_asset")) {
            (Some(slots), None) => parse(slots)?,
            (None, Some(asset)) => decode(&checked_asset(read, &reference(asset)?)?)?,
            _ => return Err(bad("ambiguous or missing call manifest")),
        };
    // Runtime deliberately records no executable slots for approval responses,
    // including invalid decisions containing tool calls. Keep them as evidence.
    if payload["purpose"] == "auto_approval" {
        return if slots.is_empty() {
            Ok(())
        } else {
            Err(bad("approval response has call slots"))
        };
    }
    let calls = message
        .get("tool_calls")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    if slots.len() != calls.len() {
        return Err(bad("call manifest and complete message disagree"));
    }
    for (index, (slot, call)) in slots.iter().zip(calls).enumerate() {
        let core_name = crate::runtime::core_tool_name(&slot.provider_tool_name);
        if slot.index != index
            || slot.call_id.is_nil()
            || slot.primary_result_event_id.is_nil()
            || !identities.insert(slot.call_id)
            || !identities.insert(slot.primary_result_event_id)
            || slot.provider_tool_id != call["id"].as_str().unwrap_or("")
            || slot.provider_tool_name != call["function"]["name"].as_str().unwrap_or("")
            || slot.name != core_name
            || slot.raw_arguments != call["function"]["arguments"].as_str().unwrap_or("")
        {
            return Err(bad("invalid call manifest or complete message mismatch"));
        }
    }
    Ok(())
}

/// Validate the authoritative response/message/tool-manifest relationship once
/// before private image provenance may be sealed. This never reads private PNGs.
pub(crate) fn validate_root_image_manifests(
    history: &[JournalEvent],
    read: &dyn Fn(&AssetRef) -> Result<Vec<u8>, RpcError>,
    check: &dyn Fn() -> Result<(), RpcError>,
) -> Result<(), RpcError> {
    let events: HashMap<Uuid, &JournalEvent> = history
        .iter()
        .map(|event| (event.event_id, event))
        .collect();
    // Exposure is authority for a private completed result, not a precondition
    // for retaining a legitimate policy denial of an unexposed guessed call.
    let private_calls: HashSet<Uuid> = history
        .iter()
        .filter(|event| event.payload.get("root_image").is_some())
        .map(|event| parse(&event.payload["call_id"]))
        .collect::<Result<_, RpcError>>()?;
    let mut identities = HashSet::new();
    for response in history
        .iter()
        .filter(|event| event.kind == "model.response")
    {
        check()?;
        let message = event_message(response, read)?;
        validate_message(&message)?;
        validate_slots(&response.payload, &message, read, &mut identities)?;
        let slots: Vec<BundleCallSlot> = match (
            response.payload.get("call_slots"),
            response.payload.get("call_slots_asset"),
        ) {
            (Some(slots), None) => parse(slots)?,
            (None, Some(asset)) => decode(&checked_asset(read, &reference(asset)?)?)?,
            _ => return Err(bad("ambiguous call manifest")),
        };
        if !slots.iter().any(|slot| {
            slot.name == crate::root_images::METHOD && private_calls.contains(&slot.call_id)
        }) {
            continue;
        }
        let snapshot_id: Uuid = parse(&response.payload["snapshot_event_id"])?;
        let snapshot = events
            .get(&snapshot_id)
            .ok_or_else(|| bad("missing image snapshot"))?;
        if snapshot.kind != "request.snapshot" || snapshot.payload["purpose"] != "main" {
            return Err(bad("invalid image source snapshot"));
        }
        let tools: Vec<Value> = decode(&checked_asset(
            read,
            &reference(&snapshot.payload["tools_asset"])?,
        )?)?;
        let registry: Vec<Value> = decode(&checked_asset(
            read,
            &reference(&snapshot.payload["tool_registry_asset"])?,
        )?)?;
        let mapping = crate::runtime::RuntimeService::tool_name_mapping(&tools);
        if snapshot.payload["tool_name_mapping"] != mapping
            || mapping["root_image_read"] != crate::root_images::METHOD
            || tools
                .iter()
                .filter(|tool| tool["function"]["name"] == "root_image_read")
                .count()
                != 1
            || registry
                .iter()
                .filter(|tool| tool["function"]["name"] == crate::root_images::METHOD)
                .count()
                != 1
        {
            return Err(bad("private image tool is absent from the frozen registry"));
        }
        check()?;
    }
    Ok(())
}

/// Authoritative messages/slots are checked for all calls; a completed SSH
/// read or exec additionally requires the actual frozen main tools and registry.
pub(crate) fn validate_remote_ssh_manifests(
    history: &[JournalEvent],
    read: &dyn Fn(&AssetRef) -> Result<Vec<u8>, RpcError>,
    check: &dyn Fn() -> Result<(), RpcError>,
) -> Result<(), RpcError> {
    let events: HashMap<Uuid, &JournalEvent> = history.iter().map(|e| (e.event_id, e)).collect();
    let completed: HashSet<Uuid> = history
        .iter()
        .filter(|e| {
            e.kind == "tool.result"
                && e.payload["status"] == "completed"
                && matches!(e.payload["effect"].as_str(), Some("read" | "write"))
        })
        .map(|e| parse(&e.payload["call_id"]))
        .collect::<Result<_, RpcError>>()?;
    let mut identities = HashSet::new();
    for response in history.iter().filter(|e| e.kind == "model.response") {
        check()?;
        let message = event_message(response, read)?;
        validate_message(&message)?;
        validate_slots(&response.payload, &message, read, &mut identities)?;
        let slots: Vec<BundleCallSlot> = match (
            response.payload.get("call_slots"),
            response.payload.get("call_slots_asset"),
        ) {
            (Some(value), None) => parse(value)?,
            (None, Some(asset)) => decode(&checked_asset(read, &reference(asset)?)?)?,
            _ => return Err(bad("ambiguous SSH call manifest")),
        };
        let needed: Vec<_> = slots
            .iter()
            .filter(|slot| {
                matches!(
                    slot.name.as_str(),
                    "ssh.sources" | "ssh.read" | "ssh.list" | "ssh.exec" | "ssh.write"
                ) && completed.contains(&slot.call_id)
            })
            .collect();
        if needed.is_empty() {
            continue;
        }
        let snapshot_id: Uuid = parse(&response.payload["snapshot_event_id"])?;
        let snapshot = events
            .get(&snapshot_id)
            .ok_or_else(|| bad("missing SSH snapshot"))?;
        if snapshot.kind != "request.snapshot" || snapshot.payload["purpose"] != "main" {
            return Err(bad("invalid SSH snapshot"));
        }
        let tools: Vec<Value> = decode(&checked_asset(
            read,
            &reference(&snapshot.payload["tools_asset"])?,
        )?)?;
        let registry: Vec<Value> = decode(&checked_asset(
            read,
            &reference(&snapshot.payload["tool_registry_asset"])?,
        )?)?;
        let mapping = crate::runtime::RuntimeService::tool_name_mapping(&tools);
        if snapshot.payload["tool_name_mapping"] != mapping {
            return Err(bad("SSH mapping differs"));
        }
        for slot in needed {
            if mapping[&slot.provider_tool_name] != slot.name
                || tools
                    .iter()
                    .filter(|tool| tool["function"]["name"] == slot.provider_tool_name)
                    .count()
                    != 1
                || registry
                    .iter()
                    .filter(|tool| tool["function"]["name"] == slot.name)
                    .count()
                    != 1
            {
                return Err(bad("SSH tool absent from frozen registry"));
            }
        }
        check()?;
    }
    Ok(())
}

fn validate_reminder_chains(
    history: &[JournalEvent],
    read: &dyn Fn(&AssetRef) -> Result<Vec<u8>, RpcError>,
) -> Result<(), RpcError> {
    let Some(first) = history.first() else {
        return Err(bad("empty reminder history"));
    };
    let session = first.session_id;
    let mut deliveries = HashSet::new();
    for delivery in history
        .iter()
        .filter(|event| event.kind == "injection.delivered")
    {
        let source_event_seq = delivery.payload["source_event_seq"]
            .as_str()
            .ok_or_else(|| bad("invalid delivered source sequence"))?;
        let message_id = delivery.payload["message_id"]
            .as_str()
            .ok_or_else(|| bad("invalid delivered message identity"))?;
        if !deliveries.insert((message_id.to_owned(), source_event_seq.to_owned())) {
            return Err(bad("duplicate reminder delivery"));
        }
        let snapshot_id: Uuid = parse(&delivery.payload["snapshot_event_id"])?;
        let snapshot = history
            .iter()
            .find(|event| {
                event.session_id == session
                    && event.event_id == snapshot_id
                    && event.kind == "request.snapshot"
            })
            .ok_or_else(|| bad("delivery references a missing snapshot"))?;
        if snapshot.payload["purpose"] != "main" {
            return Err(bad("delivery references a non-main snapshot"));
        }
        let metadata = &snapshot.payload["reminder"];
        if !metadata.is_object() {
            return Err(bad("delivery snapshot lacks reminder metadata"));
        }
        let event_id: Uuid = parse(&metadata["event_id"])?;
        if event_id.is_nil()
            || metadata["run_id"] != snapshot.payload["run_id"]
            || delivery.payload["message_id"] != event_id.to_string()
            || delivery.payload["target_agent_id"] != session.to_string()
            || metadata["target_agent_id"] != session.to_string()
            || delivery.payload["rendered_content_ref"] != event_id.to_string()
        {
            return Err(bad("delivery identity disagrees with its snapshot"));
        }
        let reminder = history
            .iter()
            .find(|event| {
                event.session_id == session
                    && event.event_id == event_id
                    && event.kind == "reminder.injected"
            })
            .ok_or_else(|| bad("delivery lacks its reminder event"))?;
        if reminder.payload["target_agent_id"] != session.to_string() {
            return Err(bad("reminder target disagrees with the session"));
        }
        let metadata_matches = match metadata["rule_id"].as_str() {
            Some("tasknode.self_stop") => crate::projection::reminder_metadata_matches(
                metadata,
                &reminder.payload,
                &snapshot.payload["run_id"],
            ),
            Some("tasknode.interval") => {
                crate::projection::interval_metadata_matches(metadata, &reminder.payload)
            }
            _ => false,
        };
        if !metadata_matches {
            return Err(bad("snapshot and reminder metadata disagree"));
        }
        let expected = crate::context::render_harness_message(
            crate::context::HarnessOrigin::SystemReminder,
            metadata["created_at"]
                .as_str()
                .ok_or_else(|| bad("invalid reminder creation time"))?,
            metadata["injected_at"]
                .as_str()
                .ok_or_else(|| bad("invalid reminder injection time"))?,
            metadata["text"]
                .as_str()
                .ok_or_else(|| bad("invalid reminder text"))?,
        )
        .map_err(|_| bad("cannot rebuild reminder message"))?;
        let stored_message = match (
            reminder.payload.get("message"),
            reminder.payload.get("message_asset"),
        ) {
            (Some(message), None) => message.clone(),
            (None, Some(asset)) => decode(&checked_asset(read, &reference(asset)?)?)?,
            _ => return Err(bad("ambiguous reminder message")),
        };
        if stored_message != expected {
            return Err(bad("reminder message disagrees with its snapshot"));
        }
        let snapshot_seq = snapshot
            .seq
            .parse::<u64>()
            .map_err(|_| bad("invalid snapshot sequence"))?;
        let reminder_seq = reminder
            .seq
            .parse::<u64>()
            .map_err(|_| bad("invalid reminder sequence"))?;
        let delivery_seq = delivery
            .seq
            .parse::<u64>()
            .map_err(|_| bad("invalid delivery sequence"))?;
        if !(snapshot_seq < reminder_seq && reminder_seq < delivery_seq)
            || delivery.payload["source_event_seq"] != reminder.seq
            || delivery.payload["injected_at"] != metadata["injected_at"]
        {
            return Err(bad("invalid reminder delivery order or sequence"));
        }
    }
    Ok(())
}

struct SkillSlotEvidence {
    step_id: Uuid,
    response_seq: u64,
    primary_result_event_id: Uuid,
}

struct SkillIntentEvidence {
    arguments: Value,
    entry: Value,
    explicit: bool,
    snapshot_seq: u64,
    response_seq: u64,
    intent_seq: u64,
    primary_result_event_id: Uuid,
}

fn skill_slots(
    history: &[JournalEvent],
    read: &dyn Fn(&AssetRef) -> Result<Vec<u8>, RpcError>,
) -> Result<HashMap<Uuid, SkillSlotEvidence>, RpcError> {
    let mut result = HashMap::new();
    for event in history
        .iter()
        .filter(|event| event.kind == "model.response")
    {
        let slots: Vec<BundleCallSlot> = match (
            event.payload.get("call_slots"),
            event.payload.get("call_slots_asset"),
        ) {
            (Some(slots), None) => parse(slots)?,
            (None, Some(asset)) => decode(&checked_asset(read, &reference(asset)?)?)?,
            _ => return Err(bad("ambiguous or missing call manifest")),
        };
        let response_seq = event
            .seq
            .parse::<u64>()
            .map_err(|_| bad("invalid skill model response sequence"))?;
        let step_id = event.payload["step_id"]
            .as_str()
            .and_then(|raw| Uuid::parse_str(raw).ok())
            .ok_or_else(|| bad("invalid skill model response step"))?;
        for slot in slots.into_iter().filter(|slot| slot.name == "skill.read") {
            if slot.provider_tool_name != "skill_read" || event.payload["purpose"] != "main" {
                return Err(bad("invalid skill model call identity"));
            }
            if result
                .insert(
                    slot.call_id,
                    SkillSlotEvidence {
                        step_id,
                        response_seq,
                        primary_result_event_id: slot.primary_result_event_id,
                    },
                )
                .is_some()
            {
                return Err(bad("duplicate skill model call identity"));
            }
        }
    }
    Ok(result)
}

fn skill_intents(
    history: &[JournalEvent],
    slots: &HashMap<Uuid, SkillSlotEvidence>,
) -> Result<HashMap<Uuid, SkillIntentEvidence>, RpcError> {
    let mut intents = HashMap::new();
    for event in history.iter().filter(|event| {
        event.kind == "tool.intent" && event.payload["plan"]["name"] == "skill.read"
    }) {
        let call_id = event.payload["call_id"]
            .as_str()
            .and_then(|raw| Uuid::parse_str(raw).ok())
            .ok_or_else(|| bad("invalid skill read call identity"))?;
        let slot = slots
            .get(&call_id)
            .ok_or_else(|| bad("skill intent has no model call slot"))?;
        let step_id = event.payload["step_id"]
            .as_str()
            .and_then(|raw| Uuid::parse_str(raw).ok())
            .filter(|step| *step == slot.step_id)
            .ok_or_else(|| bad("skill intent and model response steps disagree"))?;
        let intent_seq = event
            .seq
            .parse::<u64>()
            .map_err(|_| bad("invalid skill read intent sequence"))?;
        let snapshot = history
            .iter()
            .filter(|candidate| {
                candidate.kind == "request.snapshot"
                    && candidate.payload["purpose"] == "main"
                    && candidate.payload["step_id"] == json!(step_id.to_string())
                    && candidate.seq.parse::<u64>().unwrap_or(u64::MAX) < intent_seq
            })
            .max_by_key(|candidate| candidate.seq.parse::<u64>().unwrap_or(0))
            .ok_or_else(|| bad("skill read has no same-step frozen snapshot"))?;
        let snapshot_seq = snapshot
            .seq
            .parse::<u64>()
            .map_err(|_| bad("invalid skill snapshot sequence"))?;
        if snapshot_seq >= slot.response_seq || slot.response_seq >= intent_seq {
            return Err(bad("skill snapshot, response and intent are out of order"));
        }
        let arguments = event.payload["plan"]["arguments"].clone();
        keys(&arguments, &["id", "path"])?;
        let id = arguments["id"]
            .as_str()
            .ok_or_else(|| bad("invalid skill read identity"))?;
        if !arguments["path"].is_string() {
            return Err(bad("invalid skill read resource path"));
        }
        let catalog = &snapshot.payload["skills"]["catalog"];
        let entry = catalog["entries"]
            .as_array()
            .and_then(|entries| entries.iter().find(|entry| entry["id"] == id))
            .cloned()
            .ok_or_else(|| bad("skill read is absent from its frozen catalog"))?;
        let explicit = catalog["selection"]["id"] == id
            && catalog["selection"]["manifest_sha256"] == entry["manifest_sha256"];
        if intents
            .insert(
                call_id,
                SkillIntentEvidence {
                    arguments,
                    entry,
                    explicit,
                    snapshot_seq,
                    response_seq: slot.response_seq,
                    intent_seq,
                    primary_result_event_id: slot.primary_result_event_id,
                },
            )
            .is_some()
        {
            return Err(bad("duplicate skill read call identity"));
        }
    }
    Ok(intents)
}

// The ledger has already validated admission/settlement shape and uniqueness.
// An auxiliary summary has exactly one attempt, and its budget evidence must
// refer to that same frozen request before the candidate can be trusted.
fn l2_candidate_settlement(
    history: &[JournalEvent],
    source_index: usize,
    candidate_index: usize,
    request_bytes: u64,
) -> Result<&JournalEvent, RpcError> {
    let source = &history[source_index];
    let snapshot = &source.payload;
    let source_id = json!(source.event_id);
    let mut starts = history.iter().enumerate().filter(|(_, event)| {
        event.kind == "model.request.started" && event.payload["snapshot_event_id"] == source_id
    });
    let (start_index, start) = starts
        .next()
        .ok_or_else(|| bad("L2 candidate lacks a request attempt"))?;
    let attempt = &start.payload["attempt_id"];
    if start_index <= source_index
        || start_index >= candidate_index
        || starts.next().is_some()
        || start.payload["run_id"] != snapshot["run_id"]
        || start.payload["step_id"] != snapshot["step_id"]
        || start.payload["generation"] != snapshot["generation"]
        || start.payload["attempt"] != 0
        || history
            .iter()
            .filter(|event| {
                event.kind == "model.request.started" && event.payload["attempt_id"] == *attempt
            })
            .take(2)
            .count()
            != 1
    {
        return Err(bad("L2 candidate request attempt binding mismatch"));
    }
    let admission = history[source_index + 1..start_index]
        .iter()
        .find(|event| event.kind == "budget.admitted" && event.payload["request_id"] == *attempt)
        .ok_or_else(|| bad("L2 candidate lacks an ordered budget admission"))?;
    let admitted = &admission.payload;
    if admitted["purpose"] != "context_summary"
        || admitted["run_id"] != snapshot["run_id"]
        || admitted["selection"] != snapshot["selection"]
        || admitted["request_bytes"].as_u64() != Some(request_bytes)
        || admitted["output_tokens"] != snapshot["provider_config"]["max_output_tokens"]
    {
        return Err(bad("L2 candidate budget admission binding mismatch"));
    }
    history[start_index + 1..candidate_index]
        .iter()
        .find(|event| {
            event.kind == "budget.settled"
                && event.payload["status"] == "completed"
                && event.payload["request_id"] == *attempt
        })
        .ok_or_else(|| bad("L2 candidate lacks a completed request attempt"))
}

fn dependencies(
    history: &[JournalEvent],
    read: &dyn Fn(&AssetRef) -> Result<Vec<u8>, RpcError>,
    cancel: &CancellationToken,
) -> Result<Dependencies, RpcError> {
    crate::budget::Ledger::from_events(history).map_err(bad)?;
    let mut deps = Dependencies::new();
    let mut slot_identities = HashSet::new();
    let mut organization_requests = HashMap::<Uuid, Uuid>::new();
    let mut organization_responses = HashSet::new();
    let skill_slots = skill_slots(history, read)?;
    let skill_intents = skill_intents(history, &skill_slots)?;
    let mut loaded_skill_bodies = HashSet::<(String, String)>::new();
    // Old audits did not identify the corresponding main snapshot. Preserve
    // their asset-based coverage check; new audits bind the exact snapshot.
    let mut planned_summary_coverage: HashMap<String, Vec<Uuid>> = HashMap::new();
    let mut planned_applications = HashMap::new();
    let mut completed_l2_candidates = HashMap::new();
    let mut candidate_source_ids = HashSet::new();
    let mut summary_application_ids = HashSet::new();
    let mut history_ids = HashSet::new();
    let bound = crate::projection::bound_history(history);
    for event in history {
        if crate::projection::is_effective_history(event, &bound) {
            history_ids.insert(event.event_id);
        }
        if event.kind != "request.snapshot" || event.payload["projection_version"] != 4 {
            continue;
        }
        let Some(plan_ref) = event.payload.get("context_plan_asset") else {
            continue;
        };
        let Ok(reference) = reference(plan_ref) else {
            continue;
        };
        let Ok(plan_bytes) = checked_asset(read, &reference) else {
            continue;
        };
        let Ok(plan) = crate::compaction::decode_plan(&plan_bytes) else {
            continue;
        };
        let Some(l2) = plan.l2 else {
            continue;
        };
        let covered: Vec<Uuid> = l2
            .covered
            .messages
            .iter()
            .map(|message| message.event_id)
            .collect();
        if event
            .payload
            .get("context_summary_candidate_event_id")
            .is_some()
        {
            planned_applications.insert(event.event_id, (l2.summary_asset, covered));
        } else if let Some(existing) = planned_summary_coverage.get(&l2.summary_asset.sha256) {
            if existing != &covered {
                return Err(bad("ambiguous summary coverage for one asset"));
            }
        } else {
            planned_summary_coverage.insert(l2.summary_asset.sha256, covered);
        }
    }
    for (index, event) in history.iter().enumerate() {
        checkpoint(cancel, "dependency_event")?;
        let p = &event.payload;
        if let Some(value) = p.get("root_instruction_scopes") {
            let workspace = history
                .first()
                .and_then(|e| e.payload.pointer("/session/workspace_id"))
                .and_then(Value::as_str)
                .and_then(|s| Uuid::parse_str(s).ok())
                .ok_or_else(|| bad("missing attached-root workspace identity"))?;
            let observation: crate::root_instructions::Observation = parse(value)?;
            observation.validate(workspace).map_err(bad)?;
            if !matches!(event.kind.as_str(), "tool.intent" | "tool.result")
                || (event.kind == "tool.intent" && p["plan"]["root"] != json!(observation.source))
            {
                return Err(bad("attached-root observation origin mismatch"));
            }
        }
        match event.kind.as_str() {
            "request.snapshot" => {
                keys(
                    p,
                    &[
                        "run_id",
                        "step_id",
                        "generation",
                        "purpose",
                        "provider_config",
                        "system_asset",
                        "tools_asset",
                        "tool_registry_asset",
                        "tool_name_mapping",
                        "tool_description_version",
                        "context_event_ids",
                        crate::projection::CHECKPOINT_FIELD,
                        "input_ids",
                        "step_clock",
                        "projection_version",
                        "root_image_projection",
                        crate::projection::shared_images::MARKER,
                        "request_body_asset",
                        "request_sha256",
                        "context_estimate_tokens",
                        "context_estimator",
                        "auxiliary_messages_asset",
                        "selection",
                        "model_capabilities",
                        "prompt_source",
                        "prompt_asset",
                        "system_context_version",
                        "context_plan_asset",
                        "context_plan_sha256",
                        "context_plan_format_version",
                        "context_plan_summary",
                        "context_summary_candidate_event_id",
                        "context_estimate_before_tokens",
                        "reminder",
                        "root_instructions_version",
                        "root_instructions_asset",
                        "root_instructions_sha256",
                        "root_instructions_offset",
                        "project_instructions_version",
                        "project_instructions_asset",
                        "project_instructions_sha256",
                        "project_instructions",
                        "progress_summary_asset",
                        "context_policy",
                        "tool_failure_reminder",
                        "skills_version",
                        "skills_asset",
                        "skills_sha256",
                        "skills",
                    ],
                )?;
                let checkpoint =
                    crate::projection::context_checkpoint(read, &history[..index], event)?;
                // The anchor stands for prior L2 text only where its declaring snapshot
                // has been verified. Ordinary snapshot events are never raw history.
                if let Some(checkpoint) = &checkpoint {
                    history_ids.insert(checkpoint.snapshot_id);
                }
                if !matches!(p["projection_version"].as_u64(), Some(1..=4))
                    || !p["request_sha256"].as_str().is_some_and(valid_hash)
                {
                    return Err(bad("unsupported projection schema or request digest"));
                }
                if p["projection_version"] == 2 {
                    if !crate::projection::supported_system_context(p) {
                        return Err(bad("unsupported system context version"));
                    }
                    let prompt = reference(&p["prompt_asset"])?;
                    let bytes = checked_asset(read, &prompt)?;
                    if bytes.len() > 128 * 1024 || std::str::from_utf8(&bytes).is_err() {
                        return Err(bad("invalid original prompt asset"));
                    }
                    add(&mut deps, &p["prompt_asset"], true)?;
                } else if matches!(p["projection_version"].as_u64(), Some(3 | 4)) {
                    let format = p["context_plan_format_version"].as_u64().unwrap_or(0);
                    if !crate::projection::supported_system_context(p)
                        || !crate::compaction::supports_plan_format(
                            p["projection_version"].as_u64().unwrap_or(0),
                            format,
                        )
                        || !p["context_plan_sha256"].as_str().is_some_and(valid_hash)
                    {
                        return Err(bad("unsupported versioned projection schema"));
                    }
                    let prompt = reference(&p["prompt_asset"])?;
                    let prompt_bytes = checked_asset(read, &prompt)?;
                    if prompt_bytes.len() > 128 * 1024
                        || std::str::from_utf8(&prompt_bytes).is_err()
                    {
                        return Err(bad("invalid original prompt asset"));
                    }
                    add(&mut deps, &p["prompt_asset"], true)?;
                    let plan = reference(&p["context_plan_asset"])?;
                    let plan_bytes = checked_asset(read, &plan)?;
                    if p["context_plan_sha256"].as_str()
                        != Some(crate::compaction::digest(&plan_bytes).as_str())
                    {
                        return Err(bad("context plan digest mismatch"));
                    }
                    let plan = crate::compaction::decode_plan(&plan_bytes)
                        .map_err(|_| bad("invalid frozen context plan"))?;
                    if u64::from(plan.version) != format {
                        return Err(bad("context plan format mismatch"));
                    }
                    if p["context_plan_summary"] != crate::compaction::plan_summary(&plan)
                        || p["context_estimate_before_tokens"].as_u64()
                            != Some(plan.gate.before_estimate_tokens)
                        || p["context_estimate_tokens"].as_u64()
                            != Some(plan.gate.after_estimate_tokens)
                    {
                        return Err(bad("context plan summary or estimate mismatch"));
                    }
                    add(&mut deps, &p["context_plan_asset"], true)?;
                    let context: Vec<Uuid> = parse(&p["context_event_ids"])?;
                    for transform in &plan.l1.transforms {
                        if !context.contains(&transform.target_event_id) {
                            return Err(bad("context plan target is outside the frozen view"));
                        }
                        let target = history
                            .iter()
                            .find(|target| target.event_id == transform.target_event_id)
                            .ok_or_else(|| bad("context plan target is not exported"))?;
                        if target.kind != "tool.result"
                            || target.seq != transform.target_seq
                            || target.payload["call_id"] != json!(transform.call_id.to_string())
                            || target.seq.parse::<u64>().unwrap_or(u64::MAX)
                                >= event.seq.parse::<u64>().unwrap_or(0)
                        {
                            return Err(bad("context plan target identity mismatch"));
                        }
                        let asset = serde_json::to_value(&transform.replacement_asset)
                            .map_err(|_| bad("invalid replacement asset"))?;
                        add(&mut deps, &asset, true)?;
                        let bytes = checked_asset(read, &transform.replacement_asset)?;
                        if bytes.len() as u64 != transform.replacement_bytes
                            || crate::compaction::digest(&bytes)
                                != transform.replacement_asset.sha256
                            || std::str::from_utf8(&bytes).is_err()
                        {
                            return Err(bad("replacement asset mismatch"));
                        }
                    }
                    if p["projection_version"] == 4 {
                        let l2 = plan
                            .l2
                            .as_ref()
                            .ok_or_else(|| bad("v4 plan is missing its L2 summary"))?;
                        let start = l2.insertion_index as usize;
                        let end = start
                            .checked_add(l2.covered.messages.len())
                            .filter(|end| *end <= context.len())
                            .ok_or_else(|| bad("L2 coverage is outside the frozen view"))?;
                        end.checked_add(
                            l2.keep_recent_messages.max(l2.l1_keep_recent_messages) as usize
                        )
                        .filter(|boundary| *boundary <= context.len())
                        .ok_or_else(|| bad("L2 coverage touches the protected recent window"))?;
                        for (offset, expected) in l2.covered.messages.iter().enumerate() {
                            if context[start + offset] != expected.event_id {
                                return Err(bad("L2 coverage interval mismatch"));
                            }
                            let target = history
                                .iter()
                                .find(|target| target.event_id == expected.event_id)
                                .ok_or_else(|| bad("L2 coverage target is not exported"))?;
                            let logical_seq = checkpoint
                                .as_ref()
                                .filter(|cp| cp.snapshot_id == target.event_id)
                                .map_or(target.seq.as_str(), |cp| cp.last_seq.as_str());
                            if logical_seq != expected.seq
                                || target.seq.parse::<u64>().unwrap_or(u64::MAX)
                                    >= event.seq.parse::<u64>().unwrap_or(0)
                            {
                                return Err(bad("L2 coverage identity mismatch"));
                            }
                        }
                        for id in &l2.protected_event_ids {
                            if !context.contains(id) {
                                return Err(bad("L2 protected event is outside the frozen view"));
                            }
                        }
                        let summary = checked_asset(read, &l2.summary_asset)?;
                        if summary.len() as u64 != l2.summary_bytes
                            || std::str::from_utf8(&summary).is_err()
                        {
                            return Err(bad("L2 summary asset mismatch"));
                        }
                        add(
                            &mut deps,
                            &serde_json::to_value(&l2.summary_asset)
                                .map_err(|_| bad("invalid L2 summary asset"))?,
                            true,
                        )?;
                    }
                } else if p.get("prompt_asset").is_some()
                    || p.get("system_context_version").is_some()
                {
                    return Err(bad("v1 projection cannot declare v2 context fields"));
                }
                if !matches!(p["projection_version"].as_u64(), Some(3 | 4))
                    && (p.get("context_plan_asset").is_some()
                        || p.get("context_plan_sha256").is_some()
                        || p.get("context_plan_format_version").is_some()
                        || p.get("context_plan_summary").is_some()
                        || p.get("context_estimate_before_tokens").is_some())
                {
                    return Err(bad("only v3/v4 projections may declare a context plan"));
                }
                uuid_fields(p, &["run_id", "step_id", "generation"])?;
                if !matches!(
                    p["purpose"].as_str(),
                    Some("main" | "auto_approval" | "context_summary")
                ) {
                    return Err(bad("unsupported snapshot purpose"));
                }
                if crate::storage::tool_description_version(p)
                    .map_err(|_| bad("unsupported tool description version"))?
                    .is_some()
                    && p["purpose"] != "main"
                {
                    return Err(bad(
                        "only main snapshots may declare a tool description version",
                    ));
                }
                let inputs: Vec<Uuid> = parse(&p["input_ids"])?;
                if inputs.iter().any(Uuid::is_nil) {
                    return Err(bad("nil snapshot input identity"));
                }
                for name in ["system_asset", "tools_asset", "tool_registry_asset"] {
                    add(&mut deps, &p[name], true)?;
                }
                // Runtime uses plain Value for these assets: enforce strict JSON here first.
                for name in ["tools_asset", "tool_registry_asset"] {
                    let _: Vec<Value> = decode(&checked_asset(read, &reference(&p[name])?)?)?;
                }
                if let Some(asset) = p.get("auxiliary_messages_asset") {
                    add(&mut deps, asset, true)?;
                    let messages: Vec<Value> = decode(&checked_asset(read, &reference(asset)?)?)?;
                    for message in &messages {
                        validate_message(message)?;
                    }
                    if let Some(reminder) = p.get("reminder") {
                        validate_snapshot_reminder(reminder, &p["run_id"], &messages)?;
                    }
                } else if p.get("reminder").is_some() {
                    return Err(bad("reminder metadata without auxiliary asset"));
                }
                if p.get("tool_failure_reminder").is_some() {
                    let system = checked_asset(read, &reference(&p["system_asset"])?)?;
                    crate::failure_reminder::validate_snapshot(
                        event,
                        std::str::from_utf8(&system).map_err(|_| bad("invalid system encoding"))?,
                        history,
                    )?;
                }
                if p.get("context_policy").is_some() {
                    let system = checked_asset(read, &reference(&p["system_asset"])?)?;
                    crate::context_policy::validate_snapshot(
                        p,
                        std::str::from_utf8(&system).map_err(|_| bad("invalid system encoding"))?,
                    )?;
                }
                if [
                    "root_instructions_version",
                    "root_instructions_asset",
                    "root_instructions_sha256",
                    "root_instructions_offset",
                ]
                .iter()
                .any(|key| p.get(*key).is_some())
                {
                    let system = checked_asset(read, &reference(&p["system_asset"])?)?;
                    crate::projection::validate_root_instructions(
                        read,
                        event,
                        std::str::from_utf8(&system).map_err(|_| bad("invalid system encoding"))?,
                        history,
                    )?;
                    add(&mut deps, &p["root_instructions_asset"], true)?;
                }
                if p.get("project_instructions_version").is_some() {
                    add(&mut deps, &p["project_instructions_asset"], true)?;
                }
                if [
                    "project_instructions_version",
                    "project_instructions_asset",
                    "project_instructions_sha256",
                    "project_instructions",
                ]
                .iter()
                .any(|name| p.get(*name).is_some())
                {
                    let system = checked_asset(read, &reference(&p["system_asset"])?)?;
                    let system = std::str::from_utf8(&system)
                        .map_err(|_| bad("invalid system asset encoding"))?;
                    crate::projection::validate_project_instructions(read, p, system)?;
                }
                if let Some(asset) = p.get("progress_summary_asset") {
                    crate::progress::frozen_message(read, event, history)?;
                    add(&mut deps, asset, true)?;
                }
                if p.get("skills_version").is_some() {
                    add(&mut deps, &p["skills_asset"], true)?;
                }
                if ["skills_version", "skills_asset", "skills_sha256", "skills"]
                    .iter()
                    .any(|name| p.get(*name).is_some())
                {
                    let system = checked_asset(read, &reference(&p["system_asset"])?)?;
                    let system = std::str::from_utf8(&system)
                        .map_err(|_| bad("invalid system asset encoding"))?;
                    crate::projection::validate_skills(read, p, system, history, event)?;
                }
                if let Some(asset) = p.get("request_body_asset") {
                    add(&mut deps, asset, false)?;
                }
                let _: crate::providers::chat::ProviderConfig = parse(&p["provider_config"])?;
                // Frozen observations, not a registry lookup or permission source.
                if let Some(value) = p.get("selection") {
                    validate_model_selection(value)?;
                }
                if let Some(value) = p.get("model_capabilities") {
                    let capabilities: crate::providers::catalog::ModelCapabilities = parse(value)?;
                    if capabilities.context_window == 0 || capabilities.max_output_tokens == 0 {
                        return Err(bad("invalid snapshot model capabilities"));
                    }
                }
                if let Some(value) = p.get("prompt_source") {
                    let _: crate::prompts::PromptSource = parse(value)?;
                }
                let context: Vec<Uuid> = parse(&p["context_event_ids"])?;
                let mut seen = HashSet::new();
                if context.iter().any(|id| id.is_nil() || !seen.insert(*id)) {
                    return Err(bad("invalid snapshot context identity"));
                }
            }
            "goal.changed" => {
                keys(p, &["goal"])?;
                crate::goal::event_goal(event)?;
            }
            "goal.round" => {
                keys(p, &["goal", "run_id", "step_id", "injected_at", "message"])?;
                uuid_fields(p, &["run_id", "step_id"])?;
                crate::projection::message_from_reader(read, event)?;
            }
            crate::context::CLOCK_NOTICE_EVENT => {
                keys(
                    p,
                    &[
                        "run_id",
                        "step_id",
                        "injected_at",
                        "message",
                        "requires_binding",
                    ],
                )?;
                uuid_fields(p, &["run_id", "step_id"])?;
                if p.get("requires_binding")
                    .is_some_and(|value| value.as_bool() != Some(true))
                {
                    return Err(bad("invalid clock notice binding marker"));
                }
                crate::projection::message_from_reader(read, event)?;
            }
            "kb.wrapup.reminder" => {
                keys(p, &["run_id", "step_id", "injected_at", "message"])?;
                uuid_fields(p, &["run_id", "step_id"])?;
                crate::projection::message_from_reader(read, event)?;
            }
            crate::team::MODE_EVENT => {
                crate::team::validate_mode_change(p, &event.created_at)?;
                if !p["message"].is_null() {
                    crate::projection::message_from_reader(read, event)?;
                }
            }
            crate::progress::REMINDER_EVENT => {
                keys(
                    p,
                    &[
                        "run_id",
                        "step_id",
                        "turn_number",
                        "completed_steps",
                        "injected_at",
                        "message",
                        "requires_binding",
                        "checkpoint",
                    ],
                )?;
                uuid_fields(p, &["run_id", "step_id"])?;
                crate::projection::message_from_reader(read, event)?;
            }
            "progress.updated" => {
                keys(p, &["record_asset", "revision", "operation_digest"])?;
                if !p["operation_digest"].as_str().is_some_and(valid_hash) {
                    return Err(bad("invalid progress operation digest"));
                }
                crate::progress::read_record(read, event, history)?;
                add(&mut deps, &p["record_asset"], true)?;
            }
            "progress.failed" => {
                keys(p, &["base_revision", "code", "created_at"])?;
                crate::progress::last_failure(
                    std::slice::from_ref(event),
                    p["base_revision"]
                        .as_u64()
                        .ok_or_else(|| bad("invalid progress revision"))?,
                )?;
            }
            "tasknode.updated" => {
                keys(
                    p,
                    &["revision", "node_id", "status", "order_index", "counts"],
                )?;
                uuid_fields(p, &["node_id"])?;
                if !p["revision"].is_u64() || !p["order_index"].is_u64() {
                    return Err(bad("invalid tasknode audit number"));
                }
                if !matches!(
                    p["status"].as_str(),
                    Some("pending" | "in_progress" | "done" | "blocked" | "deleted")
                ) {
                    return Err(bad("invalid tasknode audit status"));
                }
                let counts = p["counts"]
                    .as_object()
                    .ok_or_else(|| bad("invalid tasknode counts"))?;
                keys(
                    &Value::Object(counts.clone()),
                    &["total", "pending", "in_progress", "done", "blocked"],
                )?;
                if ["total", "pending", "in_progress", "done", "blocked"]
                    .iter()
                    .any(|key| !counts.get(*key).is_some_and(Value::is_u64))
                {
                    return Err(bad("invalid tasknode counts"));
                }
            }
            "reminder.injected" => {
                match p["rule_id"].as_str() {
                    Some("tasknode.self_stop") => {
                        keys(
                            p,
                            &[
                                "rule_id",
                                "trigger",
                                "source_turn_id",
                                "tasknode_revision",
                                "kind",
                                "text",
                                "target_agent_id",
                                "created_at",
                                "injected_at",
                                "timezone",
                                "message",
                                "message_asset",
                            ],
                        )?;
                        if p["trigger"] != "self_stop"
                            || p["kind"] != "tasknode"
                            || p["timezone"] != "UTC"
                        {
                            return Err(bad("invalid reminder identity"));
                        }
                    }
                    Some("tasknode.interval") => {
                        keys(
                            p,
                            &[
                                "rule_id",
                                "trigger",
                                "occurrence_id",
                                "due_at",
                                "interval_sec",
                                "source_turn_id",
                                "tasknode_revision",
                                "kind",
                                "text",
                                "target_agent_id",
                                "created_at",
                                "injected_at",
                                "timezone",
                                "message",
                                "message_asset",
                            ],
                        )?;
                        let interval_sec = p["interval_sec"]
                            .as_u64()
                            .ok_or_else(|| bad("invalid interval reminder period"))?;
                        if p["trigger"] != "interval"
                            || p["kind"] != "time"
                            || p["timezone"] != "UTC"
                            || p["occurrence_id"] != p["due_at"]
                            || p["occurrence_id"].as_str().is_none()
                            || p["occurrence_id"].as_str().is_some_and(str::is_empty)
                            || !(crate::plan::MIN_PLAN_REMINDER_INTERVAL_SEC
                                ..=crate::plan::MAX_PLAN_REMINDER_INTERVAL_SEC)
                                .contains(&interval_sec)
                        {
                            return Err(bad("invalid interval reminder identity"));
                        }
                        timestamp(
                            p["due_at"]
                                .as_str()
                                .ok_or_else(|| bad("invalid occurrence due time"))?,
                        )?;
                    }
                    _ => return Err(bad("unsupported reminder rule")),
                }
                uuid_fields(p, &["source_turn_id", "target_agent_id"])?;
                if !p["tasknode_revision"].is_u64() {
                    return Err(bad("invalid reminder plan revision"));
                }
                let text = p["text"]
                    .as_str()
                    .ok_or_else(|| bad("invalid reminder text"))?;
                if text.is_empty() || text.len() > 4096 {
                    return Err(bad("invalid reminder text"));
                }
                timestamp(
                    p["created_at"]
                        .as_str()
                        .ok_or_else(|| bad("invalid reminder creation time"))?,
                )?;
                timestamp(
                    p["injected_at"]
                        .as_str()
                        .ok_or_else(|| bad("invalid reminder injection time"))?,
                )?;
                match (p.get("message"), p.get("message_asset")) {
                    (Some(message), None) if message.is_object() => {}
                    (None, Some(asset)) => {
                        reference(asset)?;
                    }
                    _ => return Err(bad("ambiguous or missing reminder message")),
                }
            }
            "injection.delivered" => {
                keys(
                    p,
                    &[
                        "source_event_seq",
                        "message_id",
                        "target_agent_id",
                        "snapshot_event_id",
                        "injected_at",
                        "timezone",
                        "rendered_content_ref",
                    ],
                )?;
                let seq = p["source_event_seq"]
                    .as_str()
                    .ok_or_else(|| bad("invalid delivered source sequence"))?;
                let canonical = seq
                    .parse::<u64>()
                    .ok()
                    .map(|value| value.to_string())
                    .filter(|value| value == seq)
                    .is_some();
                if !canonical || seq.is_empty() {
                    return Err(bad("invalid delivered source sequence"));
                }
                uuid_fields(
                    p,
                    &[
                        "message_id",
                        "target_agent_id",
                        "snapshot_event_id",
                        "rendered_content_ref",
                    ],
                )?;
                if p["timezone"] != "UTC" {
                    return Err(bad("invalid delivered timezone"));
                }
                timestamp(
                    p["injected_at"]
                        .as_str()
                        .ok_or_else(|| bad("invalid delivery time"))?,
                )?;
            }
            "audit.note" if p["action"] == "kb.organization.request" => {
                keys(
                    p,
                    &[
                        "action",
                        "operation_id",
                        "request_id",
                        "parent_job_id",
                        "parent_plan_digest",
                        "selection",
                        "input_digest",
                        "request_asset",
                        "provider_config",
                        "tools",
                        "automatic_retry",
                    ],
                )?;
                uuid_fields(p, &["operation_id", "request_id", "parent_job_id"])?;
                validate_model_selection(&p["selection"])?;
                let config: crate::providers::chat::ProviderConfig = parse(&p["provider_config"])?;
                config
                    .validate()
                    .map_err(|_| bad("invalid organization provider snapshot"))?;
                let operation: Uuid = parse(&p["operation_id"])?;
                let request: Uuid = parse(&p["request_id"])?;
                if organization_requests.insert(operation, request).is_some()
                    || p["tools"] != false
                    || p["automatic_retry"] != false
                    || !p["input_digest"].as_str().is_some_and(valid_hash)
                    || !p["parent_plan_digest"].as_str().is_some_and(valid_hash)
                {
                    return Err(bad("invalid organization request audit"));
                }
                let asset = reference(&p["request_asset"])?;
                if asset.bytes > 3 * 1024 * 1024 {
                    return Err(bad("organization request exceeds bound"));
                }
                let body: Value = decode(&checked_asset(read, &asset)?)?;
                if !body.is_object()
                    || body["model"] != config.model
                    || body
                        .get("tools")
                        .is_some_and(|v| !v.as_array().is_some_and(Vec::is_empty))
                {
                    return Err(bad("invalid frozen organization request"));
                }
                add(&mut deps, &p["request_asset"], true)?;
            }
            "audit.note" if p["action"] == "kb.organization.response" => {
                keys(
                    p,
                    &[
                        "action",
                        "operation_id",
                        "request_id",
                        "response_asset",
                        "usage",
                        "finish_reason",
                    ],
                )?;
                uuid_fields(p, &["operation_id", "request_id"])?;
                let operation: Uuid = parse(&p["operation_id"])?;
                let request: Uuid = parse(&p["request_id"])?;
                if organization_requests.get(&operation) != Some(&request)
                    || !organization_responses.insert(operation)
                {
                    return Err(bad("organization response has no unique matching request"));
                }
                let asset = reference(&p["response_asset"])?;
                let completion: crate::providers::chat::Completion =
                    decode(&checked_asset(read, &asset)?)?;
                if json!(completion.usage) != p["usage"]
                    || json!(completion.finish_reason) != p["finish_reason"]
                {
                    return Err(bad("organization response metadata mismatch"));
                }
                add(&mut deps, &p["response_asset"], true)?;
            }
            "audit.note" if p["action"] == "kb.organization.completed" => {
                keys(
                    p,
                    &[
                        "action",
                        "operation_id",
                        "candidate_job_id",
                        "requires_review",
                        "source_unchanged",
                    ],
                )?;
                uuid_fields(p, &["operation_id", "candidate_job_id"])?;
                let operation: Uuid = parse(&p["operation_id"])?;
                if !organization_responses.contains(&operation)
                    || p["requires_review"] != true
                    || p["source_unchanged"] != true
                {
                    return Err(bad(
                        "organization completion has no response or review requirement",
                    ));
                }
            }
            "audit.note" if p["action"] == "kb.organization.failed" => {
                keys(p, &["action", "operation_id", "code"])?;
                uuid_fields(p, &["operation_id"])?;
                if !p["code"]
                    .as_str()
                    .is_some_and(|code| !code.is_empty() && code.len() <= 100)
                {
                    return Err(bad("invalid organization failure code"));
                }
            }
            "audit.note" if p["action"] == "approval_response" => {
                keys(
                    p,
                    &[
                        "action",
                        "run_id",
                        "step_id",
                        "snapshot_event_id",
                        "response_audit_asset",
                    ],
                )?;
                uuid_fields(p, &["run_id", "step_id", "snapshot_event_id"])?;
                let asset = reference(&p["response_audit_asset"])?;
                let _: Value = decode(&checked_asset(read, &asset)?)?;
                add(&mut deps, &p["response_audit_asset"], true)?;
            }
            "job.started" => {
                keys(p, &["job_id", "session_id", "status", "request"])?;
                uuid_fields(p, &["job_id", "session_id"])?;
                if p["session_id"] != json!(event.session_id)
                    || p["status"] != "starting"
                    || !p["request"].is_object()
                {
                    return Err(bad("invalid background job started audit"));
                }
            }
            "job.finished" => {
                keys(
                    p,
                    &[
                        "job_id",
                        "session_id",
                        "status",
                        "effect",
                        "reason",
                        "result",
                        "output_bytes",
                        "output_truncated",
                        "created_at",
                        "updated_at",
                        "finished_at",
                    ],
                )?;
                uuid_fields(p, &["job_id", "session_id"])?;
                if p["session_id"] != json!(event.session_id)
                    || !matches!(
                        p["status"].as_str(),
                        Some("completed" | "failed" | "cancelled" | "interrupted")
                    )
                    || !matches!(p["effect"].as_str(), Some("none" | "unknown" | "confirmed"))
                    || !p["reason"].is_null() && !p["reason"].is_string()
                    || !p["output_bytes"].is_u64()
                    || !p["output_truncated"].is_boolean()
                    || !p["result"].is_object()
                    || !p["result"]["reaped"].is_boolean()
                    || p["status"] == "interrupted" && !p["result"]["spawned"].is_null()
                    || p["status"] != "interrupted" && !p["result"]["spawned"].is_boolean()
                    || p["status"] == "completed" && p["result"]["spawned"] != true
                    || p["result"]["spawned"] == false && p["result"]["reaped"] != true
                    || matches!(p["status"].as_str(), Some("completed" | "cancelled"))
                        && p["result"]["reaped"] != true
                    || p["status"] == "interrupted" && p["result"]["reaped"] != false
                {
                    return Err(bad("invalid background job terminal audit"));
                }
                for field in ["created_at", "updated_at", "finished_at"] {
                    timestamp(
                        p[field]
                            .as_str()
                            .ok_or_else(|| bad("invalid background job timestamp"))?,
                    )?;
                }
                if let Some(artifacts) = p["result"]["artifacts"].as_array() {
                    for artifact in artifacts {
                        keys(artifact, &["asset", "media_type"])?;
                        if !artifact["media_type"].is_string() {
                            return Err(bad("invalid background job artifact"));
                        }
                        add(&mut deps, &artifact["asset"], false)?;
                    }
                }
            }
            "skill.selection" => {
                // Selection semantics are validated by each snapshot wrapper.
                // Unreferenced malformed audit evidence is preserved, never
                // promoted to authority; Runtime recovers it as clear+diagnostic.
            }
            crate::compaction::L2_CANDIDATE_EVENT => {
                let candidate: crate::compaction::L2Candidate = parse(p)?;
                let prior = &history[..index];
                let source_index = prior
                    .iter()
                    .rposition(|snapshot| candidate.matches_snapshot(snapshot))
                    .ok_or_else(|| bad("L2 candidate lacks its summary request snapshot"))?;
                let source = &history[source_index];
                if !candidate_source_ids.insert(source.event_id) {
                    return Err(bad("duplicate L2 candidate for one summary request"));
                }
                // The request-body asset is diagnostic and can be omitted. Check
                // the reservation against the canonical request, not its metadata.
                let request = crate::projection::project_snapshot(read, source, prior)
                    .map_err(|_| bad("cannot rebuild L2 candidate request"))?;
                let bytes = encode(&request)?;
                if crate::compaction::digest(&bytes) != candidate.request_sha256 {
                    return Err(bad("L2 candidate request digest mismatch"));
                }
                let settlement =
                    l2_candidate_settlement(history, source_index, index, bytes.len() as u64)?;
                let settled_usage = settlement
                    .payload
                    .get("usage")
                    .filter(|usage| usage.is_object());
                let bytes = checked_asset(read, &candidate.output_asset)?;
                crate::compaction::parse_l2_summary(&bytes)
                    .map_err(|_| bad("invalid L2 candidate output"))?;
                add(&mut deps, &p["output_asset"], true)?;
                completed_l2_candidates.insert(event.event_id, (source, settled_usage));
            }
            "context.summary" => {
                // Asset-only audit event: summary text never appears here.
                keys(
                    p,
                    &[
                        "run_id",
                        "step_id",
                        "snapshot_event_id",
                        "main_snapshot_event_id",
                        "candidate_event_id",
                        "reused",
                        "purpose",
                        "status",
                        "mode",
                        "summary_asset",
                        "summary_sha256",
                        "summary_bytes",
                        "covered_event_ids",
                        "covered_count",
                        "selection",
                        "finish_reason",
                        "usage",
                    ],
                )?;
                uuid_fields(p, &["run_id", "step_id", "snapshot_event_id"])?;
                if p["purpose"] != "context_summary"
                    || p["status"] != "ok"
                    || p.get("mode")
                        .is_some_and(|mode| !matches!(mode.as_str(), Some("automatic" | "manual")))
                {
                    return Err(bad("invalid context summary audit status"));
                }
                let asset = reference(&p["summary_asset"])?;
                if p["summary_sha256"].as_str() != Some(asset.sha256.as_str())
                    || p["summary_bytes"].as_u64() != Some(asset.bytes)
                    || p["summary_bytes"].as_u64() == Some(0)
                {
                    return Err(bad("context summary asset metadata mismatch"));
                }
                let bytes = checked_asset(read, &asset)?;
                if bytes.len() as u64 != asset.bytes
                    || crate::compaction::digest(&bytes) != asset.sha256
                    || std::str::from_utf8(&bytes).is_err()
                {
                    return Err(bad("context summary asset mismatch"));
                }
                add(&mut deps, &p["summary_asset"], true)?;
                let covered: Vec<Uuid> = parse(&p["covered_event_ids"])?;
                if covered.iter().any(Uuid::is_nil)
                    || p["covered_count"].as_u64() != Some(covered.len() as u64)
                    || covered.iter().any(|id| !history_ids.contains(id))
                {
                    return Err(bad("invalid context summary coverage audit"));
                }
                let expected = if p.get("candidate_event_id").is_some()
                    || p.get("main_snapshot_event_id").is_some()
                    || p.get("reused").is_some()
                {
                    let candidate_id: Uuid = parse(&p["candidate_event_id"])?;
                    let main_id: Uuid = parse(&p["main_snapshot_event_id"])?;
                    if !summary_application_ids.insert(main_id) {
                        return Err(bad("duplicate L2 summary application"));
                    }
                    let reused = p["reused"]
                        .as_bool()
                        .ok_or_else(|| bad("invalid L2 reuse flag"))?;
                    let (source, settled_usage) = completed_l2_candidates
                        .get(&candidate_id)
                        .copied()
                        .ok_or_else(|| bad("summary audit references an unknown L2 candidate"))?;
                    let main = history[..index]
                        .iter()
                        .rev()
                        .find(|e| {
                            e.event_id == main_id
                                && e.kind == "request.snapshot"
                                && e.payload["purpose"] == "main"
                                && e.payload["projection_version"] == 4
                        })
                        .ok_or_else(|| bad("summary audit references an unknown main snapshot"))?;
                    if p["snapshot_event_id"] != json!(source.event_id)
                        || main.payload["context_summary_candidate_event_id"] != json!(candidate_id)
                        || p["run_id"] != main.payload["run_id"]
                        || p["step_id"] != main.payload["step_id"]
                        || p["selection"] != source.payload["selection"]
                        || reused
                            == (p["run_id"] == source.payload["run_id"]
                                && p["step_id"] == source.payload["step_id"])
                        || (reused
                            && (p.get("usage").is_some() || p.get("finish_reason").is_some()))
                    {
                        return Err(bad("context summary application binding mismatch"));
                    }
                    if !reused && p.get("usage") != settled_usage {
                        return Err(bad(
                            "context summary usage disagrees with its settled attempt",
                        ));
                    }
                    planned_applications
                        .get(&main_id)
                        .filter(|(planned, _)| &asset == planned)
                        .map(|(_, covered)| covered)
                        .ok_or_else(|| bad("context summary has no matching application plan"))?
                } else {
                    planned_summary_coverage
                        .get(&asset.sha256)
                        .ok_or_else(|| bad("context summary has no matching v4 plan coverage"))?
                };
                if expected != &covered {
                    return Err(bad("context summary coverage disagrees with its plan"));
                }
                if let Some(value) = p.get("selection") {
                    validate_model_selection(value)?;
                }
                if p.get("finish_reason").is_some_and(|v| !v.is_string())
                    || p.get("usage").is_some_and(|v| !v.is_object())
                {
                    return Err(bad("invalid context summary audit metadata"));
                }
            }
            "model.request.started" => {
                keys(
                    p,
                    &[
                        "run_id",
                        "step_id",
                        "snapshot_event_id",
                        "attempt_id",
                        "attempt",
                        "generation",
                        "meaning",
                    ],
                )?;
                uuid_fields(
                    p,
                    &[
                        "run_id",
                        "step_id",
                        "snapshot_event_id",
                        "attempt_id",
                        "generation",
                    ],
                )?;
                if p["attempt"].as_u64().is_none() || p["meaning"] != "durable_admission_may_send" {
                    return Err(bad("invalid model admission schema"));
                }
            }
            "model.failed" => {
                keys(
                    p,
                    &[
                        "run_id",
                        "step_id",
                        "attempt_id",
                        "snapshot_event_id",
                        "kind",
                        "code",
                        "http_status",
                        "partial_audit_asset",
                        "retryable",
                        "purpose",
                    ],
                )?;
                let denied_approval = p["purpose"] == "auto_approval"
                    && p["code"] == "auto_approval_tool_calls_forbidden";
                if denied_approval {
                    uuid_fields(p, &["run_id", "step_id", "snapshot_event_id"])?;
                    if p["kind"] != "protocol" || p["retryable"] != false {
                        return Err(bad("invalid rejected approval audit"));
                    }
                } else if p["purpose"] == "main" && p["code"] == "model_tool_calls_forbidden" {
                    keys(
                        p,
                        &[
                            "purpose",
                            "run_id",
                            "step_id",
                            "snapshot_event_id",
                            "kind",
                            "code",
                            "retryable",
                            "partial_audit_asset",
                        ],
                    )?;
                    uuid_fields(p, &["run_id", "step_id", "snapshot_event_id"])?;
                    if p["kind"] != "protocol" || p["retryable"] != false {
                        return Err(bad("invalid capability refusal audit"));
                    }
                    reference(&p["partial_audit_asset"])?;
                } else {
                    if p.get("purpose").is_some() {
                        return Err(bad("unsupported model failure purpose"));
                    }
                    uuid_fields(p, &["run_id", "step_id", "attempt_id", "snapshot_event_id"])?;
                }
                if !p["kind"].is_string()
                    || !p["code"].is_string()
                    || !p["retryable"].is_boolean()
                    || p.get("http_status").is_some_and(|v| {
                        !v.is_null() && !v.as_u64().is_some_and(|n| (100..=999).contains(&n))
                    })
                {
                    return Err(bad("invalid model failure schema"));
                }
                // Audit only: validate its DTO if present, but never follow it as a model dependency.
                if let Some(asset) = p.get("partial_audit_asset").filter(|v| !v.is_null()) {
                    reference(asset)?;
                }
            }
            "model.response" => {
                uuid_fields(p, &["run_id", "step_id", "snapshot_event_id"])?;
                if !matches!(p["purpose"].as_str(), Some("main" | "auto_approval")) {
                    return Err(bad("unsupported model response purpose"));
                }
                keys(
                    p,
                    &[
                        "run_id",
                        "step_id",
                        "purpose",
                        "snapshot_event_id",
                        "usage",
                        "metadata",
                        "finish_reason",
                        "inspection_candidate",
                        "call_slots",
                        "call_slots_asset",
                        "message",
                        "message_asset",
                    ],
                )?;
                if let Some(asset) = p.get("call_slots_asset") {
                    add(&mut deps, asset, true)?;
                }
            }
            "user.message" => {
                keys(
                    p,
                    &[
                        "input_id",
                        "operation_id",
                        "injected_at",
                        "step_id",
                        "message",
                        "message_asset",
                        "origin",
                        "created_at",
                        "timezone",
                        "rendering_version",
                        "original_content",
                        "original_content_asset",
                        "team_message",
                        "team_completion",
                        "team_manual_completion",
                        "images",
                        "documents",
                    ],
                )?;
                if let Some(asset) = p.get("original_content_asset") {
                    add(&mut deps, asset, true)?;
                }
                if let Some(images) = p.get("images") {
                    let images: Vec<crate::images::InputImage> = parse(images)?;
                    crate::images::validate_inputs(&images).map_err(bad)?;
                    for image in images {
                        add(&mut deps, &json!(image.asset), true)?;
                    }
                }
                if let Some(documents) = p.get("documents") {
                    let documents: Vec<crate::document_uploads::InputDocument> = parse(documents)?;
                    crate::document_uploads::validate_documents(&documents).map_err(bad)?;
                    for document in documents {
                        add(&mut deps, &json!(document.asset), true)?;
                    }
                }
                crate::projection::message_from_reader(read, event)?;
                uuid_fields(p, &["input_id", "operation_id", "step_id"])?;
                timestamp(
                    p["injected_at"]
                        .as_str()
                        .ok_or_else(|| bad("invalid input injection time"))?,
                )?;
            }
            "tool.result" => {
                crate::recall::validate_frozen(read, event, history)?;
                let mut fields = vec![
                    "call_id",
                    "primary_result_event_id",
                    "provider_tool_id",
                    "status",
                    "effect",
                    "tool_layer_failure",
                    "format_error",
                    "message",
                    "message_asset",
                    "instruction_scopes",
                    "root_instruction_scopes",
                    "root_image",
                ];
                if let Some(value) = p.get("root_image") {
                    let record: crate::root_images::RootImageRecord = parse(value)?;
                    record.validate()?;
                    if p["run_id"] != json!(record.run_id) || p["step_id"] != json!(record.step_id)
                    {
                        return Err(bad("private image result execution identity differs"));
                    }
                    fields.extend(["run_id", "step_id"]);
                }
                keys(p, &fields)?;
                uuid_fields(p, &["call_id", "primary_result_event_id"])?;
                if !p["provider_tool_id"].is_string()
                    || !p["tool_layer_failure"].is_boolean()
                    || !p["format_error"].is_boolean()
                {
                    return Err(bad("invalid tool result schema"));
                }
            }
            _ => {} // Only the Storage whitelist reached here; audit payloads are not dependencies.
        }
        if matches!(
            event.kind.as_str(),
            "user.message" | "reminder.injected" | "model.response" | "tool.result"
        ) {
            if let Some(asset) = p.get("message_asset") {
                add(&mut deps, asset, true)?;
            }
            let message = event_message(event, read)?;
            validate_message(&message)?;
            if event.kind == "model.response" {
                validate_slots(p, &message, read, &mut slot_identities)?;
                crate::context_policy::validate_response(event, &message, history)?;
            }
            let role = match event.kind.as_str() {
                "user.message" | "reminder.injected" => "user",
                "model.response" => "assistant",
                _ => "tool",
            };
            if message["role"] != role {
                return Err(bad("invalid authoritative message role"));
            }
            // This is the ONLY string interpreted as an Outcome: the Harness-owned
            // tool.result message envelope. Never recurse into result/user/metadata.
            if event.kind == "tool.result" {
                if message["tool_call_id"] != p["provider_tool_id"] {
                    return Err(bad("tool result provider identity mismatch"));
                }
                let content = message["content"]
                    .as_str()
                    .ok_or_else(|| bad("invalid tool outcome content"))?;
                let outcome: Value = decode(content.as_bytes())?;
                keys(&outcome, &["status", "effect", "result", "artifacts"])?;
                if outcome["status"] != p["status"] || outcome["effect"] != p["effect"] {
                    return Err(bad("tool outcome envelope mismatch"));
                }
                if let Some(intent) = p["call_id"]
                    .as_str()
                    .and_then(|raw| Uuid::parse_str(raw).ok())
                    .and_then(|id| skill_intents.get(&id))
                {
                    let result_seq = event
                        .seq
                        .parse::<u64>()
                        .map_err(|_| bad("invalid skill result sequence"))?;
                    if intent.snapshot_seq >= intent.response_seq
                        || intent.response_seq >= intent.intent_seq
                        || intent.intent_seq >= result_seq
                        || event.event_id != intent.primary_result_event_id
                        || p["primary_result_event_id"] != json!(event.event_id)
                    {
                        return Err(bad("skill result identity or event order is invalid"));
                    }
                    if outcome["effect"] != "none" {
                        return Err(bad("skill reads must not claim an execution effect"));
                    }
                    if outcome["status"] == "completed" {
                        let result = &outcome["result"];
                        crate::skills::validate_content(result)
                            .map_err(|_| bad("invalid frozen skill content"))?;
                        if result["id"] != intent.arguments["id"]
                            || result["path"] != intent.arguments["path"]
                            || result["source"] != intent.entry["source"]
                            || result["name"] != intent.entry["name"]
                            || result["manifest_sha256"] != intent.entry["manifest_sha256"]
                        {
                            return Err(bad(
                                "skill result disagrees with intent or frozen catalog",
                            ));
                        }
                        let identity = (
                            result["id"].as_str().unwrap_or_default().to_owned(),
                            result["manifest_sha256"]
                                .as_str()
                                .unwrap_or_default()
                                .to_owned(),
                        );
                        if result["path"] == crate::skills::MANIFEST_PATH {
                            if result["sha256"] != intent.entry["sha256"]
                                || result["bytes"] != intent.entry["bytes"]
                            {
                                return Err(bad("skill body disagrees with frozen catalog"));
                            }
                            loaded_skill_bodies.insert(identity);
                        } else if !intent.explicit && !loaded_skill_bodies.contains(&identity) {
                            return Err(bad("skill resource has no prior matching body"));
                        }
                    }
                } else {
                    let call_id = p["call_id"]
                        .as_str()
                        .and_then(|raw| Uuid::parse_str(raw).ok());
                    if let Some(slot) = call_id.and_then(|id| skill_slots.get(&id)) {
                        let result_seq = event
                            .seq
                            .parse::<u64>()
                            .map_err(|_| bad("invalid skill result sequence"))?;
                        if event.event_id != slot.primary_result_event_id
                            || p["primary_result_event_id"] != json!(event.event_id)
                            || result_seq <= slot.response_seq
                            || outcome["status"] == "completed"
                            || outcome["effect"] != "none"
                        {
                            return Err(bad(
                                "unintended skill result identity, order or completion",
                            ));
                        }
                    }
                    if outcome["status"] == "completed"
                        && crate::skills::validate_content(&outcome["result"]).is_ok()
                    {
                        return Err(bad("skill result has no read intent"));
                    }
                }
                crate::root_instructions::validate_result(event, &outcome, history).map_err(bad)?;
                let instruction_scopes = p.get("instruction_scopes");
                let evidence_scopes = outcome["result"].pointer("/project_instructions/scope_dirs");
                if instruction_scopes != evidence_scopes {
                    return Err(bad("instruction scope evidence mismatch"));
                }
                if let Some(value) = instruction_scopes {
                    let scopes: Vec<crate::tools::InstructionScope> = parse(value)?;
                    let mut unique = BTreeSet::new();
                    if scopes.len() > 16
                        || scopes.iter().any(|scope| {
                            let path = std::path::Path::new(&scope.dir);
                            scope.dir.len() > 4096
                                || scope.dir.chars().any(char::is_control)
                                || scope.dir.contains('\\')
                                || path.is_absolute()
                                || path.components().any(|component| {
                                    matches!(
                                        component,
                                        std::path::Component::ParentDir
                                            | std::path::Component::RootDir
                                            | std::path::Component::Prefix(_)
                                    )
                                })
                        })
                        || scopes.iter().any(|scope| !unique.insert(scope.clone()))
                    {
                        return Err(bad("invalid instruction scope evidence"));
                    }
                }
                let artifacts = outcome["artifacts"]
                    .as_array()
                    .ok_or_else(|| bad("invalid tool artifacts schema"))?;
                for artifact in artifacts {
                    keys(artifact, &["asset", "media_type"])?;
                    if !artifact["media_type"].is_string() {
                        return Err(bad("invalid artifact media type"));
                    }
                    add(&mut deps, &artifact["asset"], true)?;
                }
            }
        }
    }
    validate_reminder_chains(history, read)?;
    let total: u64 = deps.values().map(|(reference, _)| reference.bytes).sum();
    if total > MAX_TOTAL_BYTES as u64 {
        return Err(bad("bundle dependency total exceeds limit"));
    }
    Ok(deps)
}

fn validate_summary(
    summary: &Summary,
    manifest: &Manifest,
    cancel: &CancellationToken,
) -> Result<(), RpcError> {
    if summary.version != 1
        || summary.scope != "session"
        || summary.session_id.is_nil()
        || summary.workspace_id.is_nil()
        || summary.events.is_empty()
        || summary.events.len() > MAX_EVENTS
        || summary.event_count != summary.events.len() as u64
        || summary.cutoff_seq != summary.events.last().unwrap().seq
    {
        return Err(bad("invalid metadata summary range or identity"));
    }
    validate_range(
        manifest,
        summary.session_id,
        summary.events.len(),
        &summary.cutoff_seq,
    )?;
    for time in [&summary.created_at, &summary.updated_at] {
        if utc_time(time)? != *time {
            return Err(bad("summary timestamps must be canonical UTC"));
        }
    }
    let mut ids = HashSet::new();
    for (index, event) in summary.events.iter().enumerate() {
        checkpoint(cancel, "verify_summary_event")?;
        if event.event_id.is_nil()
            || !ids.insert(event.event_id)
            || event.seq != (index + 1).to_string()
            || (index == 0) != (event.kind == "session.created")
            || (index > 0 && event_impact(&event.kind).is_none())
            || utc_time(&event.created_at)? != event.created_at
        {
            return Err(bad("invalid metadata summary event"));
        }
    }
    if summary.events[0].created_at != summary.created_at {
        return Err(bad("metadata summary creation time mismatch"));
    }
    Ok(())
}

fn validate_state(state: &State, session: Uuid) -> Result<(), RpcError> {
    if state.version != 1 || state.session_id != session {
        return Err(bad("unsupported state schema or session"));
    }
    if state
        .session_metadata
        .as_ref()
        .is_some_and(|metadata| metadata.session_id != session)
    {
        return Err(bad("invalid session metadata observation"));
    }
    let mut verification_operations = HashSet::new();
    let mut verification_events = HashSet::new();
    for record in &state.verifications {
        if record.session_id != session
            || record.operation_id.is_nil()
            || record.call_id.is_nil()
            || record.primary_event_id.is_nil()
            || record.event_id.is_nil()
            || record.input_id.is_nil()
            || !verification_operations.insert(record.operation_id)
            || !verification_events.insert(record.event_id)
        {
            return Err(bad("invalid verification observation identity"));
        }
        timestamp(&record.created_at)?;
    }
    let mut ids = HashSet::new();
    for input in &state.inputs {
        crate::images::validate_inputs(&input.images).map_err(bad)?;
        if !input.images.is_empty() && input.origin != crate::journal::InputOrigin::User {
            return Err(bad("images outside direct user input"));
        }
        crate::document_uploads::validate_documents(&input.documents).map_err(bad)?;
        if !input.documents.is_empty() && input.origin != crate::journal::InputOrigin::User {
            return Err(bad("documents outside direct user input"));
        }
        if input.session_id != session
            || input.id.is_nil()
            || input.operation_id.is_nil()
            || !ids.insert(input.id)
        {
            return Err(bad("invalid input identity or session"));
        }
        timestamp(&input.created_at)?;
    }
    ids.clear();
    for run in &state.runs {
        if run.session_id != session
            || run.id.is_nil()
            || !ids.insert(run.id)
            || ![
                "active",
                "waiting_approval",
                "completed",
                "failed",
                "stopped",
                "interrupted",
                "needs_review",
            ]
            .contains(&run.status.as_str())
        {
            return Err(bad("invalid run record"));
        }
        timestamp(&run.created_at)?;
        if let Some(time) = &run.finished_at {
            timestamp(time)?;
        }
    }
    ids.clear();
    let mut calls = HashSet::new();
    for approval in &state.approvals {
        if approval.session_id != session
            || approval.id.is_nil()
            || approval.call_id.is_nil()
            || !ids.insert(approval.id)
            || !calls.insert(approval.call_id)
            || !["pending", "approved", "denied"].contains(&approval.status.as_str())
        {
            return Err(bad("invalid approval record"));
        }
        timestamp(&approval.created_at)?;
        timestamp(&approval.updated_at)?;
    }
    Ok(())
}

fn valid_name(name: &str) -> bool {
    matches!(
        name,
        "manifest.json" | "session.json" | "state.json" | "events.jsonl" | "summary.json"
    ) || name.strip_prefix("assets/").is_some_and(valid_hash)
}
#[cfg(test)]
fn write_zip(files: &BTreeMap<String, Vec<u8>>) -> Result<Vec<u8>, RpcError> {
    write_zip_cancellable(files, &CancellationToken::new())
}
fn write_zip_cancellable(
    files: &BTreeMap<String, Vec<u8>>,
    cancel: &CancellationToken,
) -> Result<Vec<u8>, RpcError> {
    checkpoint(cancel, "zip_start")?;
    if files.len() > MAX_ENTRIES {
        return Err(bad("bundle entry count exceeds limit"));
    }
    let mut zip = ZipWriter::new(Bounded::new(MAX_BUNDLE_BYTES));
    let options = SimpleFileOptions::default()
        .compression_method(CompressionMethod::Deflated)
        .unix_permissions(0o600);
    for (name, bytes) in files {
        checkpoint(cancel, "zip_entry")?;
        zip.start_file(name, options)
            .map_err(|_| bad("cannot write bounded bundle entry"))?;
        // Bound CPU work entering the compressor, not just its output writes.
        for chunk in bytes.chunks(ZIP_INPUT_CHUNK) {
            checkpoint(cancel, "zip_chunk")?;
            zip.write_all(chunk)
                .map_err(|_| bad("bundle archive exceeds 16 MiB"))?;
        }
    }
    checkpoint(cancel, "zip_finish")?;
    let bytes = zip
        .finish()
        .map(Bounded::bytes)
        .map_err(|_| bad("cannot finish bounded bundle archive"))?;
    checkpoint(cancel, "zip_done")?;
    Ok(bytes)
}

/// Shared bounded ZIP writer used by KB export. The caller supplies only
/// controlled entry names and bytes; no session manifest semantics are implied.
pub(crate) fn write_bundle_zip(
    files: &BTreeMap<String, Vec<u8>>,
    cancel: &CancellationToken,
) -> Result<Vec<u8>, RpcError> {
    write_zip_cancellable(files, cancel)
}

/// Owned consistency snapshot taken under the caller's Storage serialization
/// boundary. Compression, dependency validation and self-verification run only
/// after Storage is released.
pub(crate) struct ExportSnapshot {
    info: SessionInfo,
    history: Vec<JournalEvent>,
    jsonl: Vec<u8>,
    state: Option<State>,
}

/// Physical verification and operation ownership errors take precedence over the format limit.
pub(crate) struct ExportJournal {
    pub(crate) previous: Option<JournalEvent>,
    contents: Result<(Vec<JournalEvent>, Bounded), RpcError>,
}

pub(crate) fn read_export_journal(
    store: &Storage,
    session: Uuid,
    operation: Option<Uuid>,
    cancel: &CancellationToken,
) -> Result<ExportJournal, RpcError> {
    let mut contents = Ok((Vec::new(), Bounded::new(MAX_ENTRY_BYTES)));
    let previous = store.visit_export_journal(session, operation, |event| {
        let Ok((history, jsonl)) = &mut contents else {
            return;
        };
        let append = || {
            checkpoint(cancel, "event")?;
            if history.len() >= MAX_EVENTS {
                return Err(bad("bundle event count exceeds limit"));
            }
            let line = encode(&event)?;
            if line.len() + 1 > MAX_LINE_BYTES {
                return Err(bad("bundle journal line exceeds limit"));
            }
            jsonl
                .write_all(&line)
                .and_then(|_| jsonl.write_all(b"\n"))
                .map_err(|_| bad("bundle journal exceeds 16 MiB"))?;
            history.push(event);
            Ok(())
        };
        if let Err(error) = append() {
            // Release the prefix. Storage still checks the suffix and looks for the operation.
            contents = Err(error);
        }
    })?;
    Ok(ExportJournal { previous, contents })
}

/// Join the caller's verified history with state from the same serialized store view.
pub(crate) fn snapshot_export(
    store: &Storage,
    session: Uuid,
    journal: ExportJournal,
    options: ExportOptions,
    cancel: &CancellationToken,
) -> Result<ExportSnapshot, RpcError> {
    let info = read_step(cancel, || store.get_session(session))?;
    let (history, jsonl) = journal.contents?;
    // State rows are read in the same serialized window as the journal; the
    // bundle therefore never mixes a cutoff history with post-cutoff metadata.
    let state = if options.redaction == RedactionMode::MetadataOnly {
        None
    } else {
        Some(State {
            version: 1,
            session_id: session,
            controls: read_step(cancel, || store.controls(session))?,
            inputs: read_step(cancel, || store.list_inputs(session))?,
            runs: read_step(cancel, || store.list_runs(session))?,
            approvals: read_step(cancel, || store.list_approvals(session))?,
            session_metadata: Some(read_step(cancel, || store.session_metadata(session))?),
            verifications: read_step(cancel, || store.list_verifications(session))?,
        })
    };
    Ok(ExportSnapshot {
        info,
        history,
        jsonl: jsonl.bytes(),
        state,
    })
}

impl ExportSnapshot {
    /// Pure construction and zero-trust self-verification. `asset_read` is the
    /// only remaining storage touch; it is called for one content-addressed
    /// reference at a time and its bytes are re-validated here.
    pub(crate) fn build(
        self,
        options: ExportOptions,
        cancel: &CancellationToken,
        asset_read: &dyn Fn(&AssetRef) -> Result<Vec<u8>, RpcError>,
    ) -> Result<BuiltExport, RpcError> {
        let ExportSnapshot {
            info,
            history,
            jsonl,
            state,
        } = self;
        build_export_inner(info, history, jsonl, state, options, cancel, asset_read)
    }
}

/// Compatibility wrapper: only the completed, verified Full archive is persisted.
pub fn export_session(store: &mut Storage, session: Uuid) -> Result<ExportResult, RpcError> {
    let built = build_export(
        store,
        session,
        ExportOptions::default(),
        &CancellationToken::new(),
    )?;
    let archive = store.put_asset(&built.bytes)?;
    Ok(ExportResult {
        archive,
        filename: built.filename,
        replay: built.replay,
    })
}

/// Compatibility read/construct boundary for callers that already hold Storage.
/// The snapshot read and the pure build are separated internally; the temporary
/// export service calls `snapshot_export`/`ExportSnapshot::build` directly so
/// Storage is released before compression and self-verification.
/// No event, asset, cache or audit is written. Cancellation is cooperative and
/// cannot interrupt a single kernel/storage read (asset reads are at most 16 MiB).
pub fn build_export(
    store: &Storage,
    session: Uuid,
    options: ExportOptions,
    cancel: &CancellationToken,
) -> Result<BuiltExport, RpcError> {
    checkpoint(cancel, "start")?;
    let journal = read_step(cancel, || read_export_journal(store, session, None, cancel))?;
    let snapshot = snapshot_export(store, session, journal, options, cancel)?;
    let result = snapshot.build(
        options,
        cancel,
        &(|reference: &AssetRef| store.read_asset(reference)),
    );
    // Preserve a static cancellation result even if an inner parser/reader maps errors.
    checkpoint(cancel, "deliver")?;
    result
}
/// The manifest records the newest frozen projection schema in this history.
/// Sessions that only ever wrote v1/v2/v3 keep their original value; a v4
/// history advertises v4 so older readers fail closed instead of guessing.
///
/// A future v5+ snapshot is *not* clamped down: stamping it as v4 would make an
/// older reader accept and misread it, which is exactly the guess this field
/// exists to prevent. Building fails closed instead.
fn manifest_projection_version(history: &[JournalEvent]) -> Result<u32, RpcError> {
    let newest = history
        .iter()
        .filter(|event| event.kind == "request.snapshot")
        .filter_map(|event| event.payload["projection_version"].as_u64())
        .max()
        .unwrap_or(1);
    if !matches!(newest, 1..=4) {
        return Err(bad("unsupported projection version"));
    }
    u32::try_from(newest).map_err(|_| bad("unsupported projection version"))
}

fn build_export_inner(
    info: SessionInfo,
    history: Vec<JournalEvent>,
    jsonl: Vec<u8>,
    state: Option<State>,
    options: ExportOptions,
    cancel: &CancellationToken,
    asset_read: &dyn Fn(&AssetRef) -> Result<Vec<u8>, RpcError>,
) -> Result<BuiltExport, RpcError> {
    let session = info.id;
    validate_history(&info, &history, cancel)?;
    // The snapshot loop already proved contiguous, in-limit sequences.
    let after: u64 = history
        .last()
        .map(|event| {
            event
                .seq
                .parse()
                .map_err(|_| bad("invalid journal sequence"))
        })
        .transpose()?
        .unwrap_or(0);
    if options.redaction != RedactionMode::MetadataOnly
        && history.iter().any(|event| {
            event.kind == "tool.result"
                && event.payload["status"] == "completed"
                && has_restricted_original(event)
        })
    {
        return Err(RpcError::new(
            crate::wire::CONFLICT,
            "restricted original images require offline preservation",
        )
        .with_data(
            json!({"code":"root_image_full_export_denied","metadata_only_available":true}),
        ));
    }
    let projection_version = manifest_projection_version(&history)?;
    let event_count = history.len() as u64;
    let cutoff_seq = after.to_string();
    let redacted = options.redaction == RedactionMode::MetadataOnly;
    let read = |reference: &AssetRef| read_step(cancel, || asset_read(reference));
    let (mut files, deps): (BTreeMap<String, Vec<u8>>, Dependencies) = if redacted {
        let mut events = Vec::with_capacity(history.len());
        for event in &history {
            checkpoint(cancel, "summary_event")?;
            events.push(SummaryEvent {
                event_id: event.event_id,
                seq: event.seq.clone(),
                kind: event.kind.clone(),
                created_at: utc_time(&event.created_at)?,
            });
        }
        let summary = Summary {
            version: 1,
            scope: "session".into(),
            session_id: session,
            workspace_id: info.workspace_id,
            cutoff_seq: cutoff_seq.clone(),
            event_count,
            created_at: utc_time(&info.created_at)?,
            updated_at: utc_time(&info.updated_at)?,
            events,
        };
        (
            BTreeMap::from([("summary.json".into(), encode(&summary)?)]),
            Dependencies::new(),
        )
    } else {
        let state = state.ok_or_else(|| bad("missing export state"))?;
        validate_state(&state, session)?;
        let mut deps = dependencies(&history, &read, cancel)?;
        input_attachment_dependencies(&mut deps, session, &state.inputs, &history, &read)?;
        (
            BTreeMap::from([
                ("session.json".into(), encode(&info)?),
                ("state.json".into(), encode(&state)?),
                ("events.jsonl".into(), jsonl),
            ]),
            deps,
        )
    };
    let mut entries: Vec<Entry> = files
        .iter()
        .map(|(name, bytes)| Entry {
            name: name.clone(),
            bytes: bytes.len() as u64,
            sha256: hash(bytes),
            required: true,
        })
        .collect();
    let mut total: usize = files.values().map(Vec::len).sum();
    for (reference, required) in deps.values() {
        checkpoint(cancel, "asset")?;
        let name = format!("assets/{}", reference.sha256);
        entries.push(Entry {
            name: name.clone(),
            bytes: reference.bytes,
            sha256: reference.sha256.clone(),
            required: *required,
        });
        let result = checked_asset(&read, reference);
        checkpoint(cancel, "asset_done")?;
        match result {
            Ok(bytes) => {
                total = total
                    .checked_add(bytes.len())
                    .ok_or_else(|| bad("bundle total overflow"))?;
                if total > MAX_TOTAL_BYTES {
                    return Err(bad("bundle expanded total exceeds 128 MiB"));
                }
                files.insert(name, bytes);
            }
            Err(error) if *required => return Err(error),
            Err(_) => {} // Missing optional debug copies still generate verifier warnings.
        }
    }
    let manifest = Manifest {
        version: 2,
        session_id: session,
        projection_version,
        exported_at: Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
        entries,
        scope: Some("session".into()),
        cutoff_seq: Some(cutoff_seq.clone()),
        event_count: Some(event_count),
        redaction: Some(options.redaction),
        redacted: Some(redacted),
        not_full_backup: Some(true),
        authoritative_journal: Some(!redacted),
        notice: Some(
            if redacted {
                METADATA_NOTICE
            } else {
                FULL_NOTICE
            }
            .into(),
        ),
    };
    let manifest_bytes = encode(&manifest)?;
    if total + manifest_bytes.len() > MAX_TOTAL_BYTES {
        return Err(bad("bundle expanded total exceeds 128 MiB"));
    }
    files.insert("manifest.json".into(), manifest_bytes);
    let bytes = write_zip_cancellable(&files, cancel)?;
    let verified = verify_bundle_cancellable(&bytes, cancel)?;
    Ok(BuiltExport {
        bytes,
        filename: format!("{session}.zip"),
        replay: verified["replay"].clone(),
        cutoff_seq,
        event_count,
        redacted,
    })
}

fn u16_at(bytes: &[u8], offset: usize) -> Result<usize, RpcError> {
    let data = bytes
        .get(offset..offset + 2)
        .ok_or_else(|| bad("truncated ZIP structure"))?;
    Ok(u16::from_le_bytes([data[0], data[1]]) as usize)
}
fn u32_at(bytes: &[u8], offset: usize) -> Result<usize, RpcError> {
    let data = bytes
        .get(offset..offset + 4)
        .ok_or_else(|| bad("truncated ZIP structure"))?;
    Ok(u32::from_le_bytes([data[0], data[1], data[2], data[3]]) as usize)
}
fn zip_extra(bytes: &[u8], start: usize, length: usize) -> Result<(), RpcError> {
    let end = start
        .checked_add(length)
        .filter(|end| *end <= bytes.len())
        .ok_or_else(|| bad("truncated ZIP extra field"))?;
    let mut offset = start;
    while offset < end {
        if end - offset < 4 {
            return Err(bad("truncated ZIP extra header"));
        }
        if u16_at(bytes, offset)? == 1 {
            return Err(bad("ZIP64 is not supported"));
        }
        offset = offset
            .checked_add(4 + u16_at(bytes, offset + 2)?)
            .filter(|next| *next <= end)
            .ok_or_else(|| bad("invalid ZIP extra field length"))?;
    }
    Ok(())
}
fn descriptor_end(
    bytes: &[u8],
    start: usize,
    central: usize,
    crc: usize,
    compressed: usize,
    size: usize,
) -> Result<usize, RpcError> {
    // A classic data descriptor has three u32 fields and an optional signature.
    // Try the unsigned form first: a CRC may itself equal the signature value.
    for signature_bytes in [0, 4] {
        let end = start
            .checked_add(signature_bytes + 12)
            .ok_or_else(|| bad("ZIP descriptor overflow"))?;
        if end > central {
            continue;
        }
        if signature_bytes != 0 && bytes.get(start..start + 4) != Some(b"PK\x07\x08".as_slice()) {
            continue;
        }
        let fields = start + signature_bytes;
        if u32_at(bytes, fields)? == crc
            && u32_at(bytes, fields + 4)? == compressed
            && u32_at(bytes, fields + 8)? == size
        {
            return Ok(end);
        }
    }
    Err(bad("missing or inconsistent ZIP data descriptor"))
}
/// Preflight the raw central directory BEFORE ZipArchive allocates/indexes it.
/// Classic, single-disk ZIP only; ZIP64/comments/SFX are unnecessary for 16 MiB.
/// Detect duplicates even if a ZIP library would collapse them by filename.
fn zip_preflight(bytes: &[u8]) -> Result<usize, RpcError> {
    if bytes.len() > MAX_BUNDLE_BYTES || bytes.len() < 22 {
        return Err(bad("bundle archive size outside limits"));
    }
    let end = bytes.len() - 22;
    if bytes.get(end..end + 4) != Some(b"PK\x05\x06".as_slice())
        || u16_at(bytes, end + 4)? != 0
        || u16_at(bytes, end + 6)? != 0
        || u16_at(bytes, end + 20)? != 0
    {
        return Err(bad("unsupported ZIP envelope"));
    }
    let count = u16_at(bytes, end + 10)?;
    let start = u32_at(bytes, end + 16)?;
    if count == 0
        || count > MAX_ENTRIES
        || start == u32::MAX as usize
        || u32_at(bytes, end + 12)? == u32::MAX as usize
        || u16_at(bytes, end + 8)? != count
        || start.checked_add(u32_at(bytes, end + 12)?) != Some(end)
    {
        return Err(bad("invalid ZIP directory limits"));
    }
    let mut offset = start;
    let mut names = HashSet::new();
    let mut ranges = Vec::new();
    let mut expanded = 0usize;
    for _ in 0..count {
        if bytes.get(offset..offset + 4) != Some(b"PK\x01\x02".as_slice()) {
            return Err(bad("invalid ZIP directory"));
        }
        let flags = u16_at(bytes, offset + 8)?;
        let method = u16_at(bytes, offset + 10)?;
        let compressed = u32_at(bytes, offset + 20)?;
        let size = u32_at(bytes, offset + 24)?;
        let name_len = u16_at(bytes, offset + 28)?;
        let extra_len = u16_at(bytes, offset + 30)?;
        let comment_len = u16_at(bytes, offset + 32)?;
        let local = u32_at(bytes, offset + 42)?;
        let name_end = offset
            .checked_add(46 + name_len)
            .ok_or_else(|| bad("ZIP offset overflow"))?;
        let name_bytes = bytes
            .get(offset + 46..name_end)
            .ok_or_else(|| bad("truncated ZIP name"))?;
        let name = std::str::from_utf8(name_bytes).map_err(|_| bad("non-ASCII ZIP name"))?;
        if compressed == u32::MAX as usize
            || size == u32::MAX as usize
            || local == u32::MAX as usize
            || u16_at(bytes, offset + 6)? > 20
        {
            return Err(bad("ZIP64 or unsupported ZIP version"));
        }
        zip_extra(bytes, name_end, extra_len)?;
        // Encryption, patched data, strong encryption and unknown flag semantics are refused.
        if flags & !0x080e != 0
            || !matches!(method, 0 | 8)
            || !valid_name(name)
            || !names.insert(name)
            || local >= start
            || compressed > MAX_BUNDLE_BYTES
            || size > MAX_ENTRY_BYTES
            || u16_at(bytes, offset + 34)? != 0
        {
            return Err(bad("unsafe, duplicate, unsupported or oversized ZIP entry"));
        }
        let mode = u32_at(bytes, offset + 38)? >> 16;
        if mode & 0o170000 != 0 && mode & 0o170000 != 0o100000 {
            return Err(bad("ZIP entry is not a regular file"));
        }
        expanded = expanded
            .checked_add(size)
            .ok_or_else(|| bad("ZIP expanded total overflow"))?;
        if expanded > MAX_TOTAL_BYTES {
            return Err(bad("ZIP expanded total exceeds 128 MiB"));
        }
        if bytes.get(local..local + 4) != Some(b"PK\x03\x04".as_slice())
            || u16_at(bytes, local + 4)? != u16_at(bytes, offset + 6)?
            || u16_at(bytes, local + 6)? != flags
            || u16_at(bytes, local + 8)? != method
        {
            return Err(bad("ZIP local header mismatch"));
        }
        let local_name_len = u16_at(bytes, local + 26)?;
        let local_extra_len = u16_at(bytes, local + 28)?;
        if bytes.get(local + 30..local + 30 + local_name_len) != Some(name_bytes) {
            return Err(bad("ZIP local filename mismatch"));
        }
        zip_extra(bytes, local + 30 + local_name_len, local_extra_len)?;
        if u32_at(bytes, local + 18)? == u32::MAX as usize
            || u32_at(bytes, local + 22)? == u32::MAX as usize
        {
            return Err(bad("ZIP64 is not supported"));
        }
        let data_end = local
            .checked_add(30 + local_name_len + local_extra_len)
            .and_then(|n| n.checked_add(compressed))
            .ok_or_else(|| bad("ZIP data offset overflow"))?;
        if data_end > start {
            return Err(bad("ZIP entry overlaps directory"));
        }
        if flags & 8 == 0
            && (u32_at(bytes, local + 18)? != compressed
                || u32_at(bytes, local + 22)? != size
                || u32_at(bytes, local + 14)? != u32_at(bytes, offset + 16)?)
        {
            return Err(bad("ZIP local length or CRC mismatch"));
        }
        let range_end = if flags & 8 != 0 {
            let crc = u32_at(bytes, offset + 16)?;
            // Streaming headers may leave fields zero, or already contain the final values.
            for (field, expected) in [(14, crc), (18, compressed), (22, size)] {
                let value = u32_at(bytes, local + field)?;
                if value != 0 && value != expected {
                    return Err(bad("ZIP streaming local header mismatch"));
                }
            }
            descriptor_end(bytes, data_end, start, crc, compressed, size)?
        } else {
            data_end
        };
        ranges.push((local, range_end));
        offset = name_end
            .checked_add(extra_len + comment_len)
            .ok_or_else(|| bad("ZIP directory overflow"))?;
        if offset > end {
            return Err(bad("ZIP directory exceeds envelope"));
        }
    }
    ranges.sort_unstable();
    if offset != end
        || ranges[0].0 != 0
        || ranges.windows(2).any(|pair| pair[0].1 != pair[1].0)
        || ranges.last().map(|range| range.1) != Some(start)
    {
        return Err(bad("ZIP prefix, gap, overlap or directory mismatch"));
    }
    Ok(count)
}

// All ZIP bytes must pass verify_bundle before this private metadata re-read.
#[cfg(target_os = "linux")]
fn verified_manifest(bytes: &[u8]) -> Result<(Manifest, BTreeSet<String>), RpcError> {
    let checked = verify_bundle(bytes)?;
    if checked["redacted"] != false {
        return Err(bad(
            "retention requires a full record archive, not metadata-only output",
        ));
    }
    let mut zip = ZipArchive::new(Cursor::new(bytes)).map_err(|_| bad("invalid ZIP archive"))?;
    let mut entry = zip
        .by_name("manifest.json")
        .map_err(|_| bad("missing manifest"))?;
    let mut data = Vec::new();
    entry
        .by_ref()
        .take(MAX_ENTRY_BYTES as u64 + 1)
        .read_to_end(&mut data)
        .map_err(|_| bad("cannot read verified manifest"))?;
    if data.len() > MAX_ENTRY_BYTES {
        return Err(bad("manifest exceeds limit"));
    }
    let manifest: Manifest = decode(&data)?;
    if manifest.version != 2
        || manifest.redaction != Some(RedactionMode::Full)
        || manifest.authoritative_journal != Some(true)
    {
        return Err(bad("retention requires a current full record archive"));
    }
    // Optional copies may be absent or invalid while exact replay remains valid.
    // A declaration alone is not preservation evidence for physical retirement.
    let mut invalid = BTreeSet::new();
    for warning in checked["warnings"]
        .as_array()
        .ok_or_else(|| bad("missing verification warnings"))?
    {
        if warning["code"] != "optional_debug_copy_missing_or_invalid" {
            return Err(bad("unsupported full record warning"));
        }
        invalid.insert(
            warning["entry"]
                .as_str()
                .ok_or_else(|| bad("invalid optional copy warning"))?
                .to_owned(),
        );
    }
    let preserved = manifest
        .entries
        .iter()
        .filter(|e| !invalid.contains(&e.name))
        .filter_map(|e| e.name.strip_prefix("assets/").map(str::to_owned))
        .collect();
    Ok((manifest, preserved))
}

/// Read-only comparison; does not authorize deletion, import, or execution.
#[cfg(target_os = "linux")]
pub(crate) fn verify_retention_archive(
    store: &Storage,
    session: Uuid,
    bytes: &[u8],
) -> Result<Value, RpcError> {
    let (provided, preserved_asset_hashes) = verified_manifest(bytes)?;
    if provided.session_id != session {
        return Err(bad("archive belongs to another session"));
    }
    let current = build_export(
        store,
        session,
        ExportOptions::default(),
        &CancellationToken::new(),
    )?;
    let (expected, _) = verified_manifest(&current.bytes)?;
    let required = |manifest: Manifest| -> BTreeMap<String, (u64, String)> {
        manifest
            .entries
            .into_iter()
            .filter(|e| e.required)
            .map(|e| (e.name, (e.bytes, e.sha256)))
            .collect()
    };
    if provided.cutoff_seq != expected.cutoff_seq
        || provided.event_count != expected.event_count
        || provided.projection_version != expected.projection_version
    {
        return Err(bad("archive does not cover the current session boundary"));
    }
    let expected = required(expected);
    if required(provided) != expected {
        return Err(bad(
            "archive does not match current history, state, or required dependencies",
        ));
    }
    Ok(json!({
        "archive_sha256":hash(bytes),"archive_bytes":bytes.len(),"session_id":session,
        "cutoff_seq":current.cutoff_seq,"event_count":current.event_count,
        "required_entries":expected.len(),"source_sha256":hash(&encode(&expected)?),"preserved_asset_hashes":preserved_asset_hashes,
        "full_record_verified":true,"full_database_backup":false,"deletion_authority":false
    }))
}

/// Pure verification of untrusted archive bytes. Old runs, approvals and generation
/// values are evidence only. This is content consistency, NOT a signature, trusted
/// provenance, or permission to execute. No Storage instance is constructed here.
pub fn verify_bundle(bytes: &[u8]) -> Result<Value, RpcError> {
    verify_bundle_cancellable(bytes, &CancellationToken::new())
}
fn verify_bundle_cancellable(bytes: &[u8], cancel: &CancellationToken) -> Result<Value, RpcError> {
    checkpoint(cancel, "verify_start")?;
    let count = zip_preflight(bytes)?;
    let mut zip = ZipArchive::new(Cursor::new(bytes)).map_err(|_| bad("invalid ZIP archive"))?;
    if zip.len() != count {
        return Err(bad("ZIP directory entry count mismatch"));
    }
    let mut files = BTreeMap::new();
    let mut actual_total = 0usize;
    for index in 0..count {
        checkpoint(cancel, "verify_entry")?;
        let mut file = zip
            .by_index(index)
            .map_err(|_| bad("encrypted or invalid ZIP entry"))?;
        let name = file.name().to_owned();
        if !valid_name(&name)
            || files.contains_key(&name)
            || !matches!(
                file.compression(),
                CompressionMethod::Stored | CompressionMethod::Deflated
            )
        {
            return Err(bad("unsupported ZIP entry"));
        }
        let declared = file.size();
        let mut data = Vec::new();
        let mut chunk = [0u8; 8192];
        loop {
            checkpoint(cancel, "verify_chunk")?;
            let n = file
                .read(&mut chunk)
                .map_err(|_| bad("ZIP entry decompression or CRC failed"))?;
            if n == 0 {
                break;
            }
            if data.len() + n > MAX_ENTRY_BYTES || actual_total + n > MAX_TOTAL_BYTES {
                return Err(bad("actual ZIP expansion exceeds limits"));
            }
            actual_total += n;
            data.extend_from_slice(&chunk[..n]);
        }
        if data.len() as u64 != declared {
            return Err(bad("ZIP actual entry length mismatch"));
        }
        files.insert(name, data);
    }
    let manifest: Manifest = decode(
        files
            .get("manifest.json")
            .ok_or_else(|| bad("missing manifest"))?,
    )?;
    if !matches!(manifest.version, 1 | 2)
        || !matches!(manifest.projection_version, 1..=4)
        || manifest.session_id.is_nil()
        || manifest.entries.len() > MAX_ENTRIES - 1
    {
        return Err(bad("unsupported manifest schema or identity"));
    }
    timestamp(&manifest.exported_at)?;
    let manifest_value: Value = decode(&files["manifest.json"])?;
    let redacted = if manifest.version == 1 {
        // v1 keeps its exact original manifest contract (even explicit null extras fail).
        keys(
            &manifest_value,
            &[
                "version",
                "session_id",
                "projection_version",
                "exported_at",
                "entries",
            ],
        )?;
        false
    } else {
        let redacted = match manifest.redaction {
            Some(RedactionMode::Full) => false,
            Some(RedactionMode::MetadataOnly) => true,
            None => return Err(bad("missing manifest redaction mode")),
        };
        if manifest.scope.as_deref() != Some("session")
            || manifest.redacted != Some(redacted)
            || manifest.not_full_backup != Some(true)
            || manifest.authoritative_journal != Some(!redacted)
            || manifest.notice.as_deref()
                != Some(if redacted {
                    METADATA_NOTICE
                } else {
                    FULL_NOTICE
                })
            || !manifest
                .event_count
                .is_some_and(|n| n > 0 && n <= MAX_EVENTS as u64)
            || manifest.cutoff_seq.as_deref()
                != manifest.event_count.map(|n| n.to_string()).as_deref()
        {
            return Err(bad("invalid manifest scope, range or evidence declaration"));
        }
        redacted
    };
    let mut listed = BTreeMap::new();
    let mut warnings = Vec::new();
    let mut declared_total = files["manifest.json"].len() as u64;
    for entry in &manifest.entries {
        checkpoint(cancel, "verify_manifest_entry")?;
        if entry.name == "manifest.json"
            || !valid_name(&entry.name)
            || !valid_hash(&entry.sha256)
            || entry.bytes > MAX_ENTRY_BYTES as u64
            || listed.insert(entry.name.clone(), entry).is_some()
        {
            return Err(bad("invalid or duplicate manifest entry"));
        }
        if let Some(sha) = entry.name.strip_prefix("assets/") {
            if sha != entry.sha256 {
                return Err(bad("asset pathname digest mismatch"));
            }
        } else if !entry.required {
            return Err(bad("core bundle entry must be required"));
        }
        declared_total += entry.bytes;
        if declared_total > MAX_TOTAL_BYTES as u64 {
            return Err(bad("manifest expanded total exceeds limit"));
        }
        let matches = files
            .get(&entry.name)
            .is_some_and(|data| data.len() as u64 == entry.bytes && hash(data) == entry.sha256);
        if !matches {
            if entry.required {
                return Err(bad("required entry missing or hash/length mismatch"));
            }
            warnings
                .push(json!({"code":"optional_debug_copy_missing_or_invalid","entry":entry.name}));
        }
    }
    if files
        .keys()
        .any(|name| name != "manifest.json" && !listed.contains_key(name))
    {
        return Err(bad("unlisted ZIP entry"));
    }
    if redacted {
        // No optional extras: even a listed debug copy would disclose source content.
        if files.len() != 2 || listed.len() != 1 || !listed.contains_key("summary.json") {
            return Err(bad(
                "metadata-only bundle must contain only manifest and summary",
            ));
        }
        let summary: Summary = decode(
            files
                .get("summary.json")
                .ok_or_else(|| bad("missing metadata summary"))?,
        )?;
        validate_summary(&summary, &manifest, cancel)?;
        return Ok(json!({
            "verified":true,"session_id":summary.session_id,"entry_count":count,
            "bytes":bytes.len(),"uncompressed_bytes":actual_total,
            "scope":"session","cutoff_seq":summary.cutoff_seq,"event_count":summary.event_count,
            "redacted":true,"not_full_backup":true,"content_integrity_only":true,
            "execution_authority":false,"network_called":false,"tools_called":false,
            "warnings":[{"code":"metadata_may_remain_sensitive"}],
            "replay":{"replayable":false,"redacted":true,"requests":[],
                "network_called":false,"tools_called":false,"execution_authority":false,
                "reason":"metadata_only_not_exact_replay"}
        }));
    }
    if listed.contains_key("summary.json") {
        return Err(bad("full bundle cannot contain a metadata summary"));
    }
    for name in ["session.json", "state.json", "events.jsonl"] {
        if !listed.contains_key(name) || !files.contains_key(name) {
            return Err(bad("missing core bundle entry"));
        }
    }
    let info_value: Value = decode(&files["session.json"])?;
    keys(
        &info_value,
        &[
            "id",
            "workspace_id",
            "title",
            "status",
            "created_at",
            "updated_at",
            "interactive",
        ],
    )?;
    let info: SessionInfo = parse(&info_value)?;
    if info.id != manifest.session_id {
        return Err(bad("manifest session mismatch"));
    }
    let state_value: Value = decode(&files["state.json"])?;
    let state: State = parse(&state_value)?;
    if manifest.version == 2
        && (state.session_metadata.is_none() || !state_value["verifications"].is_array())
    {
        return Err(bad("v2 full bundle requires current state observations"));
    }
    if let Some(metadata) = state_value
        .get("session_metadata")
        .filter(|value| !value.is_null())
    {
        keys(
            metadata,
            &[
                "session_id",
                "lifecycle",
                "selection",
                "thinking_level",
                "system_prompt",
                "prompt_mode",
                "permission_mode",
                "revision",
            ],
        )?;
        if let Some(selection) = metadata.get("selection").filter(|value| !value.is_null()) {
            keys(selection, &["provider_id", "model_id"])?;
        }
    }
    if let Some(values) = state_value.get("verifications") {
        for value in values
            .as_array()
            .ok_or_else(|| bad("invalid verification records"))?
        {
            checkpoint(cancel, "verify_observation")?;
            keys(
                value,
                &[
                    "operation_id",
                    "session_id",
                    "call_id",
                    "primary_event_id",
                    "resolution",
                    "evidence",
                    "created_at",
                    "event_id",
                    "input_id",
                ],
            )?;
        }
    }
    keys(
        &state_value["controls"],
        &["user_stopped", "budget_exhausted", "needs_review"],
    )?;
    for (field, allowed) in [
        (
            "inputs",
            &[
                "id",
                "session_id",
                "operation_id",
                "content",
                "created_at",
                "consumed_by",
                "origin",
                "images",
                "documents",
            ][..],
        ),
        (
            "runs",
            &[
                "id",
                "session_id",
                "status",
                "reason",
                "created_at",
                "finished_at",
                "steps",
                "requests",
            ][..],
        ),
        (
            "approvals",
            &[
                "id",
                "session_id",
                "call_id",
                "request",
                "status",
                "reason",
                "created_at",
                "updated_at",
            ][..],
        ),
    ] {
        for value in state_value[field]
            .as_array()
            .ok_or_else(|| bad("invalid state records"))?
        {
            keys(value, allowed)?;
        }
    }
    validate_state(&state, info.id)?;
    let jsonl = &files["events.jsonl"];
    if !jsonl.ends_with(b"\n") {
        return Err(bad("journal lacks complete final line"));
    }
    let mut history = Vec::new();
    for line in jsonl[..jsonl.len() - 1].split(|b| *b == b'\n') {
        checkpoint(cancel, "verify_event")?;
        if line.is_empty() || line.len() + 1 > MAX_LINE_BYTES || history.len() >= MAX_EVENTS {
            return Err(bad("invalid journal line or event limit"));
        }
        history.push(decode::<JournalEvent>(line)?);
    }
    validate_history(&info, &history, cancel)?;
    if history.iter().any(has_restricted_original) {
        return Err(bad(
            "restricted original images require a full offline backup",
        ));
    }

    validate_range(
        &manifest,
        info.id,
        history.len(),
        &history.last().unwrap().seq,
    )?;
    let read = |reference: &AssetRef| -> Result<Vec<u8>, RpcError> {
        checkpoint(cancel, "verify_asset")?;
        let name = format!("assets/{}", reference.sha256);
        let entry = listed
            .get(&name)
            .ok_or_else(|| bad("dependency is not listed in manifest"))?;
        if !entry.required || entry.bytes != reference.bytes {
            return Err(bad("required dependency downgraded or wrong length"));
        }
        files
            .get(&name)
            .cloned()
            .ok_or_else(|| bad("required dependency is missing"))
    };
    let mut deps = dependencies(&history, &read, cancel)?;
    input_attachment_dependencies(&mut deps, info.id, &state.inputs, &history, &read)?;
    for (reference, required) in deps.values() {
        let name = format!("assets/{}", reference.sha256);
        let entry = listed
            .get(&name)
            .ok_or_else(|| bad("dependency missing from manifest"))?;
        if entry.bytes != reference.bytes || entry.required != *required {
            return Err(bad("manifest dependency requirement mismatch"));
        }
        if *required {
            checked_asset(&read, reference)?;
        }
    }
    if listed
        .keys()
        .filter_map(|name| name.strip_prefix("assets/"))
        .any(|sha| !deps.contains_key(sha))
    {
        return Err(bad("manifest contains non-Harness dependency"));
    }
    checkpoint(cancel, "replay")?;
    let replay = crate::projection::replay_events(info.id, &history, &read)
        .map_err(|_| bad("frozen request replay failed"))?;
    checkpoint(cancel, "replay_done")?;
    if replay["replayable"] != true {
        return Err(bad("rebuilt request hash mismatch"));
    }
    Ok(
        json!({"verified":true,"session_id":info.id,"entry_count":count,"bytes":bytes.len(),
        "uncompressed_bytes":actual_total,"warnings":warnings,"replay":replay,
        "content_integrity_only":true,"execution_authority":false,"redacted":false,
        "scope":"session","cutoff_seq":history.last().unwrap().seq,"event_count":history.len(),
        "not_full_backup":true}),
    )
}

#[cfg(test)]
#[path = "../tests/unit/bundle.rs"]
mod tests;

#[cfg(test)]
pub(crate) use tests::assert_fresh_summary_usage_binding;

#[cfg(test)]
mod interval_reminder_tests {
    use super::*;

    fn fixture() -> (Value, Value, Vec<Value>) {
        let run = Uuid::from_u128(7);
        let due = "2026-01-01T00:00:00.000000Z";
        let text = "interval reminder fixture";
        let message = crate::context::render_harness_message(
            crate::context::HarnessOrigin::SystemReminder,
            "2026-01-01T00:00:00.000000Z",
            "2026-01-01T00:00:00.100000Z",
            text,
        )
        .unwrap();
        (
            json!({
                "event_id":Uuid::from_u128(8),
                "run_id":run,
                "rule_id":"tasknode.interval",
                "trigger":"interval",
                "occurrence_id":due,
                "due_at":due,
                "interval_sec":600,
                "source_turn_id":run,
                "tasknode_revision":3,
                "kind":"time",
                "text":text,
                "target_agent_id":Uuid::from_u128(9),
                "created_at":"2026-01-01T00:00:00.000000Z",
                "injected_at":"2026-01-01T00:00:00.100000Z",
                "timezone":"UTC"
            }),
            json!(run),
            vec![message],
        )
    }

    #[test]
    fn interval_snapshot_requires_source_run_and_bounded_period() {
        let (reminder, run, messages) = fixture();
        validate_snapshot_reminder(&reminder, &run, &messages).unwrap();

        let mut bad = reminder.clone();
        bad["source_turn_id"] = json!(Uuid::from_u128(10));
        assert!(validate_snapshot_reminder(&bad, &run, &messages).is_err());

        let mut bad = reminder.clone();
        bad["interval_sec"] = json!(59);
        assert!(validate_snapshot_reminder(&bad, &run, &messages).is_err());

        let mut bad = reminder.clone();
        bad["interval_sec"] = json!(86_401);
        assert!(validate_snapshot_reminder(&bad, &run, &messages).is_err());

        let mut bad = reminder.clone();
        bad["due_at"] = json!("2026-01-01T00:00:01.000000Z");
        assert!(validate_snapshot_reminder(&bad, &run, &messages).is_err());

        let mut bad = reminder.clone();
        bad["wake_id"] = json!(Uuid::from_u128(11));
        assert!(validate_snapshot_reminder(&bad, &run, &messages).is_err());
    }
}

#[cfg(test)]
mod root_image_schema_tests {
    use super::*;

    #[test]
    fn completed_root_image_execution_fields_are_bound_without_widening_ordinary_results() {
        let (record, history) = crate::root_images::tests::fixture();
        let result = history[6].clone();
        let read = |_: &AssetRef| -> Result<Vec<u8>, RpcError> {
            panic!("inline result field validation must not read assets")
        };
        let cancel = CancellationToken::new();
        assert!(dependencies(std::slice::from_ref(&result), &read, &cancel).is_ok());
        for key in ["run_id", "step_id"] {
            let mut changed = result.clone();
            changed.payload[key] = json!(Uuid::new_v4());
            assert!(dependencies(&[changed], &read, &cancel).is_err());
            let mut missing = result.clone();
            missing.payload.as_object_mut().unwrap().remove(key);
            assert!(dependencies(&[missing], &read, &cancel).is_err());
        }
        let mut ordinary = result;
        let payload = ordinary.payload.as_object_mut().unwrap();
        payload.remove("root_image");
        payload.remove("run_id");
        payload.remove("step_id");
        ordinary.payload["message"]["content"] = json!(
            json!({
                "status":"completed","effect":"read","result":{},"artifacts":[]
            })
            .to_string()
        );
        assert!(dependencies(std::slice::from_ref(&ordinary), &read, &cancel).is_ok());
        ordinary.payload["run_id"] = json!(record.run_id);
        assert!(dependencies(&[ordinary], &read, &cancel).is_err());
    }
}
