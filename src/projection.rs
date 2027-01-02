//! Pure frozen-history reconstruction. No live runtime, execution or network access.
mod checkpoint;
use crate::journal::{AssetRef, JournalEvent};
use crate::providers::chat::{self, ProviderConfig};
use crate::wire::{CONFLICT, RpcError};
pub(crate) use checkpoint::{
    CHECKPOINT_FIELD, CHECKPOINT_HINT_FIELD, CHECKPOINT_KIND, ContextCheckpoint, LiveCheckpoint,
    RETAIN_NOTE_FIELD, checkpoint_config_matches, context_checkpoint, is_main_projection,
    live_checkpoint,
};
use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use uuid::Uuid;

fn problem(message: &str) -> RpcError {
    RpcError::new(CONFLICT, message)
}
fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}
fn encode<T: Serialize>(value: &T) -> Result<Vec<u8>, RpcError> {
    serde_json::to_vec(value).map_err(|_| problem("cannot encode runtime value"))
}
fn parse<T: serde::de::DeserializeOwned>(value: Value) -> Result<T, RpcError> {
    serde_json::from_value(value).map_err(|_| problem("invalid durable runtime record"))
}
pub(crate) fn verified_asset(
    read: &dyn Fn(&AssetRef) -> Result<Vec<u8>, RpcError>,
    reference: &AssetRef,
) -> Result<Vec<u8>, RpcError> {
    let bytes = read(reference)?;
    if bytes.len() as u64 != reference.bytes || digest(&bytes) != reference.sha256 {
        return Err(problem("immutable asset verification failed"));
    }
    Ok(bytes)
}
fn has_response_compat_warning(event: &JournalEvent) -> bool {
    event.kind == "model.response"
        && crate::providers::continuation::has_compat_warning(&event.payload["metadata"])
}

fn needs_response_compat_validation(event: &JournalEvent) -> bool {
    has_response_compat_warning(event)
        || (event.kind == "model.response"
            && crate::providers::continuation::needs_anthropic_compat_validation(
                &event.payload["message"],
                &event.payload["metadata"],
            ))
}

/// Verify the advisory before exposing an event page, without exposing the
/// decoded message asset or adding reads for unrelated legacy replies.
pub(crate) fn validate_observed_response_compat_warning(
    read: &dyn Fn(&AssetRef) -> Result<Vec<u8>, RpcError>,
    event: &JournalEvent,
) -> Result<(), RpcError> {
    if needs_response_compat_validation(event) {
        message_from_reader(read, event)?;
    }
    Ok(())
}

pub(crate) fn message_from_reader(
    read: &dyn Fn(&AssetRef) -> Result<Vec<u8>, RpcError>,
    event: &JournalEvent,
) -> Result<Value, RpcError> {
    message_and_original_from_reader(read, event).map(|(message, _)| message)
}

/// Live requests, snapshot replay and recall must use the same byte offsets.
/// Older receipts have only the original message, as do UI and audit reads.
pub(crate) fn model_message_from_reader(
    read: &dyn Fn(&AssetRef) -> Result<Vec<u8>, RpcError>,
    event: &JournalEvent,
) -> Result<Value, RpcError> {
    let p = &event.payload;
    if event.kind == "tool.result" {
        let content = if let Some(text) = p.get("model_content").and_then(Value::as_str) {
            text.to_owned()
        } else if let Some(asset) = p.get("model_content_asset") {
            String::from_utf8(verified_asset(read, &parse(asset.clone())?)?)
                .map_err(|_| problem("invalid tool receipt text"))?
        } else {
            return message_from_reader(read, event);
        };
        let mut message = json!({"role":"tool","tool_call_id":p["provider_tool_id"]});
        message["content"] = Value::String(content);
        return Ok(message);
    }
    message_from_reader(read, event)
}

