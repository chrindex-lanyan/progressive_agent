//! Closed SSH result validation and completed-result-only dependency recovery.
use crate::{
    history_access::{AUDIT_ACTION, AccessAudit, SourcePermission},
    journal::JournalEvent,
    remote_ssh::RemoteSshSource,
    storage::AssetRef,
    wire::{CONFLICT, RpcError},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

pub(crate) fn invalid() -> RpcError {
    RpcError::new(CONFLICT, "SSH provenance invalid")
}
fn path(s: &str) -> bool {
    s.starts_with('/')
        && s.len() <= 4096
        && !s.chars().any(char::is_control)
        && !s.contains('\\')
        && (s == "/"
            || s.split('/')
                .skip(1)
                .all(|p| !p.is_empty() && p != "." && p != ".."))
}
fn time(s: &str) -> bool {
    s.len() <= 64 && chrono::DateTime::parse_from_rfc3339(s).is_ok()
}
fn digest(s: &str) -> bool {
    crate::remote_ssh::valid_digest(s)
}
fn parse<T: serde::de::DeserializeOwned>(v: &Value) -> Result<T, RpcError> {
    serde_json::from_value(v.clone()).map_err(|_| invalid())
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Attributes {
    #[serde(rename = "type")]
    kind: String,
    size: u64,
    mtime: Option<u32>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadResult {
    source: RemoteSshSource,
    path: String,
    canonical_path_observed: String,
    observed_at: String,
    text: String,
    bytes: u64,
    sha256: String,
    attributes: Attributes,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    name: String,
    #[serde(rename = "type")]
    kind: String,
    size: Option<u64>,
    mtime: Option<u32>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListResult {
    source: RemoteSshSource,
    path: String,
    canonical_path_observed: String,
    observed_at: String,
    entries: Vec<Entry>,
    truncated: bool,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Sources {
    sources: Vec<RemoteSshSource>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ExecResult {
    source: RemoteSshSource,
    command: String,
    observed_at: String,
    exit_code: i32,
    stdout: String,
    stderr: String,
    stdout_truncated: bool,
    stderr_truncated: bool,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WriteResult {
    source: RemoteSshSource,
    path: String,
    canonical_path_observed: String,
    observed_at: String,
    bytes: u64,
    sha256: String,
    created: bool,
    attributes: Attributes,
}
pub(crate) fn validate_result(
    method: &str,
    value: &Value,
    workspace: Uuid,
) -> Result<BTreeSet<RemoteSshSource>, RpcError> {
    if serde_json::to_vec(value).map_err(|_| invalid())?.len() > 65536 {
        return Err(invalid());
    }
    let sources = match method {
        "ssh.sources" => {
            let result: Sources = parse(value)?;
            if result.sources.is_empty() || result.sources.len() > 8 {
                return Err(invalid());
            }
            if serde_json::to_value(&result.sources).map_err(|_| invalid())? != value["sources"] {
                return Err(invalid());
            }
            let set: BTreeSet<_> = result.sources.iter().cloned().collect();
            if set.len() != result.sources.len() {
                return Err(invalid());
            }
            set
        }
        "ssh.read" => {
            let result: ReadResult = parse(value)?;
            if serde_json::to_value(&result.source).map_err(|_| invalid())? != value["source"]
                || value["attributes"].get("mtime").is_some_and(Value::is_null)
            {
                return Err(invalid());
            }
            if !path(&result.path)
                || !path(&result.canonical_path_observed)
                || !time(&result.observed_at)
                || result.bytes > 65536
                || result.bytes != result.text.len() as u64
                || result.text.contains('\0')
                || !digest(&result.sha256)
                || result.sha256 != crate::compaction::digest(result.text.as_bytes())
                || result.attributes.kind != "file"
                || result.attributes.size != result.bytes
            {
                return Err(invalid());
            }
            let _ = result.attributes.mtime;
            [result.source].into()
        }
        "ssh.exec" => {
            let result: ExecResult = parse(value)?;
            if serde_json::to_value(&result.source).map_err(|_| invalid())? != value["source"]
                || !result.source.execute
                || !time(&result.observed_at)
                || result.command.trim().is_empty()
                || result.command.len() > 16384
                || result.command.contains('\0')
                || result.stdout.len() > 48 * 1024
                || result.stderr.len() > 8 * 1024
            {
                return Err(invalid());
            }
            let _ = (
                result.exit_code,
                result.stdout_truncated,
                result.stderr_truncated,
            );
            [result.source].into()
        }
        "ssh.write" => {
            let result: WriteResult = parse(value)?;
            if serde_json::to_value(&result.source).map_err(|_| invalid())? != value["source"]
                || !result.source.write
                || !result.source.valid_for(workspace)
                || !path(&result.path)
                || !path(&result.canonical_path_observed)
                || !time(&result.observed_at)
                || result.bytes > 65536
                || !digest(&result.sha256)
                || result.attributes.kind != "file"
                || result.attributes.size != result.bytes
                || value["attributes"].get("mtime").is_some_and(Value::is_null)
            {
                return Err(invalid());
            }
            let _ = (result.created, result.attributes.mtime);
            [result.source].into()
        }
        "ssh.list" => {
            let result: ListResult = parse(value)?;
            if serde_json::to_value(&result.source).map_err(|_| invalid())? != value["source"]
                || value["entries"].as_array().is_some_and(|rows| {
                    rows.iter().any(|entry| {
                        entry.get("mtime").is_some_and(Value::is_null)
                            || entry.get("size").is_some_and(Value::is_null)
                    })
                })
            {
                return Err(invalid());
            }
            if !path(&result.path)
                || !path(&result.canonical_path_observed)
                || !time(&result.observed_at)
                || result.entries.len() > 256
            {
                return Err(invalid());
            }
            let mut names = BTreeSet::new();
            for e in result.entries {
                if e.name.is_empty()
                    || e.name.len() > 4096
                    || e.name == "."
                    || e.name == ".."
                    || e.name.contains('/')
                    || e.name.chars().any(char::is_control)
                    || !names.insert(e.name)
                    || !matches!(
                        e.kind.as_str(),
                        "file"
                            | "directory"
                            | "symlink"
                            | "fifo"
                            | "character_device"
                            | "block_device"
                            | "socket"
                    )
                {
                    return Err(invalid());
                }
                let _ = (e.size, e.mtime);
            }
            let _ = result.truncated;
            [result.source].into()
        }
        _ => return Err(invalid()),
    };
    if sources.iter().any(|source| !source.valid_for(workspace)) {
        return Err(invalid());
    }
    Ok(sources)
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Arguments {
    connection_id: String,
    path: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ExecArguments {
    connection_id: String,
    command: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WriteArguments {
    connection_id: String,
    path: String,
    content: String,
    #[serde(default)]
    create_new: bool,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NoArguments {}
#[derive(Clone, Deserialize)]
struct Slot {
    call_id: Uuid,
    primary_result_event_id: Uuid,
    provider_tool_id: String,
    name: String,
    raw_arguments: String,
}
fn slots(
    event: &JournalEvent,
    read: &dyn Fn(&AssetRef) -> Result<Vec<u8>, RpcError>,
) -> Result<Vec<Slot>, RpcError> {
    match (
        event.payload.get("call_slots"),
        event.payload.get("call_slots_asset"),
    ) {
        (Some(value), None) => parse(value),
        (None, Some(reference)) => {
            let reference: AssetRef = parse(reference)?;
            let bytes = crate::projection::verified_asset(read, &reference)?;
            serde_json::from_slice(&bytes).map_err(|_| invalid())
        }
        _ => Err(invalid()),
    }
}
pub(crate) fn has_evidence(event: &JournalEvent) -> bool {
    event.payload["method"]
        .as_str()
        .is_some_and(|m| m.starts_with("ssh."))
        || event.payload["plan"]["name"]
            .as_str()
            .is_some_and(|m| m.starts_with("ssh."))
        || event.payload["source_permissions"]
            .as_array()
            .is_some_and(|rows| rows.iter().any(|r| r.get("ssh").is_some()))
        || event.payload["call_slots"].as_array().is_some_and(|rows| {
            rows.iter()
                .any(|r| r["name"].as_str().is_some_and(|m| m.starts_with("ssh.")))
        })
        || event.payload["message"]["content"]
            .as_str()
            .is_some_and(|content| content.contains("\"configuration_sha256\""))
}

pub(crate) fn verify_audits(
    workspace: Uuid,
    session: Uuid,
    history: &[JournalEvent],
    read: &dyn Fn(&AssetRef) -> Result<Vec<u8>, RpcError>,
    check: &dyn Fn() -> Result<(), RpcError>,
) -> Result<BTreeMap<Uuid, BTreeSet<SourcePermission>>, RpcError> {
    let evidence = history.iter().any(has_evidence);
    if !evidence {
        return Ok(BTreeMap::new());
    }
    let mut calls = BTreeMap::new();
    let mut events = BTreeMap::new();
    let mut audits = BTreeMap::new();
    let mut results: BTreeMap<Uuid, Vec<&JournalEvent>> = BTreeMap::new();
    let mut intents = BTreeMap::new();
    let mut started = BTreeMap::new();
    for event in history {
        check()?;
        if event.session_id != session
            || event.event_id.is_nil()
            || events.insert(event.event_id, event).is_some()
        {
            return Err(invalid());
        }
        match event.kind.as_str() {
            "model.response" => {
                for slot in slots(event, read)? {
                    if matches!(
                        slot.name.as_str(),
                        "ssh.sources" | "ssh.read" | "ssh.list" | "ssh.exec" | "ssh.write"
                    ) && calls.insert(slot.call_id, (event, slot)).is_some()
                    {
                        return Err(invalid());
                    }
                }
            }
            "tool.intent"
                if matches!(
                    event.payload["plan"]["name"].as_str(),
                    Some("ssh.sources" | "ssh.read" | "ssh.list" | "ssh.exec" | "ssh.write")
                ) =>
            {
                let id: Uuid = parse(&event.payload["call_id"])?;
                if intents.insert(id, event).is_some() {
                    return Err(invalid());
                }
            }
            "tool.started" => {
                if let Ok(id) = parse::<Uuid>(&event.payload["call_id"]) {
                    started.entry(id).or_insert_with(Vec::new).push(event);
                }
            }
            "tool.result" => {
                if let Ok(id) = parse::<Uuid>(&event.payload["call_id"]) {
                    results.entry(id).or_default().push(event);
                }
            }
            "audit.note" if event.payload["action"] == AUDIT_ACTION => {
                let remote = event.payload["source_permissions"]
                    .as_array()
                    .is_some_and(|rows| rows.iter().any(|r| r.get("ssh").is_some()));
                if remote
                    || event.payload["method"]
                        .as_str()
                        .is_some_and(|m| m.starts_with("ssh."))
                {
                    let audit: AccessAudit = parse(&event.payload)?;
                    let permissions = audit.source_permissions.as_ref().ok_or_else(invalid)?;
                    if audit.version != 8
                        || audit.workspace_id != workspace
                        || audit.consumer_session_id != session
                        || audit.run_id.is_nil()
                        || audit.step_id.is_nil()
                        || audit.call_id.is_nil()
                        || !audit.source_session_ids.is_empty()
                        || audit.cross_read_authorizations.is_some()
                        || audit.write_grant_id.is_some()
                        || permissions.is_empty()
                        || permissions.len() > 8
                        || permissions.len() != audit.grant_ids.len()
                        || audit.grant_ids.iter().any(Uuid::is_nil)
                        || audit.grant_ids.iter().collect::<BTreeSet<_>>().len()
                            != audit.grant_ids.len()
                        || permissions.iter().any(|p| {
                            p.remote_ssh_source()
                                .is_none_or(|s| !s.valid_for(workspace))
                        })
                        || permissions.iter().collect::<BTreeSet<_>>().len() != permissions.len()
                        || !matches!(
                            audit.method.as_str(),
                            "ssh.sources" | "ssh.read" | "ssh.list" | "ssh.exec" | "ssh.write"
                        )
                        || audit.result_bytes == 0
                        || audit.result_bytes > 65536
                        || !digest(&audit.result_sha256)
                    {
                        return Err(invalid());
                    }
                    if audits.insert(audit.call_id, (event, audit)).is_some() {
                        return Err(invalid());
                    }
                }
            }
            _ => {}
        }
    }
    // A successful remote read may not evade its dependency by renaming its slot.
    // Incomplete audit records remain harmless orphans.
    for (call, rows) in &results {
        for result in rows {
            let completed = result.payload["status"] == "completed"
                && matches!(result.payload["effect"].as_str(), Some("read" | "write"));
            if completed
                && (audits.contains_key(call) || intents.contains_key(call))
                && !calls.contains_key(call)
            {
                return Err(invalid());
            }
            let message = crate::projection::message_from_reader(read, result)?;
            if let Some(content) = message["content"].as_str()
                && let Ok(value) = serde_json::from_str::<Value>(content)
            {
                let data = &value["result"];
                let typed = data["source"].get("configuration_sha256").is_some()
                    || data["sources"].as_array().is_some_and(|sources| {
                        sources
                            .iter()
                            .any(|source| source.get("configuration_sha256").is_some())
                    });
                if typed && (!completed || !calls.contains_key(call)) {
                    return Err(invalid());
                }
            }
        }
    }
    if calls.is_empty() && audits.is_empty() {
        return Ok(BTreeMap::new());
    }
    crate::bundle::validate_remote_ssh_manifests(history, read, check)?;
    let mut bound = BTreeMap::new();
    for (call, (response, slot)) in &calls {
        for result in results.get(call).into_iter().flatten() {
            let message = crate::projection::message_from_reader(read, result)?;
            if let Some(content) = message["content"].as_str()
                && let Ok(value) = serde_json::from_str::<Value>(content)
            {
                let data = &value["result"];
                let claims = data.as_object().is_some_and(|v| {
                    v.contains_key("text") || v.contains_key("entries") || v.contains_key("sources")
                });
                if claims
                    && (result.payload["status"] != "completed"
                        || !matches!(result.payload["effect"].as_str(), Some("read" | "write")))
                {
                    return Err(invalid());
                }
            }
        }
        let completed: Vec<_> = results
            .get(call)
            .into_iter()
            .flatten()
            .filter(|e| {
                e.payload["status"] == "completed"
                    && matches!(e.payload["effect"].as_str(), Some("read" | "write"))
            })
            .collect();
        if completed.is_empty() {
            continue;
        }
        if completed.len() != 1 || results.get(call).is_none_or(|r| r.len() != 1) {
            return Err(invalid());
        }
        let result = completed[0];
        let (audit_event, audit) = audits.get(call).ok_or_else(invalid)?;
        let intent = intents.get(call).ok_or_else(invalid)?;
        let starts = started.get(call).ok_or_else(invalid)?;
        if starts.len() != 1 {
            return Err(invalid());
        }
        let start = starts[0];
        let snapshot_id: Uuid = parse(&response.payload["snapshot_event_id"])?;
        let snapshot = events.get(&snapshot_id).ok_or_else(invalid)?;
        let message = crate::projection::message_from_reader(read, result)?;
        let outcome: Value = serde_json::from_str(message["content"].as_str().ok_or_else(invalid)?)
            .map_err(|_| invalid())?;
        let effect = if matches!(slot.name.as_str(), "ssh.exec" | "ssh.write") {
            "write"
        } else {
            "read"
        };
        if outcome.as_object().is_none_or(|o| {
            o.len() != 4
                || !["status", "effect", "result", "artifacts"]
                    .iter()
                    .all(|k| o.contains_key(*k))
        }) || outcome["status"] != "completed"
            || outcome["effect"] != effect
            || outcome["artifacts"] != json!([])
            || result.payload["effect"] != effect
            || result.payload["tool_layer_failure"] != false
            || result.payload["format_error"] != false
            || result.event_id != slot.primary_result_event_id
            || result.payload["primary_result_event_id"] != json!(result.event_id)
            || result.payload["provider_tool_id"] != slot.provider_tool_id
            || message["role"] != "tool"
            || message["tool_call_id"] != slot.provider_tool_id
            || audit.method != slot.name
            || snapshot.kind != "request.snapshot"
            || snapshot.payload["purpose"] != "main"
            || snapshot.payload["run_id"] != json!(audit.run_id)
            || snapshot.payload["step_id"] != json!(audit.step_id)
            || response.payload["run_id"] != json!(audit.run_id)
            || response.payload["step_id"] != json!(audit.step_id)
            || intent.payload["run_id"] != json!(audit.run_id)
            || intent.payload["step_id"] != json!(audit.step_id)
            || start.payload["run_id"] != json!(audit.run_id)
            || start.payload["step_id"] != json!(audit.step_id)
            || intent.payload["plan"]["name"] != slot.name
            || intent.payload["plan_hash"] != start.payload["plan_hash"]
            || intent.payload["plan_hash"] != intent.payload["plan"]["plan_hash"]
            || !intent.payload["plan_hash"].as_str().is_some_and(digest)
        {
            return Err(invalid());
        }
        let observed = validate_result(&slot.name, &outcome["result"], workspace)?;
        let permissions: BTreeSet<_> = observed
            .iter()
            .cloned()
            .map(SourcePermission::remote_ssh)
            .collect();
        if audit
            .source_permissions
            .as_ref()
            .ok_or_else(invalid)?
            .iter()
            .cloned()
            .collect::<BTreeSet<_>>()
            != permissions
        {
            return Err(invalid());
        }
        let raw = serde_json::to_vec(&outcome["result"]).map_err(|_| invalid())?;
        if audit.result_bytes != raw.len() as u64
            || audit.result_sha256 != crate::compaction::digest(&raw)
        {
            return Err(invalid());
        }
        if slot.name == "ssh.sources" {
            serde_json::from_str::<NoArguments>(
                &crate::runtime::tool_description::business_arguments(&slot.raw_arguments),
            )
            .map_err(|_| invalid())?;
            if intent.payload["plan"]["arguments"] != json!({}) {
                return Err(invalid());
            }
        } else if slot.name == "ssh.write" {
            let args: WriteArguments = serde_json::from_str(
                &crate::runtime::tool_description::business_arguments(&slot.raw_arguments),
            )
            .map_err(|_| invalid())?;
            let source = observed.iter().next().ok_or_else(invalid)?;
            if observed.len() != 1
                || !path(&args.path)
                || args.content.len() > 65536
                || args.content.contains('\0')
                || outcome["result"]["path"] != args.path
                || outcome["result"]["sha256"] != crate::compaction::digest(args.content.as_bytes())
                || outcome["result"]["bytes"] != json!(args.content.len())
                || args.create_new && outcome["result"]["created"] != json!(true)
                || source.connection_id != args.connection_id
                || intent.payload["plan"]["arguments"]
                    != json!({"connection_id":args.connection_id,"path":args.path,"content":args.content,"create_new":args.create_new})
                || intent.payload["plan"]["ssh"]
                    != serde_json::to_value(source).map_err(|_| invalid())?
            {
                return Err(invalid());
            }
        } else if slot.name == "ssh.exec" {
            let args: ExecArguments = serde_json::from_str(
                &crate::runtime::tool_description::business_arguments(&slot.raw_arguments),
            )
            .map_err(|_| invalid())?;
            let source = observed.iter().next().ok_or_else(invalid)?;
            if observed.len() != 1
                || args.command.trim().is_empty()
                || args.command.len() > 16384
                || args.command.contains('\0')
                || outcome["result"]["command"].as_str() != Some(args.command.as_str())
                || source.connection_id != args.connection_id
                || intent.payload["plan"]["arguments"]
                    != json!({"connection_id":args.connection_id,"command":args.command})
                || intent.payload["plan"]["ssh"]
                    != serde_json::to_value(source).map_err(|_| invalid())?
            {
                return Err(invalid());
            }
        } else {
            let args: Arguments = serde_json::from_str(
                &crate::runtime::tool_description::business_arguments(&slot.raw_arguments),
            )
            .map_err(|_| invalid())?;
            if observed.len() != 1
                || !path(&args.path)
                || outcome["result"]["path"] != args.path
                || observed.iter().next().unwrap().connection_id != args.connection_id
                || intent.payload["plan"]["arguments"]
                    != json!({"connection_id":args.connection_id,"path":args.path})
                || intent.payload["plan"]["ssh"]
                    != serde_json::to_value(observed.iter().next().unwrap())
                        .map_err(|_| invalid())?
            {
                return Err(invalid());
            }
        }
        let order = [*snapshot, *response, *intent, start, *audit_event, *result];
        let sequence = order
            .iter()
            .map(|e| e.seq.parse::<u64>().map_err(|_| invalid()))
            .collect::<Result<Vec<_>, _>>()?;
        if sequence.windows(2).any(|w| w[0] >= w[1]) {
            return Err(invalid());
        }
        bound.insert(audit_event.event_id, permissions);
    }
    check()?;
    Ok(bound)
}

// Draft only. Append to remote candidate remote_ssh_records.rs after review.
#[cfg(test)]
mod tests {
    use super::*;
    use base64::{Engine, engine::general_purpose::STANDARD_NO_PAD};

    fn fixture() -> (RemoteSshSource, Vec<JournalEvent>, Vec<Vec<u8>>) {
        // Reuse only the existing generic seven-event identity/ordering fixture.
        let (old, mut history) = crate::root_images::tests::fixture();
        let source = RemoteSshSource {
            workspace_id: old.workspace_id,
            connection_id: "fixture".into(),
            configuration_sha256: "a".repeat(64),
            host: "127.0.0.1".into(),
            port: 22,
            user: "tester".into(),
            host_key_sha256: format!("SHA256:{}", STANDARD_NO_PAD.encode([7u8; 32])),
            scope: crate::remote_ssh::AuthorizationScope::AccountReadonly,
            execute: false,
            write: false,
        };
        let args = json!({"connection_id":"fixture","path":"/fixture.txt"});
        let value = json!({"source":source,"path":"/fixture.txt","canonical_path_observed":"/fixture.txt",
            "observed_at":"2026-11-11T00:00:00Z","text":"hello","bytes":5,
            "sha256":crate::compaction::digest(b"hello"),"attributes":{"type":"file","size":5}});
        let assets: Vec<Vec<u8>> = ["ssh_read", "ssh.read"]
            .iter()
            .map(|name| {
                serde_json::to_vec(&json!([{"type":"function","function":{"name":name}}])).unwrap()
            })
            .collect();
        let reference = |bytes: &Vec<u8>| {
            json!(AssetRef {
                sha256: crate::compaction::digest(bytes),
                bytes: bytes.len() as u64,
            })
        };
        history[1].payload["tools_asset"] = reference(&assets[0]);
        history[1].payload["tool_registry_asset"] = reference(&assets[1]);
        history[1].payload["tool_name_mapping"] = json!({"ssh_read":"ssh.read"});
        let slot = &mut history[2].payload["call_slots"][0];
        slot["name"] = json!("ssh.read");
        slot["provider_tool_name"] = json!("ssh_read");
        slot["raw_arguments"] = json!(args.to_string());
        history[2].payload["message"]["tool_calls"][0]["function"]["name"] = json!("ssh_read");
        history[2].payload["message"]["tool_calls"][0]["function"]["arguments"] =
            json!(args.to_string());
        history[3].payload = json!({"run_id":old.run_id,"step_id":old.step_id,"call_id":old.call_id,
            "plan_hash":"b".repeat(64),"plan":{"name":"ssh.read","call_id":old.call_id,"arguments":args,
            "risk":"ask","risk_reasons":[],"summary":{},"plan_hash":"b".repeat(64),"ssh":source}});
        history[4].payload["plan_hash"] = json!("b".repeat(64));
        history[5].payload["version"] = json!(8);
        history[5].payload["method"] = json!("ssh.read");
        history[5].payload["source_permissions"] =
            json!([SourcePermission::remote_ssh(source.clone())]);
        let bytes = serde_json::to_vec(&value).unwrap();
        history[5].payload["result_bytes"] = json!(bytes.len());
        history[5].payload["result_sha256"] = json!(crate::compaction::digest(&bytes));
        for field in ["root_image", "run_id", "step_id"] {
            history[6].payload.as_object_mut().unwrap().remove(field);
        }
        history[6].payload["message"]["content"] = json!(
            json!({"status":"completed","effect":"read",
            "result":value,"artifacts":[]})
            .to_string()
        );
        (source, history, assets)
    }
    fn verify(
        source: &RemoteSshSource,
        history: &[JournalEvent],
        assets: &[Vec<u8>],
    ) -> Result<BTreeMap<Uuid, BTreeSet<SourcePermission>>, RpcError> {
        verify_audits(
            source.workspace_id,
            history[0].session_id,
            history,
            &|reference| {
                assets
                    .iter()
                    .find(|bytes| crate::compaction::digest(bytes) == reference.sha256)
                    .cloned()
                    .ok_or_else(invalid)
            },
            &|| Ok(()),
        )
    }
    #[test]
    fn ssh_audit8_binds_actual_completed_text_and_ignores_orphan_audit() {
        let (source, history, assets) = fixture();
        assert_eq!(verify(&source, &history, &assets).unwrap().len(), 1);
        let mut orphan = history.clone();
        orphan.pop();
        assert!(verify(&source, &orphan, &assets).unwrap().is_empty());
        let mut missing = history.clone();
        missing.remove(5);
        assert!(verify(&source, &missing, &assets).is_err());
    }
    #[test]
    fn ssh_completed_provenance_rejects_wrong_source_call_result_and_unexposed_tool() {
        let (source, history, assets) = fixture();
        let mut cases = Vec::new();
        let mut bad = history.clone();
        bad[5].payload["version"] = json!(7);
        cases.push(bad);
        let mut bad = history.clone();
        bad[5].payload["result_sha256"] = json!("0".repeat(64));
        cases.push(bad);
        let mut bad = history.clone();
        bad[3].payload["plan"]["ssh"]["configuration_sha256"] = json!("b".repeat(64));
        cases.push(bad);
        let mut bad = history.clone();
        bad[1].payload["tool_name_mapping"] = json!({});
        cases.push(bad);
        let mut bad = history.clone();
        bad[6].payload["primary_result_event_id"] = json!(Uuid::new_v4());
        cases.push(bad);
        let mut bad = history.clone();
        bad[2].payload["message"]["tool_calls"][0]["function"]["name"] = json!("file_read");
        cases.push(bad);
        let mut bad = history.clone();
        bad[6].payload["format_error"] = json!(true);
        cases.push(bad);
        for bad in cases {
            assert!(verify(&source, &bad, &assets).is_err());
        }
    }
    #[test]
    fn ssh_closed_result_rejects_credential_fields_and_duplicate_sources() {
        let (source, history, _) = fixture();
        let mut sources = json!({"sources":[source.clone()]});
        assert!(validate_result("ssh.sources", &sources, source.workspace_id).is_ok());
        sources["sources"]
            .as_array_mut()
            .unwrap()
            .push(json!(source));
        assert!(validate_result("ssh.sources", &sources, source.workspace_id).is_err());
        let body: Value =
            serde_json::from_str(history[6].payload["message"]["content"].as_str().unwrap())
                .unwrap();
        let mut result = body["result"].clone();
        result["source"]["identity_file"] = json!("/never/expose/key");
        assert!(validate_result("ssh.read", &result, source.workspace_id).is_err());
        let mut result = body["result"].clone();
        result["text"] = json!("tampered");
        assert!(validate_result("ssh.read", &result, source.workspace_id).is_err());
    }
    #[test]
    fn ssh_guessed_unexposed_denial_is_valid_history_without_source_binding() {
        let (source, mut history, _) = fixture();
        let mut result = history.pop().unwrap();
        history.truncate(3);
        history[1].payload["tool_name_mapping"] = json!({});
        result.payload["status"] = json!("failed");
        result.payload["effect"] = json!("none");
        result.payload["message"]["content"] = json!(
            json!({"status":"failed","effect":"none",
                "result":{"code":"unsupported_tool"},"artifacts":[]})
            .to_string()
        );
        history.push(result);
        assert!(verify(&source, &history, &[]).unwrap().is_empty());
        // A source-bearing body cannot hide its dependency by changing status/effect.
        let (_, successful, _) = fixture();
        let mut body: Value = serde_json::from_str(
            successful[6].payload["message"]["content"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        body["status"] = json!("failed");
        body["effect"] = json!("none");
        history[3].payload["message"]["content"] = json!(body.to_string());
        assert!(verify(&source, &history, &[]).is_err());
    }
    #[test]
    fn ssh_completed_result_cannot_escape_dependency_by_renaming_its_actual_slot() {
        let (source, mut history, assets) = fixture();
        history[2].payload["call_slots"][0]["name"] = json!("file.read");
        history[2].payload["call_slots"][0]["provider_tool_name"] = json!("file_read");
        history[2].payload["message"]["tool_calls"][0]["function"]["name"] = json!("file_read");
        assert!(verify(&source, &history, &assets).is_err());
        // Dropping the audit and SSH intent cannot turn the typed source text ordinary.
        history.remove(5);
        history.remove(3);
        assert!(verify(&source, &history, &assets).is_err());
    }
}
