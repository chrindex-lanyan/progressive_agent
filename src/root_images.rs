//! Closed provenance for private workspace images. Records do not grant access.
use crate::history_access::SourcePermission;
use crate::journal::JournalEvent;
use crate::storage::AssetRef;
use crate::wire::{CONFLICT, RpcError};
use crate::workspace_roots::RootSource;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

pub(crate) const METHOD: &str = "root.image.read";
pub(crate) const AUDIT_VERSION: u32 = 7;
pub(crate) const MAX_BYTES: u64 = 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RootImageRecord {
    pub(crate) version: u32,
    pub(crate) workspace_id: Uuid,
    pub(crate) session_id: Uuid,
    pub(crate) root: RootSource,
    pub(crate) path: String,
    pub(crate) run_id: Uuid,
    pub(crate) step_id: Uuid,
    pub(crate) call_id: Uuid,
    pub(crate) primary_result_event_id: Uuid,
    pub(crate) source_sha256: String,
    pub(crate) source_bytes: u64,
    pub(crate) normalized_sha256: String,
    pub(crate) normalized_bytes: u64,
    pub(crate) media_type: String,
    pub(crate) width: u32,
    pub(crate) height: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PrivateRootImageRef {
    workspace_id: Uuid,
    session_id: Uuid,
    call_id: Uuid,
    sha256: String,
    bytes: u64,
}

impl PrivateRootImageRef {
    pub(crate) fn workspace_id(&self) -> Uuid {
        self.workspace_id
    }
    pub(crate) fn session_id(&self) -> Uuid {
        self.session_id
    }
    pub(crate) fn call_id(&self) -> Uuid {
        self.call_id
    }
    pub(crate) fn sha256(&self) -> &str {
        &self.sha256
    }
    pub(crate) fn bytes(&self) -> u64 {
        self.bytes
    }
    pub(crate) fn relative_path(&self) -> String {
        format!(
            "root-images/v1/{}/{}/{}.png",
            self.workspace_id, self.session_id, self.call_id
        )
    }
}

#[derive(Clone, Debug)]
pub(crate) struct BoundRootImage {
    record: RootImageRecord,
    reference: PrivateRootImageRef,
    audit_event_id: Uuid,
}
impl BoundRootImage {
    pub(crate) fn record(&self) -> &RootImageRecord {
        &self.record
    }
    pub(crate) fn private_ref(&self) -> &PrivateRootImageRef {
        &self.reference
    }
    pub(crate) fn audit_event_id(&self) -> Uuid {
        self.audit_event_id
    }
}

pub(crate) fn invalid() -> RpcError {
    RpcError::new(CONFLICT, "private root image provenance is invalid")
        .with_data(json!({"code":"root_image_provenance_invalid"}))
}

pub(crate) fn is_digest(text: &str) -> bool {
    text.len() == 64
        && text
            .bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
}

impl RootImageRecord {
    pub(crate) fn validate(&self) -> Result<(), RpcError> {
        let identities = [
            self.workspace_id,
            self.session_id,
            self.run_id,
            self.step_id,
            self.call_id,
            self.primary_result_event_id,
        ];
        if !matches!(self.version, 1 | 2)
            || identities.iter().any(Uuid::is_nil)
            || !self.root.valid_for(self.workspace_id)
            || self.media_type != "image/png"
            || !is_digest(&self.source_sha256)
            || !is_digest(&self.normalized_sha256)
            || !(1..=MAX_BYTES).contains(&self.source_bytes)
            || !(1..=MAX_BYTES).contains(&self.normalized_bytes)
            || !(1..=4096).contains(&self.width)
            || !(1..=4096).contains(&self.height)
            || (crate::images::ImageSource {
                path: self.path.clone(),
            })
            .validate()
            .is_err()
        {
            return Err(invalid());
        }
        Ok(())
    }
    pub(crate) fn private_ref(&self) -> Result<PrivateRootImageRef, RpcError> {
        self.validate()?;
        Ok(PrivateRootImageRef {
            workspace_id: self.workspace_id,
            session_id: self.session_id,
            call_id: self.call_id,
            sha256: self.normalized_sha256.clone(),
            bytes: self.normalized_bytes,
        })
    }
    pub(crate) fn permission(&self) -> SourcePermission {
        if self.version == 2 {
            SourcePermission::primary_image(self.root.clone(), self.session_id)
        } else {
            SourcePermission::root_image(self.root.clone())
        }
    }
    pub(crate) fn result(&self) -> Value {
        json!({"root_image":self})
    }
}

fn event_uuid(value: &Value) -> Result<Uuid, RpcError> {
    let text = value.as_str().ok_or_else(invalid)?;
    let id = Uuid::parse_str(text).map_err(|_| invalid())?;
    if id.is_nil() || id.to_string() != text {
        return Err(invalid());
    }
    Ok(id)
}
fn matching_identity(event: &JournalEvent, record: &RootImageRecord) -> bool {
    event.payload["run_id"] == json!(record.run_id)
        && event.payload["step_id"] == json!(record.step_id)
        && event.payload["call_id"] == json!(record.call_id)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RootImageResult {
    root_image: RootImageRecord,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Outcome {
    status: String,
    effect: String,
    result: RootImageResult,
    artifacts: Vec<Value>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ImageAudit {
    action: String,
    version: u32,
    workspace_id: Uuid,
    consumer_session_id: Uuid,
    source_session_ids: Vec<Uuid>,
    source_permissions: Vec<SourcePermission>,
    #[serde(default)]
    cross_read_authorizations: Option<Value>,
    grant_ids: Vec<Uuid>,
    #[serde(default)]
    write_grant_id: Option<Uuid>,
    run_id: Uuid,
    step_id: Uuid,
    call_id: Uuid,
    method: String,
    result_bytes: u64,
    result_sha256: String,
}

fn audit(value: &Value, workspace: Uuid, session: Uuid) -> Result<ImageAudit, RpcError> {
    let a: ImageAudit = serde_json::from_value(value.clone()).map_err(|_| invalid())?;
    for key in [
        "workspace_id",
        "consumer_session_id",
        "run_id",
        "step_id",
        "call_id",
    ] {
        event_uuid(&value[key])?;
    }
    for id in value["grant_ids"].as_array().ok_or_else(invalid)? {
        event_uuid(id)?;
    }
    if a.source_permissions.len() != 1 {
        return Err(invalid());
    }
    if serde_json::to_value(&a.source_permissions[0]).map_err(|_| invalid())?
        != value["source_permissions"][0]
    {
        return Err(invalid());
    }

    if a.action != crate::history_access::AUDIT_ACTION
        || a.version != AUDIT_VERSION
        || a.method != METHOD
        || a.workspace_id != workspace
        || a.consumer_session_id != session
        || a.run_id.is_nil()
        || a.step_id.is_nil()
        || a.call_id.is_nil()
        || !a.source_session_ids.is_empty()
        || a.cross_read_authorizations.is_some()
        || a.write_grant_id.is_some()
        || a.grant_ids.len() != 1
        || a.grant_ids[0].is_nil()
        || a.source_permissions.len() != 1
        || !a.source_permissions[0].is_root_image()
        || !a.source_permissions[0].valid_for(workspace, session)
        || a.result_bytes == 0
        || a.result_bytes > 65536
        || !is_digest(&a.result_sha256)
    {
        return Err(invalid());
    }
    Ok(a)
}

pub(crate) fn has_root_image_evidence(event: &JournalEvent) -> bool {
    let p = &event.payload;
    p.get("root_image").is_some()
        || p.get("root_image_projection").is_some()
        || p["method"] == METHOD
        || p["plan"]["name"] == METHOD
        || p["source_permissions"]
            .as_array()
            .is_some_and(|rows| rows.iter().any(|row| row["access"] == "image_read"))
        || p["call_slots"]
            .as_array()
            .is_some_and(|rows| rows.iter().any(|row| row["name"] == METHOD))
        || (event.kind == "tool.result"
            && p["message"]["content"]
                .as_str()
                .and_then(|text| serde_json::from_str::<Value>(text).ok())
                .is_some_and(|outcome| outcome["result"].get("root_image").is_some()))
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ImageArguments {
    root_id: Option<Uuid>,
    path: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProjectionDescriptor {
    version: u32,
    result_event_ids: Vec<Uuid>,
    request_bytes: u64,
}

fn frozen_root_image_definitions(primary: bool) -> Vec<Value> {
    vec![
        json!({"type":"function","function":{"name":"root_image_read",
        "description":if primary { "Inspect one PNG/JPEG image from this workspace. Relative path only. Saves a private normalized copy for this same main session. Use a smaller image or a new session when context is full." }
            else { "Inspect one PNG/JPEG image from an explicitly image-enabled attached root. Relative path only. Saves a private normalized copy for this same main session. Use a smaller image or a new session when context is full." },
        "parameters":{"type":"object","additionalProperties":false,"required":if primary { json!(["path"]) } else { json!(["root_id","path"]) },
            "properties":{"root_id":{"type":"string","format":"uuid"},"path":{"type":"string"}}}}}),
    ]
}

fn frozen_root_image_exposed(
    read: &dyn Fn(&AssetRef) -> Result<Vec<u8>, RpcError>,
    snapshot: &JournalEvent,
) -> Result<Option<bool>, RpcError> {
    if snapshot.payload["tool_name_mapping"]["root_image_read"] != METHOD {
        return Ok(None);
    }
    let reference: AssetRef =
        serde_json::from_value(snapshot.payload["tools_asset"].clone()).map_err(|_| invalid())?;
    let tools: Vec<Value> =
        serde_json::from_slice(&crate::projection::verified_asset(read, &reference)?)
            .map_err(|_| invalid())?;
    let mut matching = tools
        .iter()
        .filter(|tool| tool["function"]["name"] == "root_image_read");
    let Some(tool) = matching.next() else {
        return Ok(None);
    };
    if matching.next().is_some() {
        return Ok(None);
    }
    use crate::runtime::tool_description::Version::{Legacy, RequiredV1};
    let marker = crate::runtime::tool_description::Version::from_marker(&snapshot.payload)?;
    let versions = marker
        .as_ref()
        .map_or(&[Legacy, RequiredV1][..], std::slice::from_ref);
    for primary in [false, true] {
        for &version in versions {
            if crate::runtime::wire_definitions_with_version(
                frozen_root_image_definitions(primary),
                version,
            )
            .last()
                == Some(tool)
            {
                return Ok(Some(primary));
            }
        }
    }
    Ok(None)
}

pub(crate) fn verify_root_image_bindings(
    workspace: Uuid,
    session: Uuid,
    history: &[JournalEvent],
    read: &dyn Fn(&crate::storage::AssetRef) -> Result<Vec<u8>, RpcError>,
) -> Result<BTreeMap<Uuid, BoundRootImage>, RpcError> {
    verify_root_image_bindings_controlled(workspace, session, history, read, &|| Ok(()))
}

pub(crate) fn verify_root_image_bindings_controlled(
    workspace: Uuid,
    session: Uuid,
    history: &[JournalEvent],
    read: &dyn Fn(&crate::storage::AssetRef) -> Result<Vec<u8>, RpcError>,
    check: &dyn Fn() -> Result<(), RpcError>,
) -> Result<BTreeMap<Uuid, BoundRootImage>, RpcError> {
    if workspace.is_nil() || session.is_nil() {
        return Err(invalid());
    }
    let mut has_private_evidence = false;
    for event in history {
        check()?;
        has_private_evidence |= has_root_image_evidence(event);
    }
    if !has_private_evidence {
        return Ok(BTreeMap::new());
    }
    crate::bundle::validate_root_image_manifests(history, read, check)?;
    let mut events = BTreeMap::new();
    let mut audits = BTreeMap::new();
    let mut results = BTreeMap::new();
    let mut all_results: BTreeMap<Uuid, Vec<&JournalEvent>> = BTreeMap::new();
    let mut calls = BTreeSet::new();
    let mut responses = BTreeMap::new();
    let mut intents = BTreeMap::new();
    let mut starts = BTreeMap::new();
    let mut prior = 0u64;
    for event in history {
        check()?;
        let seq = event.seq.parse::<u64>().map_err(|_| invalid())?;
        if event.session_id != session
            || event.event_id.is_nil()
            || seq != prior + 1
            || events.insert(event.event_id, event).is_some()
        {
            return Err(invalid());
        }
        prior = seq;
        if event.kind == "model.response"
            && let Some(slots) = event.payload["call_slots"].as_array()
        {
            for slot in slots {
                if slot["name"] == METHOD {
                    let call = event_uuid(&slot["call_id"])?;
                    if responses.insert(call, event).is_some() {
                        return Err(invalid());
                    }
                }
            }
        }
        if event.kind == "tool.intent" && event.payload["plan"]["name"] == METHOD {
            let call = event_uuid(&event.payload["call_id"])?;
            if intents.insert(call, event).is_some() {
                return Err(invalid());
            }
        }
        if event.kind == "tool.started" {
            let call = event_uuid(&event.payload["call_id"])?;
            if starts.insert(call, event).is_some() {
                return Err(invalid());
            }
        }
        let image_permission = event.payload["source_permissions"]
            .as_array()
            .is_some_and(|rows| rows.iter().any(|row| row["access"] == "image_read"));
        if event.kind == "audit.note" && (image_permission || event.payload["method"] == METHOD) {
            let a = audit(&event.payload, workspace, session)?;
            if audits.insert(a.call_id, (event, a)).is_some() {
                return Err(invalid());
            }
        } else if image_permission {
            return Err(invalid());
        }
        if event.kind == "tool.result" {
            let call = event_uuid(&event.payload["call_id"])?;
            all_results.entry(call).or_default().push(event);
        }
        if let Some(value) = event.payload.get("root_image") {
            if event.kind != "tool.result" {
                return Err(invalid());
            }
            let record: RootImageRecord =
                serde_json::from_value(value.clone()).map_err(|_| invalid())?;
            record.validate()?;
            if serde_json::to_value(&record).map_err(|_| invalid())? != *value
                || record.workspace_id != workspace
                || record.session_id != session
                || record.primary_result_event_id != event.event_id
                || event.payload["primary_result_event_id"] != json!(event.event_id)
                || event.payload["call_id"] != json!(record.call_id)
                || !calls.insert(record.call_id)
            {
                return Err(invalid());
            }
            results.insert(record.call_id, (event, record));
        }
        // Even without the sidecar, a public inline RootImage result must not
        // be silently treated as an ordinary text result.
        if event.kind == "tool.result"
            && let Some(content) = event.payload["message"]["content"].as_str()
            && let Ok(value) = serde_json::from_str::<Value>(content)
            && value["result"].get("root_image").is_some()
            && event.payload.get("root_image").is_none()
        {
            return Err(invalid());
        }
    }
    // Completed rooted primaries cannot hide behind ordinary assets or missing sidecars.
    for call in responses.keys().chain(intents.keys()).chain(audits.keys()) {
        check()?;
        if let Some(rows) = all_results.get(call) {
            if rows.len() != 1 {
                return Err(invalid());
            }
            if rows[0].payload["status"] == "completed" && !results.contains_key(call) {
                return Err(invalid());
            }
        }
    }
    let mut bound = BTreeMap::new();
    for (call, (result, record)) in results {
        check()?;
        let (audit_event, a) = audits.get(&call).ok_or_else(invalid)?;
        let outcome: Outcome = serde_json::from_str(
            result.payload["message"]["content"]
                .as_str()
                .ok_or_else(invalid)?,
        )
        .map_err(|_| invalid())?;
        if outcome.status != "completed"
            || outcome.effect != "read"
            || !outcome.artifacts.is_empty()
            || outcome.result.root_image != record
            || result.payload["status"] != "completed"
            || result.payload["effect"] != "read"
            || result.payload.get("message_asset").is_some()
            || a.run_id != record.run_id
            || a.step_id != record.step_id
            || a.source_permissions[0] != record.permission()
            || (record.version == 2 && a.grant_ids[0] != record.root.root_id)
            || audit_event.seq.parse::<u64>().map_err(|_| invalid())?
                >= result.seq.parse::<u64>().map_err(|_| invalid())?
        {
            return Err(invalid());
        }
        let encoded = serde_json::to_vec(&record.result()).map_err(|_| invalid())?;
        if a.result_bytes != encoded.len() as u64
            || a.result_sha256 != crate::compaction::digest(&encoded)
        {
            return Err(invalid());
        }
        let response = *responses.get(&call).ok_or_else(invalid)?;
        let intent = *intents.get(&call).ok_or_else(invalid)?;
        let started = *starts.get(&call).ok_or_else(invalid)?;
        let snapshot_id = event_uuid(&response.payload["snapshot_event_id"])?;
        let snapshot = events.get(&snapshot_id).ok_or_else(invalid)?;
        let slots = response.payload["call_slots"]
            .as_array()
            .ok_or_else(invalid)?;
        if slots.len() != 1 {
            return Err(invalid());
        }
        let slot = &slots[0];
        let raw = slot["raw_arguments"].as_str().ok_or_else(invalid)?;
        let business = crate::runtime::tool_description::business_arguments(raw);
        let typed: ImageArguments = serde_json::from_str(&business).map_err(|_| invalid())?;
        if typed.path != record.path
            || typed.root_id != (record.version == 1).then_some(record.root.root_id)
        {
            return Err(invalid());
        }
        let arguments: Value = serde_json::from_str(&business).map_err(|_| invalid())?;
        let expected = if record.version == 2 {
            if frozen_root_image_exposed(read, snapshot).map_err(|_| invalid())? != Some(true) {
                return Err(invalid());
            }
            json!({"path":record.path})
        } else {
            json!({"root_id":record.root.root_id,"path":record.path})
        };
        if arguments != expected
            || slot["index"] != 0
            || !slot["provider_tool_id"]
                .as_str()
                .is_some_and(|id| !id.is_empty() && id.len() <= 1024)
            || slot["name"] != METHOD
            || slot["provider_tool_name"] != "root_image_read"
            || slot["primary_result_event_id"] != json!(record.primary_result_event_id)
            || snapshot.kind != "request.snapshot"
            || snapshot.payload["purpose"] != "main"
            || snapshot.payload["tool_name_mapping"]["root_image_read"] != METHOD
            || snapshot.payload["run_id"] != json!(record.run_id)
            || snapshot.payload["step_id"] != json!(record.step_id)
            || response.payload["purpose"] != "main"
            || response.payload["run_id"] != json!(record.run_id)
            || response.payload["step_id"] != json!(record.step_id)
            || !matching_identity(result, &record)
            || result.payload["tool_layer_failure"] != false
            || result.payload["format_error"] != false
            || !matching_identity(intent, &record)
            || !matching_identity(started, &record)
            || intent.payload["plan"]["call_id"] != json!(record.call_id)
            || intent.payload["plan"]["risk"] != "allow"
            || intent.payload["plan"]["name"] != METHOD
            || intent.payload["plan"]["arguments"] != arguments
            || intent.payload["plan_hash"] != started.payload["plan_hash"]
            || intent.payload["plan"]["plan_hash"] != intent.payload["plan_hash"]
            || !intent.payload["plan_hash"].as_str().is_some_and(is_digest)
            || result.payload["provider_tool_id"] != slot["provider_tool_id"]
            || result.payload["message"]["tool_call_id"] != slot["provider_tool_id"]
            || result.payload["message"]["role"] != "tool"
        {
            return Err(invalid());
        }
        let order = [snapshot, response, intent, started, *audit_event, result];
        if order
            .windows(2)
            .any(|pair| pair[0].seq.parse::<u64>().unwrap() >= pair[1].seq.parse::<u64>().unwrap())
        {
            return Err(invalid());
        }
        bound.insert(
            audit_event.event_id,
            BoundRootImage {
                reference: record.private_ref()?,
                record,
                audit_event_id: audit_event.event_id,
            },
        );
    }
    let completed: BTreeMap<Uuid, u64> = bound
        .values()
        .map(|image| {
            let id = image.record().primary_result_event_id;
            (id, events[&id].seq.parse().expect("validated sequence"))
        })
        .collect();
    for event in history {
        check()?;
        let Some(value) = event.payload.get("root_image_projection") else {
            continue;
        };
        let marker: ProjectionDescriptor =
            serde_json::from_value(value.clone()).map_err(|_| invalid())?;
        let selected: BTreeSet<Uuid> = marker.result_event_ids.iter().copied().collect();
        let seq = event.seq.parse::<u64>().map_err(|_| invalid())?;
        if event.kind != "request.snapshot"
            || event.payload["purpose"] != "main"
            || marker.version != 1
            || marker.request_bytes == 0
            || selected.is_empty()
            || selected.len() != marker.result_event_ids.len()
            || marker
                .result_event_ids
                .iter()
                .any(|id| id.is_nil() || completed.get(id).is_none_or(|prior| *prior >= seq))
            || event.payload.get("request_body_asset").is_some()
            || !event.payload["request_sha256"]
                .as_str()
                .is_some_and(is_digest)
            || serde_json::to_value(&marker.result_event_ids).map_err(|_| invalid())?
                != value["result_event_ids"]
        {
            return Err(invalid());
        }
    }
    check()?;
    Ok(bound)
}

pub(crate) fn validate_normalized_png(
    record: &RootImageRecord,
    bytes: &[u8],
) -> Result<(), RpcError> {
    record.validate()?;
    if bytes.len() as u64 != record.normalized_bytes
        || crate::compaction::digest(bytes) != record.normalized_sha256
        || !bytes.starts_with(b"\x89PNG\r\n\x1a\n")
    {
        return Err(invalid());
    }
    let mut offset = 8usize;
    let mut header = false;
    let mut pixels = false;
    let mut ended = false;
    while offset < bytes.len() {
        let head = bytes.get(offset..offset + 8).ok_or_else(invalid)?;
        let size = u32::from_be_bytes(head[..4].try_into().map_err(|_| invalid())?) as usize;
        let end = offset
            .checked_add(12)
            .and_then(|n| n.checked_add(size))
            .filter(|end| *end <= bytes.len())
            .ok_or_else(invalid)?;
        let kind = &head[4..8];
        match kind {
            b"IHDR" if !header && !pixels && offset == 8 && size == 13 => {
                let data = &bytes[offset + 8..offset + 21];
                let width = u32::from_be_bytes(data[..4].try_into().map_err(|_| invalid())?);
                let height = u32::from_be_bytes(data[4..8].try_into().map_err(|_| invalid())?);
                if width != record.width
                    || height != record.height
                    || data[8] != 8
                    || !matches!(data[9], 2 | 6)
                    || data[10..] != [0, 0, 0]
                {
                    return Err(invalid());
                }
                header = true;
            }
            b"IDAT" if header && !ended => pixels = true,
            b"IEND" if pixels && size == 0 && end == bytes.len() => ended = true,
            _ => return Err(invalid()),
        }
        offset = end;
    }
    if !ended {
        return Err(invalid());
    }
    let decoded = crate::images::inspect(bytes).map_err(|_| invalid())?;
    if decoded.media_type != "image/png"
        || decoded.width != record.width
        || decoded.height != record.height
    {
        return Err(invalid());
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use sha2::{Digest, Sha256};

    fn tool_assets() -> Vec<Vec<u8>> {
        ["root_image_read", METHOD]
            .iter()
            .map(|name| {
                serde_json::to_vec(&json!([{"type":"function","function":{"name":name}}])).unwrap()
            })
            .collect()
    }
    pub(crate) fn read_test_asset(
        reference: &crate::storage::AssetRef,
    ) -> Result<Vec<u8>, RpcError> {
        tool_assets()
            .into_iter()
            .find(|bytes| {
                crate::compaction::digest(bytes) == reference.sha256
                    && bytes.len() as u64 == reference.bytes
            })
            .ok_or_else(invalid)
    }
    pub(crate) fn fixture() -> (RootImageRecord, Vec<JournalEvent>) {
        let workspace = Uuid::new_v4();
        let session = Uuid::new_v4();
        let root_path = "/allowed/images".to_owned();
        let mut hash = Sha256::new();
        hash.update(b"progressive-agent/workspace-root/v1\0");
        hash.update(workspace.as_bytes());
        hash.update(root_path.as_bytes());
        let root_id = Uuid::from_bytes(hash.finalize()[..16].try_into().unwrap());
        let record = RootImageRecord {
            version: 1,
            workspace_id: workspace,
            session_id: session,
            root: RootSource { root_id, root_path },
            path: "photo.jpg".into(),
            run_id: Uuid::new_v4(),
            step_id: Uuid::new_v4(),
            call_id: Uuid::new_v4(),
            primary_result_event_id: Uuid::new_v4(),
            source_sha256: "1".repeat(64),
            source_bytes: 12,
            normalized_sha256: "2".repeat(64),
            normalized_bytes: 64,
            media_type: "image/png".into(),
            width: 4,
            height: 3,
        };
        let provider = "image-call";
        let args = json!({"root_id":root_id,"path":"photo.jpg"});
        let plan_hash = "3".repeat(64);
        let snapshot = Uuid::new_v4();
        let assets = tool_assets();
        let refs: Vec<Value> = assets
            .iter()
            .map(|bytes| json!({"sha256":crate::compaction::digest(bytes),"bytes":bytes.len()}))
            .collect();
        let result = record.result();
        let encoded = serde_json::to_vec(&result).unwrap();
        let payloads = vec![
            ("session.created", Uuid::new_v4(), json!({})),
            (
                "request.snapshot",
                snapshot,
                json!({"purpose":"main","run_id":record.run_id,"step_id":record.step_id,"tool_name_mapping":{"root_image_read":METHOD},"tools_asset":refs[0],"tool_registry_asset":refs[1]}),
            ),
            (
                "model.response",
                Uuid::new_v4(),
                json!({"purpose":"main","run_id":record.run_id,"step_id":record.step_id,"snapshot_event_id":snapshot,
                "message":{"role":"assistant","content":null,"tool_calls":[{"id":provider,"type":"function","function":{"name":"root_image_read","arguments":args.to_string()}}]},
                "call_slots":[{"index":0,"call_id":record.call_id,"primary_result_event_id":record.primary_result_event_id,"provider_tool_id":provider,"name":METHOD,"provider_tool_name":"root_image_read","raw_arguments":args.to_string()}]}),
            ),
            (
                "tool.intent",
                Uuid::new_v4(),
                json!({"run_id":record.run_id,"step_id":record.step_id,"call_id":record.call_id,"plan_hash":plan_hash,
                "plan":{"call_id":record.call_id,"risk":"allow","name":METHOD,"arguments":args,"plan_hash":plan_hash}}),
            ),
            (
                "tool.started",
                Uuid::new_v4(),
                json!({"run_id":record.run_id,"step_id":record.step_id,"call_id":record.call_id,"plan_hash":plan_hash}),
            ),
            (
                "audit.note",
                Uuid::new_v4(),
                json!({"action":crate::history_access::AUDIT_ACTION,"version":7,"workspace_id":workspace,"consumer_session_id":session,
                "source_session_ids":[],"source_permissions":[{"root":record.root,"access":"image_read"}],"grant_ids":[Uuid::new_v4()],
                "run_id":record.run_id,"step_id":record.step_id,"call_id":record.call_id,"method":METHOD,
                "result_bytes":encoded.len(),"result_sha256":crate::compaction::digest(&encoded)}),
            ),
            (
                "tool.result",
                record.primary_result_event_id,
                json!({"call_id":record.call_id,"primary_result_event_id":record.primary_result_event_id,"provider_tool_id":provider,
                "run_id":record.run_id,"step_id":record.step_id,"tool_layer_failure":false,"format_error":false,
                "status":"completed","effect":"read","root_image":record,"message":{"role":"tool","tool_call_id":provider,
                    "content":json!({"status":"completed","effect":"read","result":result,"artifacts":[]}).to_string()}}),
            ),
        ];
        let events = payloads
            .into_iter()
            .enumerate()
            .map(|(index, (kind, id, payload))| JournalEvent {
                schema_version: 2,
                event_id: id,
                session_id: session,
                seq: (index + 1).to_string(),
                kind: kind.into(),
                created_at: "2026-11-11T00:00:00Z".into(),
                payload,
                checksum: None,
            })
            .collect();
        (record, events)
    }

    #[test]
    fn private_image_binding_requires_exact_completed_primary_and_unique_audit() {
        let (record, events) = fixture();
        let bindings = verify_root_image_bindings(
            record.workspace_id,
            record.session_id,
            &events,
            &read_test_asset,
        )
        .unwrap();
        let bound = bindings.values().next().unwrap();
        assert_eq!(bound.record(), &record);
        assert_eq!(
            bound.private_ref().relative_path(),
            format!(
                "root-images/v1/{}/{}/{}.png",
                record.workspace_id, record.session_id, record.call_id
            )
        );
        assert_eq!(bound.audit_event_id(), events[5].event_id);
        let mut invalid_cases = vec![];
        for key in ["run_id", "step_id"] {
            let mut missing = events.clone();
            missing[6].payload.as_object_mut().unwrap().remove(key);
            invalid_cases.push(missing);
            let mut changed = events.clone();
            changed[6].payload[key] = json!(Uuid::new_v4());
            invalid_cases.push(changed);
        }
        for key in ["tool_layer_failure", "format_error"] {
            let mut changed = events.clone();
            changed[6].payload[key] = json!(true);
            invalid_cases.push(changed);
        }
        let mut changed = events.clone();
        changed[5].payload["result_sha256"] = json!("4".repeat(64));
        invalid_cases.push(changed);
        let mut changed = events.clone();
        changed[5].payload["source_permissions"][0]["access"] = json!("document_read");
        invalid_cases.push(changed);
        let mut changed = events.clone();
        changed[6].payload["root_image"]["session_id"] = json!(Uuid::new_v4());
        invalid_cases.push(changed);
        let mut changed = events.clone();
        changed[6]
            .payload
            .as_object_mut()
            .unwrap()
            .remove("root_image");
        invalid_cases.push(changed);
        let mut changed = events.clone();
        changed[2].payload["call_slots"]
            .as_array_mut()
            .unwrap()
            .push(json!({"call_id":Uuid::new_v4(),"name":"help"}));
        invalid_cases.push(changed);
        let mut changed = events.clone();
        changed[5].payload["method"] = json!("root.document.inspect");
        invalid_cases.push(changed);
        let mut changed = events.clone();
        let mut audit = changed[5].clone();
        audit.event_id = Uuid::new_v4();
        changed.insert(6, audit);
        for (i, e) in changed.iter_mut().enumerate() {
            e.seq = (i + 1).to_string();
        }
        invalid_cases.push(changed);
        for history in invalid_cases {
            assert!(
                verify_root_image_bindings(
                    record.workspace_id,
                    record.session_id,
                    &history,
                    &read_test_asset
                )
                .is_err()
            );
        }
    }

    #[test]
    fn private_image_orphan_is_not_a_permission_and_cancellation_covers_scans() {
        let (record, mut history) = fixture();
        history.pop();
        assert!(
            verify_root_image_bindings(
                record.workspace_id,
                record.session_id,
                &history,
                &read_test_asset
            )
            .unwrap()
            .is_empty()
        );
        history[5].payload["grant_ids"] = json!([]);
        assert!(
            verify_root_image_bindings(
                record.workspace_id,
                record.session_id,
                &history,
                &read_test_asset
            )
            .is_err()
        );
        let (record, history) = fixture();
        let error = verify_root_image_bindings_controlled(
            record.workspace_id,
            record.session_id,
            &history,
            &read_test_asset,
            &|| Err(RpcError::new(CONFLICT, "cancelled proof")),
        )
        .unwrap_err();
        assert_eq!(error.message, "cancelled proof");
    }
    #[test]
    fn private_png_requires_normalized_structure_and_decodable_exact_bytes() {
        let (mut record, _) = fixture();
        let mut png = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut png, 1, 1);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            let mut writer = encoder.write_header().unwrap();
            writer.write_image_data(&[20, 40, 60, 255]).unwrap();
            writer.finish().unwrap();
        }
        record.width = 1;
        record.height = 1;
        let bind = |record: &mut RootImageRecord, bytes: &[u8]| {
            record.normalized_bytes = bytes.len() as u64;
            record.normalized_sha256 = crate::compaction::digest(bytes);
        };
        bind(&mut record, &png);
        validate_normalized_png(&record, &png).unwrap();
        let mut metadata = png.clone();
        // A text chunk is forbidden even with otherwise valid image content.
        metadata.splice(33..33, [0, 0, 0, 0, b't', b'E', b'X', b't', 0, 0, 0, 0]);
        let mut trailing = png.clone();
        trailing.push(0);
        let mut sixteen = png.clone();
        sixteen[24] = 16;
        let mut animated = png.clone();
        animated.splice(33..33, [0, 0, 0, 0, b'a', b'c', b'T', b'L', 0, 0, 0, 0]);
        let mut truncated = png.clone();
        truncated.pop();
        for invalid in [metadata, trailing, sixteen, animated, truncated] {
            bind(&mut record, &invalid);
            assert!(validate_normalized_png(&record, &invalid).is_err());
        }
        bind(&mut record, &png);
        record.width = 2;
        assert!(validate_normalized_png(&record, &png).is_err());
    }

    #[test]
    fn completed_root_image_cannot_hide_or_duplicate_its_primary_result() {
        let (record, history) = fixture();
        let mut hidden = history.clone();
        hidden[6]
            .payload
            .as_object_mut()
            .unwrap()
            .remove("root_image");
        hidden[6].payload.as_object_mut().unwrap().remove("message");
        hidden[6].payload["message_asset"] = json!({"sha256":"a".repeat(64),"bytes":100});
        assert!(
            verify_root_image_bindings(
                record.workspace_id,
                record.session_id,
                &hidden,
                &read_test_asset
            )
            .is_err()
        );
        let mut duplicate = history;
        let mut extra = duplicate[6].clone();
        extra.event_id = Uuid::new_v4();
        extra.seq = "8".into();
        extra.payload.as_object_mut().unwrap().remove("root_image");
        duplicate.push(extra);
        assert!(
            verify_root_image_bindings(
                record.workspace_id,
                record.session_id,
                &duplicate,
                &read_test_asset
            )
            .is_err()
        );
    }
    #[test]
    fn private_image_manifest_rejects_actual_message_and_frozen_tool_forgery() {
        let (record, history) = fixture();
        let mut mismatched = history.clone();
        mismatched[2].payload["message"]["tool_calls"][0]["function"]["name"] = json!("help");
        assert!(
            verify_root_image_bindings(
                record.workspace_id,
                record.session_id,
                &mismatched,
                &read_test_asset
            )
            .is_err()
        );
        let mut duplicate_args = history.clone();
        let duplicate = format!(
            "{{\"root_id\":\"{}\",\"path\":\"{}\",\"path\":\"{}\"}}",
            record.root.root_id, record.path, record.path
        );
        duplicate_args[2].payload["call_slots"][0]["raw_arguments"] = json!(duplicate);
        duplicate_args[2].payload["message"]["tool_calls"][0]["function"]["arguments"] =
            json!(duplicate);
        assert!(
            verify_root_image_bindings(
                record.workspace_id,
                record.session_id,
                &duplicate_args,
                &read_test_asset
            )
            .is_err()
        );
        let mut asset_message = history.clone();
        let message = serde_json::to_vec(&mismatched[2].payload["message"]).unwrap();
        let reference = crate::storage::AssetRef {
            sha256: crate::compaction::digest(&message),
            bytes: message.len() as u64,
        };
        asset_message[2]
            .payload
            .as_object_mut()
            .unwrap()
            .remove("message");
        asset_message[2].payload["message_asset"] = json!(reference);
        let read = |r: &crate::storage::AssetRef| {
            if r == &reference {
                Ok(message.clone())
            } else {
                read_test_asset(r)
            }
        };
        assert!(
            verify_root_image_bindings(
                record.workspace_id,
                record.session_id,
                &asset_message,
                &read
            )
            .is_err()
        );
        let empty = serde_json::to_vec(&Vec::<Value>::new()).unwrap();
        let empty_ref = crate::storage::AssetRef {
            sha256: crate::compaction::digest(&empty),
            bytes: empty.len() as u64,
        };
        let mut hidden_tool = history.clone();
        hidden_tool[1].payload["tools_asset"] = json!(empty_ref);
        let read = |r: &crate::storage::AssetRef| {
            if r == &empty_ref {
                Ok(empty.clone())
            } else {
                read_test_asset(r)
            }
        };
        assert!(
            verify_root_image_bindings(record.workspace_id, record.session_id, &hidden_tool, &read)
                .is_err()
        );
        // Existing sessions without any rooted image evidence incur no new asset reads.
        let ordinary = vec![history[0].clone()];
        assert!(
            verify_root_image_bindings(
                record.workspace_id,
                record.session_id,
                &ordinary,
                &|_| panic!("ordinary history must not read assets")
            )
            .unwrap()
            .is_empty()
        );
    }
    #[test]
    fn private_projection_descriptor_never_makes_missing_results_authoritative() {
        let (record, mut history) = fixture();
        let mut snapshot = history[1].clone();
        snapshot.event_id = Uuid::new_v4();
        snapshot.seq = "8".into();
        snapshot.payload["root_image_projection"] = json!({"version":1,
            "result_event_ids":[record.primary_result_event_id],"request_bytes":9});
        snapshot.payload["request_sha256"] = json!("a".repeat(64));
        history.push(snapshot);
        assert!(
            verify_root_image_bindings(
                record.workspace_id,
                record.session_id,
                &history,
                &read_test_asset
            )
            .is_ok()
        );
        let last = history.len() - 1;
        history[last].payload["root_image_projection"]["result_event_ids"] =
            json!([Uuid::new_v4()]);
        assert!(
            verify_root_image_bindings(
                record.workspace_id,
                record.session_id,
                &history,
                &read_test_asset
            )
            .is_err()
        );
        history[last].payload["root_image_projection"]["result_event_ids"] = json!([
            record.primary_result_event_id,
            record.primary_result_event_id
        ]);
        assert!(
            verify_root_image_bindings(
                record.workspace_id,
                record.session_id,
                &history,
                &read_test_asset
            )
            .is_err()
        );
    }
    #[test]
    fn denied_unexposed_root_image_call_remains_replayable_without_sealing_a_result() {
        let (record, history) = fixture();
        // A protected old prefix never advertised RootImage, but a model can
        // still guess the new wire name and receive a normal policy denial.
        let mut denied: Vec<_> = history
            .into_iter()
            .enumerate()
            .filter(|(index, _)| !matches!(*index, 3..=5))
            .map(|(_, event)| event)
            .collect();
        for (index, event) in denied.iter_mut().enumerate() {
            event.seq = (index + 1).to_string();
        }
        denied[1].payload["tool_name_mapping"] = json!({});
        let empty = b"[]";
        let absent_tools = crate::storage::AssetRef {
            sha256: crate::compaction::digest(empty),
            bytes: empty.len() as u64,
        };
        denied[1].payload["tools_asset"] = json!(absent_tools);
        denied[1].payload["tool_registry_asset"] = json!(absent_tools);
        let result = denied.last_mut().unwrap();
        result.payload.as_object_mut().unwrap().remove("root_image");
        result.payload["status"] = json!("denied");
        result.payload["effect"] = json!("none");
        result.payload["message"]["content"]=json!(json!({
            "status":"denied","effect":"none","result":{"code":"root_image_not_available","format_error":false},
            "artifacts":[]
        }).to_string());
        let bound =
            verify_root_image_bindings(record.workspace_id, record.session_id, &denied, &|_| {
                panic!("a denied unexposed call must not require private tool exposure")
            })
            .unwrap();
        assert!(bound.is_empty());
        // The same missing sidecar can never be relabelled as completed.
        denied.last_mut().unwrap().payload["status"] = json!("completed");
        assert!(
            verify_root_image_bindings(
                record.workspace_id,
                record.session_id,
                &denied,
                &|_| panic!("completed missing sidecar fails closed without loading tools")
            )
            .is_err()
        );
    }
}