/// The original is returned only after the canonical frozen message and its
/// associated source records have passed the same checks as replay.
pub(crate) fn message_and_original_from_reader(
    read: &dyn Fn(&AssetRef) -> Result<Vec<u8>, RpcError>,
    event: &JournalEvent,
) -> Result<(Value, Option<String>), RpcError> {
    let mut original_user = None;
    let message = if let Some(message) = event.payload.get("message") {
        message.clone()
    } else {
        let reference: AssetRef = parse(event.payload["message_asset"].clone())?;
        serde_json::from_slice(&verified_asset(read, &reference)?)
            .map_err(|_| problem("invalid message asset"))?
    };
    crate::providers::continuation::validate_message(&message)
        .map_err(|_| problem("invalid durable provider continuation"))?;
    let images = crate::images::message_images(&message).map_err(problem)?;
    if event.kind != "user.message" && (!images.is_empty() || event.payload.get("images").is_some())
    {
        return Err(problem("images outside direct user input"));
    }
    if event.kind != "user.message" && event.payload.get("documents").is_some() {
        return Err(problem("documents outside direct user input"));
    }
    if event.kind == "model.response" {
        crate::providers::continuation::validate_metadata(&message, &event.payload["metadata"])
            .map_err(|_| problem("invalid durable provider continuation contract"))?;
    }
    // A reminder is a deterministic Harness rendering, never a free-form
    // client message. Rebuild it from its frozen source fields on replay.
    if event.kind == "reminder.injected" {
        let p = &event.payload;
        if p["timezone"] != "UTC" {
            return Err(problem("unsupported reminder timezone"));
        }
        let text = p["text"]
            .as_str()
            .ok_or_else(|| problem("missing reminder text"))?;
        if text.is_empty() || text.len() > 4096 {
            return Err(problem("invalid reminder text"));
        }
        let created = p["created_at"]
            .as_str()
            .ok_or_else(|| problem("missing reminder creation time"))?;
        let injected = p["injected_at"]
            .as_str()
            .ok_or_else(|| problem("missing reminder injection time"))?;
        let rebuilt = crate::context::render_harness_message(
            crate::context::HarnessOrigin::SystemReminder,
            created,
            injected,
            text,
        )?;
        if rebuilt != message {
            return Err(problem("frozen reminder rendering mismatch"));
        }
    }
    if event.kind == "tool.repeat.reminder" {
        let p = &event.payload;
        if p["timezone"] != "UTC" || p["advisory"] != true || p["blocking"] != false {
            return Err(problem("invalid tool repeat reminder flags"));
        }
        if p["tool"]
            .as_str()
            .is_none_or(|tool| tool.is_empty() || tool.len() > 128)
        {
            return Err(problem("invalid tool repeat reminder tool"));
        }
        if p["repeat_id"]
            .as_str()
            .is_none_or(|value| Uuid::parse_str(value).is_err())
        {
            return Err(problem("invalid tool repeat reminder id"));
        }
        if !p["count"]
            .as_u64()
            .is_some_and(|count| matches!(count, 3 | 5 | 8))
        {
            return Err(problem("invalid tool repeat reminder count"));
        }
        let text = p["text"]
            .as_str()
            .ok_or_else(|| problem("missing tool repeat reminder text"))?;
        if text.is_empty() || text.len() > 4096 {
            return Err(problem("invalid tool repeat reminder text"));
        }
        let created = p["created_at"]
            .as_str()
            .ok_or_else(|| problem("missing tool repeat reminder creation time"))?;
        let injected = p["injected_at"]
            .as_str()
            .ok_or_else(|| problem("missing tool repeat reminder injection time"))?;
        let rebuilt = crate::context::render_harness_message(
            crate::context::HarnessOrigin::SystemReminder,
            created,
            injected,
            text,
        )?;
        if rebuilt != message {
            return Err(problem("frozen tool repeat reminder rendering mismatch"));
        }
    }
    if event.kind == crate::context::CLOCK_NOTICE_EVENT {
        let at = event.payload["injected_at"]
            .as_str()
            .ok_or_else(|| problem("clock notice timestamp missing"))?;
        if crate::context::clock_notice_message(at)? != message {
            return Err(problem("frozen clock notice rendering mismatch"));
        }
    }
    if event.kind == crate::team::MODE_EVENT {
        crate::team::validate_mode_change(&event.payload, &event.created_at)?;
    }
    if event.kind == "kb.wrapup.reminder" {
        let _at = event.payload["injected_at"]
            .as_str()
            .filter(|at| !at.is_empty())
            .ok_or_else(|| problem("KB wrap-up timestamp missing"))?;
    }
    // Legacy messages are not stamped again. A versioned new injection must
    // reconstruct from its original text and frozen timestamps exactly.
    if event.kind == "user.message" {
        let p = &event.payload;
        let versioned = p.get("rendering_version").is_some();
        let has_team = p.get("team_message").is_some();
        let has_completion = p.get("team_completion").is_some();
        let has_manual_completion = p.get("team_manual_completion").is_some();
        let origin_marker = p.get("origin").and_then(Value::as_str);
        if !images.is_empty() || p.get("images").is_some() {
            if !versioned || origin_marker != Some("user") || images.is_empty() {
                return Err(problem("images require a versioned direct user input"));
            }
            let sources: Vec<crate::images::InputImage> = parse(p["images"].clone())?;
            crate::images::validate_inputs(&sources).map_err(problem)?;
            let rebuilt = sources
                .iter()
                .map(|source| {
                    source
                        .inline(&verified_asset(read, &source.asset)?)
                        .map_err(problem)
                })
                .collect::<Result<Vec<_>, _>>()?;
            if rebuilt != images {
                return Err(problem("frozen input images mismatch"));
            }
        }
        if origin_marker.is_some_and(|origin| {
            !matches!(
                origin,
                "user"
                    | "operator_verification"
                    | "team_message"
                    | "team_completion"
                    | "team_manual_completion"
                    | "job_completion"
            )
        }) {
            return Err(problem("unknown input origin"));
        }
        if versioned
            || has_team
            || has_completion
            || has_manual_completion
            || matches!(
                origin_marker,
                Some(
                    "team_message"
                        | "team_completion"
                        | "team_manual_completion"
                        | "job_completion"
                )
            )
        {
            let rendering_version = p["rendering_version"]
                .as_u64()
                .and_then(|value| u32::try_from(value).ok());
            if !matches!(rendering_version, Some(1 | 2)) || p["timezone"] != "UTC" {
                return Err(problem("unsupported injection rendering"));
            }
            let step = p["step_id"]
                .as_str()
                .and_then(|value| Uuid::parse_str(value).ok())
                .filter(|value| !value.is_nil())
                .ok_or_else(|| problem("missing input step identity"))?;
            let _ = step;
            let original = match (p.get("original_content"), p.get("original_content_asset")) {
                (Some(Value::String(text)), None) => text.clone(),
                (None, Some(reference)) => {
                    String::from_utf8(verified_asset(read, &parse(reference.clone())?)?)
                        .map_err(|_| problem("invalid original input asset"))?
                }
                _ => {
                    return Err(problem(
                        "injection requires one original-content representation",
                    ));
                }
            };
            let created = p["created_at"]
                .as_str()
                .ok_or_else(|| problem("missing input creation time"))?;
            let injected = p["injected_at"]
                .as_str()
                .ok_or_else(|| problem("missing input injection time"))?;
            let origin = parse(p["origin"].clone())?;
            if rendering_version != Some(1)
                && !matches!(
                    origin,
                    crate::journal::InputOrigin::TeamCompletion
                        | crate::journal::InputOrigin::TeamManualCompletion
                )
            {
                return Err(problem("unsupported injection rendering"));
            }
            if origin == crate::journal::InputOrigin::TeamMessage {
                if has_completion || has_manual_completion {
                    return Err(problem("team message carries completion metadata"));
                }
                let frozen = p
                    .get("team_message")
                    .and_then(Value::as_object)
                    .ok_or_else(|| problem("team message metadata is missing"))?;
                crate::context::validate_team_message_metadata(&Value::Object(frozen.clone()))
                    .map_err(|_| problem("team message metadata is malformed"))?;
                let message_id = p["input_id"]
                    .as_str()
                    .and_then(|value| Uuid::parse_str(value).ok())
                    .filter(|value| *value == event.event_id)
                    .ok_or_else(|| problem("team message input identity mismatch"))?;
                if p["operation_id"] != p["input_id"]
                    || frozen
                        .get("message_id")
                        .and_then(Value::as_str)
                        .and_then(|value| Uuid::parse_str(value).ok())
                        .is_none_or(|value| value != message_id)
                    || frozen.get("team_id").and_then(Value::as_str).is_none()
                    || frozen.get("member_id").and_then(Value::as_str).is_none()
                    || frozen
                        .get("sender_member_id")
                        .and_then(Value::as_str)
                        .is_none()
                    || frozen
                        .get("recipient_member_id")
                        .and_then(Value::as_str)
                        .is_none()
                    || frozen.get("role").and_then(Value::as_str).is_none()
                    || frozen
                        .get("source_sha256")
                        .and_then(Value::as_str)
                        .is_none()
                {
                    return Err(problem("team message metadata identity mismatch"));
                }
                let source = crate::team::TeamMessage {
                    id: message_id,
                    team_id: frozen["team_id"]
                        .as_str()
                        .and_then(|value| Uuid::parse_str(value).ok())
                        .ok_or_else(|| problem("invalid team message team identity"))?,
                    member_id: frozen["member_id"]
                        .as_str()
                        .and_then(|value| Uuid::parse_str(value).ok()),
                    sender_member_id: frozen["sender_member_id"]
                        .as_str()
                        .and_then(|value| Uuid::parse_str(value).ok()),
                    recipient_member_id: frozen["recipient_member_id"]
                        .as_str()
                        .and_then(|value| Uuid::parse_str(value).ok()),
                    role: frozen["role"].as_str().unwrap_or_default().to_owned(),
                    content: original.clone(),
                    status: "delivered".into(),
                    created_at: created.to_owned(),
                };
                let rebuilt =
                    crate::context::render_team_injection(&source, created, injected, &original)?;
                if rebuilt.message != message
                    || rebuilt.injected_at != injected
                    || rebuilt.team_message.as_ref() != Some(&Value::Object(frozen.clone()))
                {
                    return Err(problem("frozen team message rendering mismatch"));
                }
            } else if origin == crate::journal::InputOrigin::TeamCompletion {
                if has_team || has_manual_completion {
                    return Err(problem("team completion carries team message metadata"));
                }
                let frozen = p
                    .get("team_completion")
                    .and_then(Value::as_object)
                    .ok_or_else(|| problem("team completion metadata is missing"))?;
                crate::context::validate_team_completion_metadata(&Value::Object(frozen.clone()))
                    .map_err(|_| problem("team completion metadata is malformed"))?;
                let completion_id = p["input_id"]
                    .as_str()
                    .and_then(|value| Uuid::parse_str(value).ok())
                    .filter(|value| !value.is_nil() && *value == event.event_id)
                    .ok_or_else(|| problem("team completion input identity mismatch"))?;
                if p["operation_id"] != p["input_id"]
                    || frozen.get("completion_id").and_then(Value::as_str)
                        != Some(completion_id.to_string().as_str())
                {
                    return Err(problem("team completion metadata identity mismatch"));
                }
                let source = crate::team::CompletionNoticeSource::from_notice_content(&original)
                    .map_err(|_| problem("team completion body is not canonical notice JSON"))?;
                source
                    .validate()
                    .map_err(|_| problem("team completion body is invalid"))?;
                if source.completion_id != completion_id
                    || json!(source.team_id) != frozen["team_id"]
                    || json!(source.member_id) != frozen["member_id"]
                    || json!(source.run_id) != frozen["run_id"]
                    || json!(source.task_id) != frozen["task_id"]
                    || json!(source.status) != frozen["status"]
                    || source.created_at != created
                {
                    return Err(problem("team completion body and metadata disagree"));
                }
                let rebuilt = crate::context::render_completion_injection(
                    &source,
                    created,
                    injected,
                    &original,
                    rendering_version
                        .ok_or_else(|| problem("missing completion rendering version"))?,
                )?;
                if rebuilt.message != message
                    || rebuilt.injected_at != injected
                    || rebuilt.team_completion.as_ref() != Some(&Value::Object(frozen.clone()))
                {
                    return Err(problem("frozen team completion rendering mismatch"));
                }
            } else if origin == crate::journal::InputOrigin::TeamManualCompletion {
                if has_team || has_completion {
                    return Err(problem("manual completion carries cross-origin metadata"));
                }
                let frozen = p
                    .get("team_manual_completion")
                    .and_then(Value::as_object)
                    .ok_or_else(|| problem("manual completion metadata is missing"))?;
                crate::context::validate_manual_completion_metadata(&Value::Object(frozen.clone()))
                    .map_err(|_| problem("manual completion metadata is malformed"))?;
                let completion_id = p["input_id"]
                    .as_str()
                    .and_then(|value| Uuid::parse_str(value).ok())
                    .filter(|value| !value.is_nil() && *value == event.event_id)
                    .ok_or_else(|| problem("manual completion input identity mismatch"))?;
                if p["operation_id"] != p["input_id"]
                    || frozen.get("completion_id").and_then(Value::as_str)
                        != Some(completion_id.to_string().as_str())
                {
                    return Err(problem("manual completion metadata identity mismatch"));
                }
                let source =
                    crate::team::ManualCompletionNoticeSource::from_notice_content(&original)
                        .map_err(|_| problem("manual completion body is not canonical JSON"))?;
                source
                    .validate()
                    .map_err(|_| problem("manual completion body is invalid"))?;
                if source.completion_id != completion_id
                    || json!(source.team_id) != frozen["team_id"]
                    || json!(source.member_id) != frozen["member_id"]
                    || json!(source.run_id) != frozen["run_id"]
                    || json!(source.task_id) != frozen["task_id"]
                    || json!(source.attempt) != frozen["attempt"]
                    || json!(source.status) != frozen["status"]
                    || source.created_at != created
                {
                    return Err(problem("manual completion body and metadata disagree"));
                }
                let rebuilt = crate::context::render_manual_completion_injection(
                    &source,
                    created,
                    injected,
                    &original,
                    rendering_version
                        .ok_or_else(|| problem("missing manual completion rendering version"))?,
                )?;
                if rebuilt.message != message
                    || rebuilt.injected_at != injected
                    || rebuilt.team_manual_completion.as_ref()
                        != Some(&Value::Object(frozen.clone()))
                {
                    return Err(problem("frozen manual completion rendering mismatch"));
                }
            } else {
                if has_team || has_completion || has_manual_completion {
                    return Err(problem("direct injection carries team metadata"));
                }
                if origin == crate::journal::InputOrigin::JobCompletion {
                    let job_id = crate::context::validate_job_notice(&original)?;
                    if job_id != event.event_id
                        || p["input_id"] != json!(job_id)
                        || p["operation_id"] != json!(job_id)
                    {
                        return Err(problem("job completion input identity mismatch"));
                    }
                }
                let mut rebuilt = crate::context::render_injected_with_documents(
                    origin, created, injected, &original,
                )?;
                if !images.is_empty() {
                    rebuilt.message[crate::images::MESSAGE_FIELD] = serde_json::json!(images);
                }
                if rebuilt.message != message || rebuilt.injected_at != injected {
                    return Err(problem("frozen injection rendering mismatch"));
                }
            }
            original_user = Some(original);
        }
    }
    Ok((message, original_user))
}
pub(crate) fn is_direct_turn(event: &JournalEvent) -> bool {
    event.kind == "user.message"
        && event.payload["origin"]
            .as_str()
            .is_none_or(|origin| origin == "user")
}

pub(crate) fn is_history(event: &JournalEvent) -> bool {
    if event.kind == crate::team::MODE_EVENT {
        return !event.payload["message"].is_null();
    }
    matches!(
        event.kind.as_str(),
        "user.message"
            | "reminder.injected"
            | "progress.reminder"
            | crate::context::CLOCK_NOTICE_EVENT
            | "kb.wrapup.reminder"
            | "goal.round"
            | "tool.repeat.reminder"
            | "tool.result"
    ) || (event.kind == "model.response" && event.payload["purpose"] != "auto_approval")
}

/// Main requests also need non-message evidence for the prefix, reminder
/// delivery, goal preemption, recall and compaction. Keep journal order and
/// original sequence numbers. This subset is not a replay or recovery log.
pub(crate) fn required_for_main(event: &JournalEvent) -> bool {
    is_history(event)
        || matches!(
            event.kind.as_str(),
            "session.created"
                | crate::team::MODE_EVENT
                | "skill.selection"
                | "injection.delivered"
                | "goal.changed"
                | "tool.intent"
                | "request.snapshot"
                | CHECKPOINT_KIND
                | crate::compaction::L2_CANDIDATE_EVENT
                | "context.summary"
        )
        || event.payload.get("root_image").is_some()
}

/// Fields frozen by both the snapshot reminder metadata and the durable
/// reminder event. Keeping one list prevents bundle verification and live
/// effective-history filtering from drifting apart.
pub(crate) const REMINDER_METADATA_FIELDS: [&str; 10] = [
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
];

pub(crate) fn reminder_metadata_matches(
    snapshot_reminder: &Value,
    reminder_payload: &Value,
    snapshot_run: &Value,
) -> bool {
    snapshot_reminder["run_id"] == *snapshot_run
        && REMINDER_METADATA_FIELDS
            .iter()
            .all(|field| snapshot_reminder[*field] == reminder_payload[*field])
}

pub(crate) fn interval_metadata_matches(
    snapshot_reminder: &Value,
    reminder_payload: &Value,
) -> bool {
    REMINDER_METADATA_FIELDS
        .iter()
        .all(|field| snapshot_reminder[*field] == reminder_payload[*field])
        && ["occurrence_id", "due_at", "interval_sec"]
            .iter()
            .all(|field| snapshot_reminder[*field] == reminder_payload[*field])
}

const PERIODIC_NOTICE_KINDS: [&str; 2] = [crate::context::CLOCK_NOTICE_EVENT, "progress.reminder"];

pub(crate) fn is_legacy_periodic_notice(event: &JournalEvent) -> bool {
    event.payload.get("requires_binding").is_none() && event.payload.get("checkpoint").is_none()
}

pub(crate) fn is_gated_periodic_notice(event: &JournalEvent) -> bool {
    event.kind == crate::context::CLOCK_NOTICE_EVENT
        || (event.kind == "progress.reminder" && !is_legacy_periodic_notice(event))
}

pub(crate) fn is_pending_periodic_notice(
    event: &JournalEvent,
    run: Uuid,
    step: Uuid,
    clock: &Value,
) -> bool {
    is_gated_periodic_notice(event)
        && event.payload["requires_binding"] == true
        && event.payload["run_id"] == run.to_string()
        && event.payload["step_id"] == step.to_string()
        && event.payload["injected_at"].is_string()
        && event.payload["injected_at"] == clock["utc"]
}

fn periodic_snapshot_matches(event: &JournalEvent, snapshot: &JournalEvent) -> bool {
    is_gated_periodic_notice(event)
        && event.payload["requires_binding"] == true
        && snapshot.kind == "request.snapshot"
        && snapshot.payload["purpose"] == "main"
        && event.payload["run_id"] == snapshot.payload["run_id"]
        && event.payload["step_id"] == snapshot.payload["step_id"]
        && event.payload["injected_at"].is_string()
        && event.payload["injected_at"] == snapshot.payload["step_clock"]["utc"]
        && event.seq.parse::<u64>().unwrap_or(u64::MAX) < snapshot.seq.parse::<u64>().unwrap_or(0)
}

pub(crate) fn is_unknown_result(event: &JournalEvent) -> bool {
    event.kind == "tool.result"
        && crate::compaction::unknown_outcome(
            event.payload["status"].as_str().unwrap_or(""),
            event.payload["effect"].as_str().unwrap_or(""),
        )
}

/// Only a committed main response proves the model received a result.
/// A failed send, acknowledgement or summary request cannot release it.
pub(crate) fn observed_unknown_results(history: &[JournalEvent]) -> HashSet<Uuid> {
    let mut pending = HashMap::new();
    let mut snapshots = HashMap::new();
    let mut observed = HashSet::new();
    for event in history {
        if is_unknown_result(event) {
            pending.insert(event.event_id.to_string(), event.event_id);
        } else if !pending.is_empty() && event.payload["purpose"] == "main" {
            match event.kind.as_str() {
                "request.snapshot" => {
                    snapshots.insert(event.event_id, event);
                }
                "model.response" => {
                    // Older conversations and Chat Completions can journal an
                    // empty turn before the runtime requests another reply.
                    if let Some(message) = event.payload.get("message")
                        && message["content"]
                            .as_str()
                            .is_none_or(|s| s.trim().is_empty())
                        && message["tool_calls"].as_array().is_none_or(Vec::is_empty)
                    {
                        continue;
                    }
                    let Some(snapshot) = event.payload["snapshot_event_id"]
                        .as_str()
                        .and_then(|id| Uuid::parse_str(id).ok())
                        .and_then(|id| snapshots.remove(&id))
                    else {
                        continue;
                    };
                    if event.payload["run_id"] != snapshot.payload["run_id"]
                        || event.payload["step_id"] != snapshot.payload["step_id"]
                    {
                        continue;
                    }
                    for id in snapshot.payload["context_event_ids"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(Value::as_str)
                    {
                        if let Some(id) = pending.remove(id) {
                            observed.insert(id);
                        }
                    }
                }
                _ => {}
            }
        }
    }
    observed
}

/// A periodic notice is staged until the first main response bound to its own
/// frozen request. Refused requests remain replayable without advancing cadence.
pub(crate) fn delivered_periodic_notices(history: &[JournalEvent]) -> HashMap<Uuid, &JournalEvent> {
    delivered_periodic_notices_iter(history.iter())
}

fn delivered_periodic_notices_iter<'a>(
    history: impl IntoIterator<Item = &'a JournalEvent>,
) -> HashMap<Uuid, &'a JournalEvent> {
    fn boundary_key(event: &JournalEvent) -> Option<(&str, &str)> {
        Some((
            event.payload["run_id"].as_str()?,
            event.payload["step_id"].as_str()?,
        ))
    }
    let mut legacy = HashSet::new();
    let mut pending = HashMap::new();
    let mut snapshots = HashMap::new();
    let mut delivered = HashMap::new();
    for event in history {
        match event.kind.as_str() {
            kind if PERIODIC_NOTICE_KINDS.contains(&kind) => {
                if is_legacy_periodic_notice(event) {
                    legacy.insert(event.event_id);
                } else if let Some(key) = boundary_key(event) {
                    pending.insert((key, kind), event);
                }
            }
            "request.snapshot" if event.payload["purpose"] == "main" => {
                let own = PERIODIC_NOTICE_KINDS
                    .map(|kind| boundary_key(event).and_then(|key| pending.remove(&(key, kind))));
                if own.iter().all(Option::is_none) && legacy.is_empty() {
                    continue;
                }
                let ids: Vec<_> = event.payload["context_event_ids"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|value| value.as_str().and_then(|s| Uuid::parse_str(s).ok()))
                    .filter(|id| {
                        // An unbound legacy notice may first have been sent in
                        // a different successful snapshot. Keep that prefix.
                        legacy.contains(id)
                            || own.iter().flatten().any(|notice| {
                                notice.event_id == *id && periodic_snapshot_matches(notice, event)
                            })
                    })
                    .collect();
                if !ids.is_empty() {
                    snapshots.insert(event.event_id, (event, ids));
                }
            }
            "model.response" if event.payload["purpose"] == "main" => {
                if let Some((snapshot, ids)) = event.payload["snapshot_event_id"]
                    .as_str()
                    .and_then(|s| Uuid::parse_str(s).ok())
                    .and_then(|id| snapshots.get(&id))
                    && event.payload["run_id"] == snapshot.payload["run_id"]
                    && event.payload["step_id"] == snapshot.payload["step_id"]
                {
                    for id in ids {
                        legacy.remove(id);
                        delivered.entry(*id).or_insert(event);
                    }
                }
            }
            _ => {}
        }
    }
    delivered
}

pub(crate) fn bound_history(history: &[JournalEvent]) -> HashSet<Uuid> {
    let mut bound = bound_reminders(history);
    bound.extend(delivered_periodic_notices(history).into_keys());
    bound
}

/// An injected rule reminder requires a committed snapshot, its matching
/// reminder.injected and a matching injection.delivered in that order.
/// Unbound rows remain audit evidence, not history.
pub(crate) fn bound_reminders(history: &[JournalEvent]) -> HashSet<Uuid> {
    bound_reminders_iter(history.iter(), |_| true)
}

fn bound_reminders_iter<'a>(
    history: impl Iterator<Item = &'a JournalEvent> + Clone,
    wanted: impl Fn(Uuid) -> bool,
) -> HashSet<Uuid> {
    let mut bound = HashSet::new();
    for snapshot in history
        .clone()
        .filter(|event| event.kind == "request.snapshot")
    {
        let reminder = &snapshot.payload["reminder"];
        if snapshot.payload["purpose"] != "main" {
            continue;
        }
        let Some(event_id) = reminder["event_id"]
            .as_str()
            .and_then(|value| Uuid::parse_str(value).ok())
        else {
            continue;
        };

        if !wanted(event_id) {
            continue;
        }

        if reminder["rule_id"] == "tasknode.interval" {
            let Some(target) = reminder["target_agent_id"].as_str() else {
                continue;
            };
            let Some(run_id) = reminder["run_id"]
                .as_str()
                .and_then(|value| Uuid::parse_str(value).ok())
            else {
                continue;
            };
            let Some(interval_sec) = reminder["interval_sec"].as_u64() else {
                continue;
            };
            let Some(occurrence_id) = reminder["occurrence_id"].as_str() else {
                continue;
            };
            if reminder.get("wake_id").is_some()
                || reminder["due_at"] != reminder["occurrence_id"]
                || occurrence_id.is_empty()
                || run_id.is_nil()
                || target != snapshot.session_id.to_string()
                || reminder["run_id"] != snapshot.payload["run_id"]
                || reminder["source_turn_id"] != run_id.to_string()
                || reminder["trigger"] != "interval"
                || reminder["kind"] != "time"
                || reminder["timezone"] != "UTC"
                || !(crate::plan::MIN_PLAN_REMINDER_INTERVAL_SEC
                    ..=crate::plan::MAX_PLAN_REMINDER_INTERVAL_SEC)
                    .contains(&interval_sec)
                || reminder["tasknode_revision"].as_u64().is_none()
                || reminder["text"]
                    .as_str()
                    .is_none_or(|text| text.is_empty() || text.len() > 4096)
                || reminder["due_at"]
                    .as_str()
                    .is_none_or(|due| chrono::DateTime::parse_from_rfc3339(due).is_err())
                || reminder["created_at"].as_str().is_none()
                || reminder["injected_at"].as_str().is_none()
                || reminder["source_turn_id"]
                    .as_str()
                    .and_then(|value| Uuid::parse_str(value).ok())
                    .is_none()
            {
                continue;
            }
            let Some(reminder_event) = history.clone().find(|event| {
                event.event_id == event_id
                    && event.kind == "reminder.injected"
                    && event.session_id == snapshot.session_id
                    && event.payload["target_agent_id"] == target
            }) else {
                continue;
            };
            if !interval_metadata_matches(reminder, &reminder_event.payload) {
                continue;
            }
            let Some(snapshot_seq) = snapshot.seq.parse::<u64>().ok() else {
                continue;
            };
            let Some(reminder_seq) = reminder_event.seq.parse::<u64>().ok() else {
                continue;
            };
            if reminder_seq <= snapshot_seq {
                continue;
            }
            let deliveries = history
                .clone()
                .filter(|event| {
                    event.kind == "injection.delivered"
                        && event.session_id == snapshot.session_id
                        && event.payload["snapshot_event_id"] == snapshot.event_id.to_string()
                        && event.payload["message_id"] == event_id.to_string()
                        && event.payload["target_agent_id"] == target
                        && event.payload["source_event_seq"] == reminder_event.seq
                        && event.payload["rendered_content_ref"] == event_id.to_string()
                        && event.payload["injected_at"] == reminder["injected_at"]
                        && event.seq.parse::<u64>().is_ok_and(|seq| seq > reminder_seq)
                })
                .take(2)
                .count();
            if deliveries == 1 {
                bound.insert(event_id);
            }
            continue;
        }
        if reminder["rule_id"] != "tasknode.self_stop" {
            continue;
        }
        let Some(wake_id) = reminder["wake_id"]
            .as_str()
            .and_then(|value| Uuid::parse_str(value).ok())
        else {
            continue;
        };
        let Some(target) = reminder["target_agent_id"].as_str() else {
            continue;
        };
        let Some(run_id) = reminder["run_id"]
            .as_str()
            .and_then(|value| Uuid::parse_str(value).ok())
        else {
            continue;
        };
        if wake_id.is_nil()
            || run_id.is_nil()
            || target != snapshot.session_id.to_string()
            || reminder["run_id"] != snapshot.payload["run_id"]
            || reminder["rule_id"] != "tasknode.self_stop"
            || reminder["trigger"] != "self_stop"
            || reminder["kind"] != "tasknode"
            || reminder["timezone"] != "UTC"
            || reminder["tasknode_revision"].as_u64().is_none()
            || reminder["text"].as_str().is_none_or(str::is_empty)
            || reminder["created_at"].as_str().is_none()
            || reminder["injected_at"].as_str().is_none()
            || reminder["source_turn_id"]
                .as_str()
                .and_then(|value| Uuid::parse_str(value).ok())
                .is_none()
        {
            continue;
        }
        let Some(reminder_event) = history.clone().find(|event| {
            event.event_id == event_id
                && event.kind == "reminder.injected"
                && event.session_id == snapshot.session_id
                && event.payload["target_agent_id"] == target
        }) else {
            continue;
        };
        if !reminder_metadata_matches(
            reminder,
            &reminder_event.payload,
            &snapshot.payload["run_id"],
        ) {
            continue;
        }
        let Some(snapshot_seq) = snapshot.seq.parse::<u64>().ok() else {
            continue;
        };
        let Some(reminder_seq) = reminder_event.seq.parse::<u64>().ok() else {
            continue;
        };
        if reminder_seq <= snapshot_seq {
            continue;
        }
        let deliveries = history
            .clone()
            .filter(|event| {
                event.kind == "injection.delivered"
                    && event.session_id == snapshot.session_id
                    && event.payload["snapshot_event_id"] == snapshot.event_id.to_string()
                    && event.payload["message_id"] == event_id.to_string()
                    && event.payload["target_agent_id"] == target
                    && event.payload["source_event_seq"] == reminder_event.seq
                    && event.payload["rendered_content_ref"] == event_id.to_string()
                    && event.payload["injected_at"] == reminder["injected_at"]
                    && event.seq.parse::<u64>().is_ok_and(|seq| seq > reminder_seq)
            })
            .take(2)
            .count();
        if deliveries == 1 {
            bound.insert(event_id);
        }
    }
    bound
}

/// Same final binding decisions as the history projector, restricted to
/// observation targets. History is borrowed, not copied, and can be unordered.
pub(crate) fn observation_bound_history<'a>(
    history: impl Iterator<Item = &'a JournalEvent> + Clone,
    window: &[&JournalEvent],
    lookup: impl Fn(Uuid) -> Option<&'a JournalEvent>,
) -> HashSet<Uuid> {
    let reminders: HashSet<_> = window
        .iter()
        .filter(|e| e.kind == "reminder.injected")
        .map(|e| e.event_id)
        .collect();
    let mut bound = if reminders.is_empty() {
        HashSet::new()
    } else {
        bound_reminders_iter(history.clone(), |id| reminders.contains(&id))
    };
    let seq = |event: &JournalEvent| event.seq.parse::<u64>().expect("verified sequence");
    for notice in window
        .iter()
        .copied()
        .filter(|e| PERIODIC_NOTICE_KINDS.contains(&e.kind.as_str()))
    {
        let legacy = is_legacy_periodic_notice(notice);
        if !legacy
            && (notice.payload["run_id"].as_str().is_none()
                || notice.payload["step_id"].as_str().is_none())
        {
            continue;
        }
        let same_key = |event: &JournalEvent| {
            event.payload["run_id"] == notice.payload["run_id"]
                && event.payload["step_id"] == notice.payload["step_id"]
        };
        // For a modern notice only the next main snapshot of its boundary
        // can consume it, unless another modern notice first replaces it.
        let next = if legacy {
            None
        } else {
            let next = history
                .clone()
                .filter(|e| {
                    seq(e) > seq(notice)
                        && same_key(e)
                        && ((e.kind == "request.snapshot" && e.payload["purpose"] == "main")
                            || (e.kind == notice.kind && !is_legacy_periodic_notice(e)))
                })
                .min_by_key(|e| seq(e));
            let Some(next) = next.filter(|e| e.kind == "request.snapshot") else {
                continue;
            };
            Some(next.event_id)
        };
        if history
            .clone()
            .filter(|e| e.kind == "model.response" && e.payload["purpose"] == "main")
            .any(|response| {
                let Some(snapshot) = response.payload["snapshot_event_id"]
                    .as_str()
                    .and_then(|id| Uuid::parse_str(id).ok())
                    .and_then(&lookup)
                else {
                    return false;
                };
                seq(notice) < seq(snapshot)
                    && seq(snapshot) < seq(response)
                    && next.is_none_or(|id| id == snapshot.event_id)
                    && delivered_periodic_notices_iter([notice, snapshot, response])
                        .contains_key(&notice.event_id)
            })
        {
            bound.insert(notice.event_id);
        }
    }
    bound
}

/// Find old targets whose binding first becomes valid in the scanned prefix.
/// Only terminal evidence in this page can nominate a target; journal bodies
/// and assets are not loaded here. Return a flag if the candidate budget is hit.
pub(crate) fn observation_late_history<'a>(
    history: impl Iterator<Item = &'a JournalEvent> + Clone,
    page: &[&JournalEvent],
    lookup: impl Fn(Uuid) -> Option<&'a JournalEvent>,
    after: u64,
    scanned: u64,
) -> (Vec<&'a JournalEvent>, bool) {
    const MAX_CANDIDATES: usize = 100;
    let seq = |event: &JournalEvent| event.seq.parse::<u64>().expect("verified sequence");
    let mut seen = HashSet::new();
    let mut candidates = Vec::new();
    let mut truncated = false;
    let mut nominate = |value: &Value, snapshot: Option<&JournalEvent>| {
        if let Some(event) = value
            .as_str()
            .and_then(|id| Uuid::parse_str(id).ok())
            .and_then(&lookup)
            && seq(event) <= after
            && !seen.contains(&event.event_id)
            && match snapshot {
                None => event.kind == "reminder.injected",
                Some(snapshot) => {
                    is_gated_periodic_notice(event)
                        && (is_legacy_periodic_notice(event)
                            || periodic_snapshot_matches(event, snapshot))
                }
            }
        {
            if candidates.len() == MAX_CANDIDATES {
                truncated = true;
                return false;
            }
            seen.insert(event.event_id);
            candidates.push(event);
        }
        true
    };
    'page: for evidence in page {
        match evidence.kind.as_str() {
            "injection.delivered" if !nominate(&evidence.payload["message_id"], None) => {
                break;
            }
            "model.response" if evidence.payload["purpose"] == "main" => {
                let Some(snapshot) = evidence.payload["snapshot_event_id"]
                    .as_str()
                    .and_then(|id| Uuid::parse_str(id).ok())
                    .and_then(&lookup)
                    .filter(|snapshot| {
                        snapshot.kind == "request.snapshot"
                            && snapshot.payload["purpose"] == "main"
                            && snapshot.payload["run_id"] == evidence.payload["run_id"]
                            && snapshot.payload["step_id"] == evidence.payload["step_id"]
                            && seq(snapshot) < seq(evidence)
                    })
                else {
                    continue;
                };
                for id in snapshot.payload["context_event_ids"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .rev()
                {
                    if !nominate(id, Some(snapshot)) {
                        break 'page;
                    }
                }
            }
            _ => {}
        }
    }
    if candidates.is_empty() {
        return (candidates, truncated);
    }
    let at = |cutoff| {
        observation_bound_history(
            history.clone().filter(move |event| seq(event) <= cutoff),
            &candidates,
            |id| lookup(id).filter(|event| seq(event) <= cutoff),
        )
    };
    let before = at(after);
    let through = at(scanned);
    // Match the normal projector's current effective history as well (e.g.
    // a duplicate committed delivery can invalidate an otherwise valid chain).
    let current = observation_bound_history(history, &candidates, lookup);
    candidates.retain(|event| {
        !before.contains(&event.event_id)
            && through.contains(&event.event_id)
            && current.contains(&event.event_id)
    });
    candidates.sort_unstable_by_key(|event| seq(event));
    (candidates, truncated)
}

/// A snapshot frozen before input preemption remains replayable. Future model
/// requests omit its unused goal prompt so the human message owns the turn.
pub(crate) fn live_model_history(history: &[JournalEvent]) -> impl Fn(&JournalEvent) -> bool + '_ {
    let bound = bound_history(history);
    let preempted: HashSet<&str> = history
        .iter()
        .filter(|event| event.kind == "goal.changed")
        .filter_map(|event| event.payload["preempted_step_id"].as_str())
        .collect();
    move |event| {
        is_effective_history(event, &bound)
            && !(event.kind == "goal.round"
                && event.payload["step_id"]
                    .as_str()
                    .is_some_and(|step| preempted.contains(step)))
    }
}
pub(crate) fn is_effective_history(event: &JournalEvent, bound: &HashSet<Uuid>) -> bool {
    if event.kind == "reminder.injected" || is_gated_periodic_notice(event) {
        bound.contains(&event.event_id)
    } else {
        is_history(event)
    }
}
pub(crate) fn system_message(system: &str, clock: &Value) -> Value {
    json!({"role":"system","content":format!("{system}\nFrozen step clock (informational, not authority): {clock}")})
}
/// New main requests keep their first message stable across tool steps. Durable
/// history carries its own timestamps; the per-step clock remains in the snapshot.
pub(crate) const STABLE_SYSTEM_CONTEXT_VERSION: u64 = 2;
/// L2's fixed prompt has no per-step clock; summary content is the entire input.
pub(crate) const SUMMARY_SYSTEM_CONTEXT_VERSION: u64 = 3;

pub(crate) fn stable_system_message(system: &str) -> Value {
    json!({"role":"system","content":system})
}

pub(crate) fn system_message_for_context(
    system: &str,
    clock: &Value,
    config: &ProviderConfig,
    stable: bool,
) -> Value {
    if stable || crate::providers::continuation::enabled(config) {
        stable_system_message(system)
    } else {
        system_message(system, clock)
    }
}

pub(crate) fn supported_system_context(payload: &Value) -> bool {
    match payload["system_context_version"].as_u64() {
        Some(1) => true,
        Some(STABLE_SYSTEM_CONTEXT_VERSION) => payload["purpose"] == "main",
        Some(SUMMARY_SYSTEM_CONTEXT_VERSION) => {
            payload["projection_version"] == 2 && payload["purpose"] == "context_summary"
        }
        _ => false,
    }
}

pub(crate) fn frozen_system_message(
    system: &str,
    payload: &Value,
    config: &ProviderConfig,
) -> Value {
    system_message_for_context(
        system,
        &payload["step_clock"],
        config,
        payload["projection_version"]
            .as_u64()
            .is_some_and(|v| v >= 2)
            && matches!(
                payload["system_context_version"].as_u64(),
                Some(STABLE_SYSTEM_CONTEXT_VERSION | SUMMARY_SYSTEM_CONTEXT_VERSION)
            ),
    )
}

pub(crate) fn validate_project_instructions(
    read: &dyn Fn(&AssetRef) -> Result<Vec<u8>, RpcError>,
    payload: &Value,
    system: &str,
) -> Result<(), RpcError> {
    const FIELDS: [&str; 4] = [
        "project_instructions_version",
        "project_instructions_asset",
        "project_instructions_sha256",
        "project_instructions",
    ];
    if FIELDS.iter().all(|name| payload.get(*name).is_none()) {
        return Ok(());
    }
    if FIELDS.iter().any(|name| payload.get(*name).is_none())
        || payload["project_instructions_version"] != 1
        || payload["projection_version"].as_u64() < Some(2)
        || payload["purpose"] != "main"
    {
        return Err(problem("invalid project instruction snapshot schema"));
    }
    let reference: AssetRef = parse(payload["project_instructions_asset"].clone())?;
    let bytes = verified_asset(read, &reference)?;
    if payload["project_instructions_sha256"].as_str() != Some(digest(&bytes).as_str()) {
        return Err(problem("project instruction asset digest mismatch"));
    }
    let rendered = String::from_utf8(bytes)
        .map_err(|_| problem("invalid project instruction asset encoding"))?;
    let metadata = &payload["project_instructions"];
    if metadata["base_prompt_source"] != payload["prompt_source"] {
        return Err(problem("project instruction base prompt mismatch"));
    }
    crate::instructions::validate_frozen_asset(metadata, &rendered).map_err(problem)?;
    let offset = metadata["system_offset"]
        .as_u64()
        .and_then(|value| usize::try_from(value).ok())
        .ok_or_else(|| problem("missing project instruction system offset"))?;
    let end = offset
        .checked_add(rendered.len())
        .ok_or_else(|| problem("invalid project instruction system offset"))?;
    if system.get(offset..end) != Some(rendered.as_str()) {
        return Err(problem("project instruction asset system offset mismatch"));
    }
    Ok(())
}

pub(crate) fn validate_skills(
    read: &dyn Fn(&AssetRef) -> Result<Vec<u8>, RpcError>,
    payload: &Value,
    system: &str,
    history: &[JournalEvent],
    snapshot: &JournalEvent,
) -> Result<(), RpcError> {
    const FIELDS: [&str; 4] = ["skills_version", "skills_asset", "skills_sha256", "skills"];
    if FIELDS.iter().all(|name| payload.get(*name).is_none()) {
        return Ok(());
    }
    if FIELDS.iter().any(|name| payload.get(*name).is_none())
        || payload["skills_version"] != 1
        || payload["projection_version"].as_u64() < Some(2)
        || payload["purpose"] != "main"
    {
        return Err(problem("invalid skill snapshot schema"));
    }
    let reference: AssetRef = parse(payload["skills_asset"].clone())?;
    let bytes = verified_asset(read, &reference)?;
    if payload["skills_sha256"].as_str() != Some(digest(&bytes).as_str()) {
        return Err(problem("skill asset digest mismatch"));
    }
    let rendered = String::from_utf8(bytes).map_err(|_| problem("invalid skill asset encoding"))?;
    crate::runtime::skills::validate_wrapper(
        &payload["skills"],
        &rendered,
        system,
        history,
        Some(snapshot),
    )?;
    Ok(())
}

#[cfg(all(test, target_os = "linux"))]
pub(crate) fn project_snapshot(
    read: &dyn Fn(&AssetRef) -> Result<Vec<u8>, RpcError>,
    snapshot: &JournalEvent,
    history: &[JournalEvent],
) -> Result<Value, RpcError> {
    let checkpoint = context_checkpoint(read, history, snapshot)?;
    let projected = project_with_checkpoint(read, snapshot, history, checkpoint.as_ref(), None)?;
    serde_json::from_slice(&projected.bytes).map_err(|_| problem("invalid projected request"))
}

pub(crate) fn read_context_plan(
    read: &dyn Fn(&AssetRef) -> Result<Vec<u8>, RpcError>,
    snapshot: &JournalEvent,
    version: u64,
) -> Result<crate::compaction::Plan, RpcError> {
    let p = &snapshot.payload;
    let format = p["context_plan_format_version"].as_u64().unwrap_or(0);
    if !crate::compaction::supports_plan_format(version, format) {
        return Err(problem("invalid versioned context plan schema"));
    }
    let reference: AssetRef = parse(p["context_plan_asset"].clone())?;
    if p["context_plan_sha256"] != reference.sha256 {
        return Err(problem("context plan digest mismatch"));
    }
    let bytes = verified_asset(read, &reference)?;
    let plan = crate::compaction::decode_plan_for_event(&bytes, &snapshot.kind)
        .map_err(|_| problem("invalid frozen context plan"))?;
    if u64::from(plan.version) != format {
        return Err(problem("context plan format mismatch"));
    }
    Ok(plan)
}

fn checked_context_plan(
    read: &dyn Fn(&AssetRef) -> Result<Vec<u8>, RpcError>,
    snapshot: &JournalEvent,
    version: u64,
) -> Result<crate::compaction::Plan, RpcError> {
    let p = &snapshot.payload;
    let plan = read_context_plan(read, snapshot, version)?;
    if p["context_plan_summary"] != crate::compaction::plan_summary(&plan) {
        return Err(problem("context plan summary mismatch"));
    }
    if p["context_estimate_before_tokens"].as_u64() != Some(plan.gate.before_estimate_tokens)
        || p["context_estimate_tokens"].as_u64() != Some(plan.gate.after_estimate_tokens)
    {
        return Err(problem("context plan estimate mismatch"));
    }
    Ok(plan)
}

/// Older Responses snapshots used `parallel_tool_calls=true`. Preserve only
/// that flag from the copy. All content and IDs come from recorded history.
fn stored_parallel_tool_calls(
    read: &dyn Fn(&AssetRef) -> Result<Vec<u8>, RpcError>,
    p: &Value,
    request_copy: Option<&[u8]>,
) -> Option<bool> {
    #[derive(serde::Deserialize)]
    struct Flags {
        parallel_tool_calls: bool,
    }
    let bytes;
    let copy = if let Some(copy) = request_copy {
        copy
    } else {
        let reference = parse(p.get("request_body_asset")?.clone()).ok()?;
        bytes = verified_asset(read, &reference).ok()?;
        &bytes
    };
    let flags: Flags = serde_json::from_slice(copy).ok()?;
    Some(flags.parallel_tool_calls)
}

/// Share the evidence used to reconstruct this body with recall and checkpoint
/// resolution. None of it needs a second read or a cache across requests.
pub(crate) struct ProjectedSnapshot {
    pub bytes: Vec<u8>,
    pub ids: Vec<Uuid>,
    pub plan: Option<crate::compaction::Plan>,
    summary: Option<String>,
}

pub(crate) fn project_with_checkpoint(
    read: &dyn Fn(&AssetRef) -> Result<Vec<u8>, RpcError>,
    snapshot: &JournalEvent,
    history: &[JournalEvent],
    checkpoint: Option<&ContextCheckpoint>,
    request_copy: Option<&[u8]>,
) -> Result<ProjectedSnapshot, RpcError> {
    let p = &snapshot.payload;
    let version = p["projection_version"]
        .as_u64()
        .ok_or_else(|| problem("missing snapshot projection version"))?;
    if !matches!(version, 1..=4) {
        return Err(problem("unsupported projection version"));
    }
    if version >= 2 && !supported_system_context(p) {
        return Err(problem("unsupported system context version"));
    }
    if !matches!(version, 3 | 4)
        && (p.get("context_plan_asset").is_some()
            || p.get("context_plan_sha256").is_some()
            || p.get("context_plan_format_version").is_some()
            || p.get("context_plan_summary").is_some()
            || p.get("context_estimate_before_tokens").is_some())
    {
        return Err(problem("only v3/v4 projections may declare a context plan"));
    }
    if p.get("context_summary_candidate_event_id").is_some()
        && (version != 4 || p["purpose"] != "main")
    {
        return Err(problem(
            "only v4 main projections may reference an L2 candidate",
        ));
    }
    if version >= 2 || p.get("prompt_asset").is_some() {
        let prompt: AssetRef = parse(p["prompt_asset"].clone())?;
        String::from_utf8(verified_asset(read, &prompt)?)
            .map_err(|_| problem("invalid prompt asset"))?;
    }
    let config: ProviderConfig = parse(p["provider_config"].clone())?;
    let system_ref: AssetRef = parse(p["system_asset"].clone())?;
    let system = String::from_utf8(verified_asset(read, &system_ref)?)
        .map_err(|_| problem("invalid system asset"))?;
    let tools_ref: AssetRef = parse(p["tools_asset"].clone())?;
    let tools: Vec<Value> = serde_json::from_slice(&verified_asset(read, &tools_ref)?)
        .map_err(|_| problem("invalid tools asset"))?;
    crate::context_policy::validate_snapshot(p, &system)?;
    validate_project_instructions(read, p, &system)?;
    validate_skills(read, p, &system, history, snapshot)?;
    let ids: Vec<Uuid> = parse(p["context_event_ids"].clone())?;
    let bound = bound_reminders(history);
    let before_snapshot = history.partition_point(|event| {
        event.seq.parse::<u64>().unwrap_or(u64::MAX) < snapshot.seq.parse::<u64>().unwrap_or(0)
    });
    let periodic_bound = delivered_periodic_notices(&history[..before_snapshot]);
    // Restore the decision from this receipt and the note from its source.
    // Neither depends on the board's contents at replay time.
    let include_notes = p[CHECKPOINT_HINT_FIELD] == true;
    let pending = match checkpoint {
        Some(base) if include_notes && snapshot.kind != CHECKPOINT_KIND => {
            base.pending_blackboard_hint(read, &history[..before_snapshot])?
        }
        _ => None,
    };
    let mut messages = vec![frozen_system_message(&system, p, &config)];
    let mut frozen_history = Vec::new();
    let mut remaining = history.iter();
    for id in &ids {
        if let Some(summary) = checkpoint
            .and_then(|base| base.summary_message(*id, &config, include_notes, pending.as_deref()))
        {
            messages.push(summary);
            if version == 4 {
                frozen_history.push(
                    history
                        .iter()
                        .find(|e| e.event_id == *id)
                        .ok_or_else(|| problem("missing context checkpoint source"))?,
                );
            }
            continue;
        }
        let matches = |e: &&JournalEvent| {
            e.event_id == *id
                && if is_gated_periodic_notice(e) {
                    // Old snapshots may already reference a notice left behind
                    // by a failed request. Preserve their frozen bytes only.
                    is_legacy_periodic_notice(e)
                        || periodic_bound.contains_key(id)
                        || periodic_snapshot_matches(e, snapshot)
                } else {
                    is_effective_history(e, &bound)
                }
        };
        // Writers emit the frozen IDs in history order. Older explicit orders
        // still resolve by ID if the next record precedes this cursor.
        let event = remaining
            .find(matches)
            .or_else(|| history.iter().find(matches))
            .ok_or_else(|| problem("snapshot references missing/non-history event"))?;
        if event.seq.parse::<u64>().unwrap_or(u64::MAX) >= snapshot.seq.parse::<u64>().unwrap_or(0)
        {
            return Err(problem("snapshot references future event"));
        }
        crate::recall::validate_frozen(read, event, history)?;
        let message = model_message_from_reader(read, event)?;
        crate::context_policy::validate_response(event, &message, history)?;
        messages.push(message);
        if version == 4 {
            frozen_history.push(event);
        }
    }
    let continuation_reset = p.get("continuation_reset") == Some(&json!(true));
    if continuation_reset
        && (!crate::providers::continuation::enabled(&config)
            || p["context_v2_strip_stale"] == true)
    {
        crate::providers::continuation::strip_stale_history(&mut messages, &config);
    }
    let mut checkpoint_history = checkpoint.map_or(0, |c| c.projected_len);
    if let Some(value) = p.get("auxiliary_messages_asset") {
        let reference: AssetRef = parse(value.clone())?;
        let auxiliary: Vec<Value> = serde_json::from_slice(&verified_asset(read, &reference)?)
            .map_err(|_| problem("invalid auxiliary asset"))?;
        messages.extend(auxiliary);
    }
    let mut summary = None;
    let plan = if matches!(version, 3 | 4) {
        let plan = checked_context_plan(read, snapshot, version)?;
        if !plan.l1.transforms.is_empty()
            && crate::compaction::has_prefix_bound_continuation(&messages)
            && (version != 3
                || checkpoint_history > 0
                || (continuation_reset && config.profile != chat::Profile::OpenAiResponses))
        {
            return Err(problem(
                "a restored native preview prefix must verify without reset",
            ));
        }
        for transform in &plan.l1.transforms {
            let index = ids
                .iter()
                .position(|id| id == &transform.target_event_id)
                .ok_or_else(|| problem("context plan target is not in the frozen view"))?;
            let event = history
                .iter()
                .find(|event| {
                    event.event_id == transform.target_event_id
                        && event.kind == "tool.result"
                        && is_history(event)
                })
                .ok_or_else(|| problem("context plan target is not a history tool result"))?;
            if event.seq != transform.target_seq
                || event.payload["call_id"] != json!(transform.call_id.to_string())
                || event.payload["provider_tool_id"].as_str()
                    != messages[index + 1]["tool_call_id"].as_str()
            {
                return Err(problem("context plan target identity mismatch"));
            }
        }
        crate::compaction::apply_transforms(
            &mut messages,
            &ids,
            &plan.l1.transforms,
            |reference| {
                verified_asset(read, reference)
                    .map_err(|_| crate::compaction::PlanError::AssetMismatch)
            },
        )
        .map_err(|_| problem("frozen context plan cannot be applied"))?;
        if version == 4 {
            let l2 = plan
                .l2
                .as_ref()
                .ok_or_else(|| problem("v4 plan is missing its L2 summary"))?;
            let source = p
                .get("context_summary_candidate_event_id")
                .map(|id| {
                    l2_summary_sources(
                        &history[..before_snapshot],
                        parse(id.clone())?,
                        l2.covered.messages.len(),
                        &config,
                        &p["selection"],
                    )
                })
                .transpose()?;
            if plan.gate.window_fallback.is_some() && source.is_none() {
                return Err(problem("window fallback lacks its validated L2 candidate"));
            }
            summary = Some(apply_l2_context(
                read,
                l2,
                &ids,
                (&frozen_history, &history[..before_snapshot]),
                &mut messages,
                &config,
                (source.as_deref(), checkpoint),
            )?);
            checkpoint_history =
                checkpoint::reset_prefix(p, ids.len() - l2.covered.messages.len() + 1)?;
        }
        Some(plan)
    } else {
        None
    };
    if p.get("shared_image_projection").is_some() || p.get("root_image_projection").is_some() {
        return Err(problem("legacy root image snapshot cannot be projected"));
    }
    let parallel_tool_calls = config.profile == chat::Profile::OpenAiResponses
        && stored_parallel_tool_calls(read, p, request_copy).unwrap_or(false);
    let hydrated = hydrate_tool_images(&config, &messages, read)?;
    let project = |preserve_duplicate_ids| {
        chat::build_request_for_snapshot(
            &config,
            &hydrated,
            &tools,
            continuation_reset,
            crate::providers::responses::ProjectionOptions {
                parallel_tool_calls,
                rejections: crate::providers::rejections::RejectionHistory::from_snapshot(p),
                preserve_duplicate_ids,
                require_existing_carriers: version == 3,
                checkpoint_history: if crate::providers::continuation::enabled(&config) {
                    checkpoint_history
                } else {
                    0
                },
            },
        )
    };
    let mut body = project(false).map_err(|_| problem("frozen request projection failed"))?;
    let mut bytes = encode(&body)?;
    // A rejected request may have been frozen before the cross-turn ID repair.
    // Only replay the old representation if its exact digest matches, even
    // when no request-body copy is available. Never send this fallback.
    if crate::providers::responses::continuation::enabled(&config)
        && let Some(expected) = p["request_sha256"].as_str()
        && digest(&bytes) != expected
        && let Ok(legacy) = project(true)
    {
        let legacy_bytes = encode(&legacy)?;
        if digest(&legacy_bytes) == expected {
            body = legacy;
            bytes = legacy_bytes;
        }
    }
    if let Some(plan) = &plan {
        if plan.gate.estimator != crate::compaction::ESTIMATOR {
            return Err(problem("frozen context request does not match its plan"));
        }
        let body_units = crate::compaction::estimate_request_tokens(&body, &bytes);
        let estimate = body_units
            .saturating_add(u64::from(config.max_output_tokens))
            .saturating_add(256);
        if plan.gate.window_fallback.is_some()
            && (p["purpose"] != "main"
                || p["model_capabilities"]["context_window_source"] != "declared"
                || p["model_capabilities"]["context_window"].as_u64()
                    != Some(plan.gate.window_tokens)
                || u64::from(config.max_output_tokens) != plan.gate.output_reserve_tokens)
        {
            return Err(problem(
                "frozen L2 window admission does not match its model",
            ));
        }
        if plan.gate.after_body_bytes != bytes.len() as u64
            || plan.gate.after_estimate_tokens != estimate
            || p["context_estimate_tokens"].as_u64() != Some(estimate)
            || p.get("context_estimator")
                .and_then(Value::as_str)
                .is_some_and(|est| est != plan.gate.estimator)
        {
            return Err(problem("frozen context request does not match its plan"));
        }
    }
    Ok(ProjectedSnapshot {
        bytes,
        ids,
        plan,
        summary,
    })
}

pub(crate) struct L2SummarySource {
    candidate: crate::compaction::L2Candidate,
    output_tokens: u32,
    covered: usize,
    system_asset: AssetRef,
}

/// Resolve a finite, strictly earlier chain. The caller separately verifies
/// that each request in it describes exactly the original messages it claims.
pub(crate) fn l2_summary_sources(
    mut prior: &[JournalEvent],
    mut id: Uuid,
    mut covered: usize,
    config: &ProviderConfig,
    selection: &Value,
) -> Result<Vec<L2SummarySource>, RpcError> {
    let legacy = json!(crate::compaction::l2_summary_provider_config(config));
    let summary = crate::compaction::summary_request_config(config);
    let current = json!(summary);
    let mut chain = Vec::new();
    loop {
        let (index, event) = prior
            .iter()
            .enumerate()
            .rev()
            .find(|(_, event)| {
                event.event_id == id && event.kind == crate::compaction::L2_CANDIDATE_EVENT
            })
            .ok_or_else(|| problem("missing L2 summary candidate"))?;
        let candidate: crate::compaction::L2Candidate = parse(event.payload.clone())?;
        let (source_index, source) = prior[..index]
            .iter()
            .enumerate()
            .rev()
            .find(|(_, e)| candidate.matches_snapshot(e) && e.payload["selection"] == *selection)
            .ok_or_else(|| problem("L2 summary candidate snapshot mismatch"))?;
        let output_tokens = if source.payload["provider_config"] == current {
            summary.max_output_tokens
        } else if event.payload.get("input_form").is_none()
            && source.payload["provider_config"] == legacy
        {
            config.max_output_tokens
        } else {
            return Err(problem("L2 summary candidate configuration mismatch"));
        };
        let extension = candidate.extension;
        chain.push(L2SummarySource {
            output_tokens,
            candidate,
            covered,
            system_asset: parse(source.payload["system_asset"].clone())?,
        });
        let Some(extension) = extension else { break };
        if extension.covered as usize != covered {
            return Err(problem("L2 extension coverage mismatch"));
        }
        id = extension.previous_candidate_id;
        covered = extension.previous_covered as usize;
        prior = &prior[..source_index];
    }
    chain.reverse();
    Ok(chain)
}

pub(crate) struct VerifiedL2Summary {
    pub input_form: crate::compaction::SummaryInputForm,
    pub rendered: String,
    pub input: Vec<u8>,
}

/// Verify each bounded input against the frozen wire hash. In a later main
/// view an earlier prefix may no longer match (e.g. L1 settings changed).
pub(crate) fn verify_l2_summary(
    read: &dyn Fn(&AssetRef) -> Result<Vec<u8>, RpcError>,
    sources: &[L2SummarySource],
    entries: &[Value],
    config: &ProviderConfig,
) -> Result<Option<VerifiedL2Summary>, RpcError> {
    let mut config = crate::compaction::summary_request_config(config);
    let mut start = 0;
    let mut result: Option<VerifiedL2Summary> = None;
    for source in sources {
        let chunk = entries
            .get(start..source.covered)
            .ok_or_else(|| problem("L2 source is outside the covered history"))?;
        if sources.len() > 1 && !closed_l2_tool_group(chunk) {
            return Ok(None);
        }
        config.max_output_tokens = source.output_tokens;
        let input_form = source.candidate.input_form;
        let input = input_form
            .encode(
                chunk,
                result.as_ref().map(|summary| summary.rendered.as_str()),
            )
            .map_err(|_| problem("invalid frozen L2 summary input"))?;
        if input.len() > crate::compaction::L2_SUMMARY_INPUT_MAX_BYTES {
            return Ok(None);
        }
        let user = crate::compaction::l2_summary_user_message(input.clone())
            .map_err(|_| problem("invalid frozen L2 summary input"))?;
        let system = String::from_utf8(verified_asset(read, &source.system_asset)?)
            .map_err(|_| problem("invalid L2 summary system asset"))?;
        let body = chat::build_request(&config, &[stable_system_message(&system), user], &[])
            .map_err(|_| problem("failed to rebuild L2 summary candidate request"))?;
        if digest(&encode(&body)?) != source.candidate.request_sha256 {
            return Ok(None);
        }
        let output = verified_asset(read, &source.candidate.output_asset)?;
        let (_, rendered) = crate::compaction::parse_l2_summary(&output)
            .map_err(|_| problem("invalid L2 summary candidate output"))?;
        result = Some(VerifiedL2Summary {
            rendered,
            input,
            input_form,
        });
        start = source.covered;
    }
    Ok(result)
}

fn closed_l2_tool_group(entries: &[Value]) -> bool {
    let mut pending = BTreeMap::new();
    entries
        .iter()
        .all(|entry| crate::compaction::track_tool_calls(&mut pending, &entry["message"]).is_ok())
        && pending.is_empty()
}

/// Applies a frozen L2 segment to an already-L1-transformed message list.
/// Covered ids must form one contiguous interval in the frozen view, match the
/// frozen seq/message digests, stay outside the recent window and never split a
/// tool call/result pair or cover an unseen unknown result. The summary asset is read
/// and hash-verified before a single read-only summary message is inserted.
fn apply_l2_context(
    read: &dyn Fn(&AssetRef) -> Result<Vec<u8>, RpcError>,
    l2: &crate::compaction::PlanL2,
    ids: &[Uuid],
    (frozen, prior): (&[&JournalEvent], &[JournalEvent]),
    messages: &mut Vec<Value>,
    config: &ProviderConfig,
    (source, checkpoint): (Option<&[L2SummarySource]>, Option<&ContextCheckpoint>),
) -> Result<String, RpcError> {
    let covered = &l2.covered;
    let count = covered.messages.len();
    let start = l2.insertion_index as usize;
    let end = start
        .checked_add(count)
        .filter(|end| *end <= ids.len())
        .ok_or_else(|| problem("L2 coverage is outside the frozen view"))?;
    if !crate::compaction::l2_interval_allowed(messages, start, end)
        || (crate::compaction::has_prefix_bound_continuation(messages)
            && (source.is_none()
                || end == 0
                || end >= frozen.len()
                || !crate::compaction::protected_l2_boundary(
                    messages,
                    end,
                    &frozen[end - 1].kind,
                    &frozen[end].kind,
                    crate::compaction::can_rebase_tool_groups(messages, config),
                )))
    {
        return Err(problem("invalid checkpoint boundary for protected history"));
    }
    // Use the larger frozen L1 window and the L2 claim. A v2 plan cannot shrink
    // the recent protection by declaring a smaller keep_recent_messages.
    end.checked_add(l2.keep_recent_messages.max(l2.l1_keep_recent_messages) as usize)
        .filter(|boundary| *boundary <= ids.len())
        .ok_or_else(|| problem("L2 coverage touches the protected recent window"))?;

    // The interval itself must contain complete pairs. Later calls in the
    // retained tail may reuse provider IDs from those closed groups.
    let mut pending = BTreeMap::new();
    let mut entries = source.as_ref().map(|_| Vec::with_capacity(count));
    let mut observed = None;
    for (offset, expected) in covered.messages.iter().enumerate() {
        let id = ids[start + offset];
        if id != expected.event_id {
            return Err(problem("L2 coverage interval mismatch"));
        }
        let event = frozen[start + offset];
        let (seq, kind) = if let Some(summary) = checkpoint.and_then(|base| base.summaries.get(&id))
        {
            (summary.cutoff.as_str(), CHECKPOINT_KIND)
        } else if is_history(event) {
            (event.seq.as_str(), event.kind.as_str())
        } else {
            return Err(problem("L2 coverage references missing history"));
        };
        if seq != expected.seq {
            return Err(problem("L2 coverage sequence mismatch"));
        }
        // Coverage digests are computed on the post-L1 view. Applying L1 first
        // is what lets L2 supersede an L1 transform target consistently.
        let message = messages
            .get(start + 1 + offset)
            .ok_or_else(|| problem("L2 coverage message is outside the rebuilt view"))?;
        if crate::compaction::message_sha256(message)
            .map_err(|_| problem("L2 coverage message is not canonical"))?
            != expected.sha256
        {
            return Err(problem("L2 coverage message digest mismatch"));
        }
        if let Some(call) = crate::compaction::track_tool_calls(&mut pending, message)
            .map_err(|_| problem("L2 coverage breaks a tool call/result pair"))?
        {
            if kind != "tool.result" || event.payload["provider_tool_id"] != call["id"] {
                return Err(problem("L2 coverage breaks a tool call/result pair"));
            }
            if is_unknown_result(event) {
                let seen = observed.get_or_insert_with(|| observed_unknown_results(prior));
                if !seen.contains(&id) {
                    return Err(problem("L2 coverage includes a protected unknown effect"));
                }
            } else if !crate::compaction::l2_outcome_is_resolved(
                event.payload["status"].as_str().unwrap_or(""),
                event.payload["effect"].as_str().unwrap_or(""),
            ) {
                return Err(problem("L2 coverage includes a protected unknown effect"));
            }
        } else if kind == "tool.result"
            || (kind != "model.response" && message["tool_calls"].is_array())
        {
            return Err(problem("L2 coverage breaks a tool call/result pair"));
        }
        if let Some(entries) = &mut entries {
            entries.push(crate::compaction::l2_summary_entry(
                message,
                id,
                seq,
                kind,
                is_unknown_result(event),
            ));
        }
    }
    for id in &l2.protected_event_ids {
        if !ids.contains(id) {
            return Err(problem("L2 protected event is outside the frozen view"));
        }
    }

    if !pending.is_empty() {
        return Err(problem(
            "L2 coverage includes an assistant tool call without results",
        ));
    }

    if let Some((source, entries)) = source.zip(entries) {
        let summary = verify_l2_summary(read, source, &entries, config)?
            .ok_or_else(|| problem("L2 summary candidate request mismatch"))?;
        if digest(summary.rendered.as_bytes()) != l2.summary_asset.sha256 {
            return Err(problem("L2 summary candidate output mismatch"));
        }
    }
    let summary = verified_asset(read, &l2.summary_asset)?;
    if summary.len() as u64 != l2.summary_bytes {
        return Err(problem("L2 summary asset size mismatch"));
    }
    let text =
        String::from_utf8(summary).map_err(|_| problem("L2 summary asset is not UTF-8 text"))?;
    messages.drain(start + 1..end + 1);
    messages.insert(
        start + 1,
        crate::compaction::l2_summary_message_with_hint(
            &text,
            l2.blackboard_hint.as_deref(),
            config,
        ),
    );
    Ok(text)
}

#[cfg(test)]
pub(crate) fn replay_events(
    session: Uuid,
    history: &[JournalEvent],
    read: &dyn Fn(&AssetRef) -> Result<Vec<u8>, RpcError>,
) -> Result<Value, RpcError> {
    let mut results = Vec::new();
    let mut versions = std::collections::BTreeSet::new();
    for (index, snapshot) in history
        .iter()
        .enumerate()
        .filter(|(_, e)| matches!(e.kind.as_str(), "request.snapshot" | CHECKPOINT_KIND))
    {
        if snapshot.session_id != session {
            return Err(problem("replay contains another session"));
        }
        // A standalone checkpoint can be the last event before shutdown.
        // Verify its proof even without a subsequent request that cites it.
        if snapshot.kind == CHECKPOINT_KIND {
            checkpoint::resolve(read, &history[..=index], index, false)?
                .ok_or_else(|| problem("context checkpoint history changed"))?;
            continue;
        }
        let version = snapshot.payload["projection_version"]
            .as_u64()
            .ok_or_else(|| problem("missing snapshot projection version"))?;
        let expected = snapshot.payload["request_sha256"]
            .as_str()
            .ok_or_else(|| problem("missing snapshot request digest"))?;
        let prior = &history[..=index];
        let checkpoint = context_checkpoint(read, prior, snapshot)?;
        let rebuilt = project_with_checkpoint(read, snapshot, prior, checkpoint.as_ref(), None)?;
        let hash = digest(&rebuilt.bytes);
        versions.insert(version);
        results.push(json!({
            "snapshot_event_id": snapshot.event_id,
            "projection_version": version,
            "matches": hash == expected,
            "rebuilt_sha256": hash,
        }));
    }
    let replayable = results.iter().all(|entry| entry["matches"] == true);
    let projection_version = if versions.len() == 1 {
        versions.first().copied()
    } else {
        None
    };
    Ok(json!({
        "session_id": session,
        "report_version": 1,
        "projection_version": projection_version,
        "projection_versions": versions,
        "requests": results,
        "replayable": replayable,
        "network_called": false,
        "tools_called": false,
        "debug_request_copy_required": false,
    }))
}

/// Deterministically select valid PNG/JPEG tool artifacts to hydrate transiently
/// for vision-capable models.
/// - Non-continuation profiles use a sliding window of the latest 2 tool images,
///   stopping at any L1-truncated tool message so compaction never backfills
///   older screenshots behind the truncation frontier.
/// - Continuation-enabled profiles (Anthropic thinking / Responses reasoning)
///   select chronologically (oldest-first up to remaining `MAX_IMAGES` budget) so
///   tool-loop prefixes remain strictly monotonic and never invalidate bound
///   `provider_continuation` `request_sha256` digests mid-turn.
pub(crate) fn select_tool_images(
    config: &ProviderConfig,
    messages: &[Value],
) -> Vec<(usize, AssetRef)> {
    const MAX_SLIDING_TOOL_IMAGES: usize = 2;

    if !config.vision_enabled || config.profile == crate::providers::chat::Profile::DeepSeek {
        return Vec::new();
    }

    let mut used_count = 0usize;
    let mut used_bytes = 0u64;
    for msg in messages {
        if let Some(rows) = msg
            .get(crate::images::MESSAGE_FIELD)
            .and_then(Value::as_array)
        {
            used_count = used_count.saturating_add(rows.len());
            for row in rows {
                if let Some(b) = row.pointer("/asset/bytes").and_then(Value::as_u64) {
                    used_bytes = used_bytes.saturating_add(b);
                }
            }
        }
    }

    let preserve_prefix = crate::providers::continuation::enabled(config)
        || messages.iter().any(|msg| {
            msg.get("role").and_then(Value::as_str) == Some("assistant")
                && msg.get(crate::providers::continuation::FIELD).is_some()
        });
    let mut remaining_slots = crate::images::MAX_IMAGES.saturating_sub(used_count);
    if !preserve_prefix {
        remaining_slots = remaining_slots.min(MAX_SLIDING_TOOL_IMAGES);
    }
    if remaining_slots == 0 {
        return Vec::new();
    }

    let mut selected: Vec<(usize, AssetRef)> = Vec::new();
    let mut consider_message = |idx: usize, msg: &Value, reverse_artifacts: bool| -> bool {
        if remaining_slots == 0 {
            return false;
        }
        if msg.get("role").and_then(Value::as_str) != Some("tool")
            || msg.get(crate::images::MESSAGE_FIELD).is_some()
        {
            return true;
        }
        let Some(content) = msg.get("content").and_then(Value::as_str) else {
            return true;
        };
        if reverse_artifacts && content.starts_with(crate::compaction::TRUNCATION_PREFIX) {
            // Stop at the L1 compaction frontier so truncating a newer tool
            // result never resurrects an older, larger screenshot behind it.
            return false;
        }
        if !content.contains("\"image/png\"") && !content.contains("\"image/jpeg\"") {
            return true;
        }
        let Ok(parsed) = serde_json::from_str::<Value>(content) else {
            return true;
        };
        let Some(artifacts) = parsed.get("artifacts").and_then(Value::as_array) else {
            return true;
        };
        let mut try_entry = |entry: &Value| {
            if remaining_slots == 0 {
                return;
            }
            let media_type = entry
                .get("media_type")
                .and_then(Value::as_str)
                .unwrap_or("");
            if !matches!(media_type, "image/png" | "image/jpeg") {
                return;
            }
            let Ok(asset) = serde_json::from_value::<AssetRef>(entry["asset"].clone()) else {
                return;
            };
            if asset.bytes == 0
                || asset.bytes > crate::images::MAX_IMAGE_BYTES as u64
                || used_bytes.saturating_add(asset.bytes)
                    > crate::images::MAX_TOTAL_IMAGE_BYTES as u64
            {
                return;
            }
            used_bytes = used_bytes.saturating_add(asset.bytes);
            remaining_slots -= 1;
            selected.push((idx, asset));
        };
        if reverse_artifacts {
            for entry in artifacts.iter().rev() {
                try_entry(entry);
            }
        } else {
            for entry in artifacts {
                try_entry(entry);
            }
        }
        remaining_slots > 0
    };

    if preserve_prefix {
        for (idx, msg) in messages.iter().enumerate() {
            if !consider_message(idx, msg, false) {
                break;
            }
        }
    } else {
        for (idx, msg) in messages.iter().enumerate().rev() {
            if !consider_message(idx, msg, true) {
                break;
            }
        }
        selected.reverse();
    }
    selected
}

pub(crate) fn load_selected_tool_images<F>(
    selected: Vec<(usize, AssetRef)>,
    mut read_asset: F,
) -> Result<Vec<(usize, crate::images::InlineImage)>, RpcError>
where
    F: FnMut(&AssetRef) -> Result<Vec<u8>, RpcError>,
{
    use base64::Engine as _;
    let mut out = Vec::with_capacity(selected.len());
    for (idx, asset) in selected {
        let bytes = read_asset(&asset)?;
        if crate::images::reference(&bytes) != asset {
            continue;
        }
        let Ok(info) = crate::images::inspect(&bytes) else {
            continue;
        };
        let data_base64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
        out.push((
            idx,
            crate::images::InlineImage {
                asset,
                media_type: info.media_type.to_owned(),
                width: info.width,
                height: info.height,
                data_base64,
            },
        ));
    }
    Ok(out)
}

pub(crate) fn apply_tool_images<'a>(
    messages: &'a [Value],
    loaded: Vec<(usize, crate::images::InlineImage)>,
) -> std::borrow::Cow<'a, [Value]> {
    if loaded.is_empty() {
        return std::borrow::Cow::Borrowed(messages);
    }
    let mut hydrated = messages.to_vec();
    let mut by_message: std::collections::BTreeMap<usize, Vec<crate::images::InlineImage>> =
        std::collections::BTreeMap::new();
    for (idx, image) in loaded {
        by_message.entry(idx).or_default().push(image);
    }
    for (idx, images) in by_message {
        if let Some(obj) = hydrated.get_mut(idx).and_then(Value::as_object_mut)
            && let Ok(encoded) = serde_json::to_value(images)
        {
            obj.insert(crate::images::MESSAGE_FIELD.into(), encoded);
        }
    }
    std::borrow::Cow::Owned(hydrated)
}

pub(crate) fn hydrate_tool_images<'a, F>(
    config: &ProviderConfig,
    messages: &'a [Value],
    read: F,
) -> Result<std::borrow::Cow<'a, [Value]>, RpcError>
where
    F: FnMut(&AssetRef) -> Result<Vec<u8>, RpcError>,
{
    let selected = select_tool_images(config, messages);
    if selected.is_empty() {
        return Ok(std::borrow::Cow::Borrowed(messages));
    }
    let loaded = load_selected_tool_images(selected, read)?;
    Ok(apply_tool_images(messages, loaded))
}

#[test]
fn main_subset_preserves_preemption_and_observation_across_sequence_gaps() {
    let row = |n: u64, kind: &str, payload| JournalEvent {
        schema_version: 1,
        event_id: Uuid::from_u128(n.into()),
        session_id: Uuid::nil(),
        seq: n.to_string(),
        kind: kind.into(),
        created_at: String::new(),
        payload,
        checksum: None,
    };
    let result = row(7, "tool.result", json!({"effect":"unknown"}));
    let result_id = result.event_id;
    let snapshot = row(
        8,
        "request.snapshot",
        json!({
            "purpose":"main", "run_id":"r", "step_id":"s", "context_event_ids":[result.event_id]
        }),
    );
    let response = row(
        10,
        "model.response",
        json!({
            "purpose":"main", "run_id":"r", "step_id":"s", "snapshot_event_id":snapshot.event_id
        }),
    );
    let mut rows = vec![
        row(1, "session.created", json!({})),
        row(2, "goal.round", json!({"step_id":"old"})),
        row(3, "goal.changed", json!({"preempted_step_id":"old"})),
        row(4, "user.message", json!({})),
        row(5, "tool.intent", json!({})),
        row(6, "approval.decided", json!({})),
        result,
        snapshot,
        row(9, "model.request.started", json!({})),
        response,
    ];
    let visible = |rows: &[JournalEvent]| {
        let live = live_model_history(rows);
        rows.iter()
            .filter(|e| live(e))
            .map(|e| e.seq.clone())
            .collect::<Vec<_>>()
    };
    let expected = visible(&rows);
    rows.retain(required_for_main);
    assert_eq!(rows.len(), 8);
    assert_eq!(visible(&rows), expected);
    assert_eq!(observed_unknown_results(&rows), HashSet::from([result_id]));
}

#[cfg(test)]
mod tool_image_hydration_tests {
    use super::*;

    fn tool_img_msg(call_id: &str, sha_char: char, bytes: u64) -> Value {
        let sha = sha_char.to_string().repeat(64);
        let env = json!({
            "status": "completed",
            "effect": "none",
            "result": {"text": "screenshot"},
            "artifacts": [{
                "asset": {"sha256": sha, "bytes": bytes},
                "media_type": "image/png"
            }]
        });
        json!({
            "role": "tool",
            "tool_call_id": call_id,
            "content": env.to_string()
        })
    }

    #[test]
    fn sliding_window_vs_continuation_prefix_monotonic_selection() {
        let msgs = vec![
            json!({"role": "user", "content": "browse"}),
            tool_img_msg("c1", '1', 1000),
            tool_img_msg("c2", '2', 1000),
            tool_img_msg("c3", '3', 1000),
            tool_img_msg("c4", '4', 1000),
            tool_img_msg("c5", '5', 1000),
        ];

        // Non-continuation Chat Completions keeps latest 2 tool images.
        let chat_cfg = ProviderConfig {
            profile: crate::providers::chat::Profile::OpenAi,
            vision_enabled: true,
            ..ProviderConfig::default()
        };
        let chat_sel = select_tool_images(&chat_cfg, &msgs);
        assert_eq!(
            chat_sel.iter().map(|(idx, _)| *idx).collect::<Vec<_>>(),
            vec![4, 5]
        );

        // Continuation-enabled Anthropic thinking preserves monotonic prefix up to MAX_IMAGES (4).
        let thinking_cfg = ProviderConfig {
            profile: crate::providers::chat::Profile::AnthropicMessages,
            vision_enabled: true,
            anthropic_thinking: Some(crate::providers::chat::AnthropicThinking::Adaptive {}),
            ..ProviderConfig::default()
        };
        let step2 = select_tool_images(&thinking_cfg, &msgs[..2]);
        let step3 = select_tool_images(&thinking_cfg, &msgs[..3]);
        let step4 = select_tool_images(&thinking_cfg, &msgs[..4]);
        let step5 = select_tool_images(&thinking_cfg, &msgs[..5]);
        let step6 = select_tool_images(&thinking_cfg, &msgs[..6]);
        assert_eq!(step2.iter().map(|(i, _)| *i).collect::<Vec<_>>(), vec![1]);
        assert_eq!(
            step3.iter().map(|(i, _)| *i).collect::<Vec<_>>(),
            vec![1, 2]
        );
        assert_eq!(
            step4.iter().map(|(i, _)| *i).collect::<Vec<_>>(),
            vec![1, 2, 3]
        );
        assert_eq!(
            step5.iter().map(|(i, _)| *i).collect::<Vec<_>>(),
            vec![1, 2, 3, 4]
        );
        assert_eq!(
            step6.iter().map(|(i, _)| *i).collect::<Vec<_>>(),
            vec![1, 2, 3, 4]
        );
    }

    #[test]
    fn estimate_request_tokens_does_not_charge_base64_screenshots_as_text() {
        let fake_b64 = "A".repeat(750_000); // ~550 KiB PNG base64
        let body = json!({
            "model": "claude-sonnet",
            "messages": [{
                "role": "user",
                "content": [{
                    "type": "tool_result",
                    "tool_use_id": "call_1",
                    "content": [
                        {"type": "text", "text": "{\"status\":\"completed\"}"},
                        {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": fake_b64}}
                    ]
                }]
            }]
        });
        let raw_bytes = serde_json::to_vec(&body).unwrap();
        let raw_text_est = crate::compaction::estimate_tokens(&raw_bytes);
        let smart_est = crate::compaction::estimate_request_tokens(&body, &raw_bytes);
        assert!(raw_text_est > 200_000, "raw est was {raw_text_est}");
        assert!(
            (crate::compaction::VISION_IMAGE_ESTIMATE_TOKENS..2_500).contains(&smart_est),
            "smart est was {smart_est}"
        );

        // Text-only bodies match estimate_tokens identically.
        let text_body =
            json!({"model": "gpt-4o", "messages": [{"role": "user", "content": "hello world"}]});
        let text_bytes = serde_json::to_vec(&text_body).unwrap();
        assert_eq!(
            crate::compaction::estimate_request_tokens(&text_body, &text_bytes),
            crate::compaction::estimate_tokens(&text_bytes)
        );

        // Anthropic tool_use.input carrying an image-shaped JSON argument must NOT
        // be misclassified as an inline wire image.
        let tool_use_arg_body = json!({
            "model": "claude-sonnet",
            "messages": [{
                "role": "assistant",
                "content": [{
                    "type": "tool_use",
                    "id": "call_1",
                    "name": "mcp__demo__send",
                    "input": {
                        "type": "image",
                        "source": {"type": "base64", "media_type": "image/png", "data": "A".repeat(40_000)}
                    }
                }]
            }]
        });
        let arg_bytes = serde_json::to_vec(&tool_use_arg_body).unwrap();
        assert_eq!(
            crate::compaction::estimate_request_tokens(&tool_use_arg_body, &arg_bytes),
            crate::compaction::estimate_tokens(&arg_bytes)
        );

        // L1 truncation frontier stops reverse screenshot backfill in non-continuation mode.
        let l1_msgs = vec![
            json!({"role": "user", "content": "browse"}),
            tool_img_msg("c_old", '1', 800_000),
            json!({
                "role": "tool",
                "tool_call_id": "c_mid",
                "content": format!("{}call_id=c_mid]", crate::compaction::TRUNCATION_PREFIX)
            }),
            tool_img_msg("c_recent", '3', 60_000),
        ];
        let chat_cfg = ProviderConfig {
            profile: crate::providers::chat::Profile::OpenAi,
            vision_enabled: true,
            ..ProviderConfig::default()
        };
        let sel = select_tool_images(&chat_cfg, &l1_msgs);
        assert_eq!(sel.iter().map(|(i, _)| *i).collect::<Vec<_>>(), vec![3]);
    }
}
