//! Pure frozen-history reconstruction. No live runtime, execution or network access.
mod checkpoint;
pub(crate) use checkpoint::{
    CHECKPOINT_FIELD, CHECKPOINT_KIND, ContextCheckpoint, context_checkpoint, live_checkpoint,
};
pub(crate) mod shared_images;
use crate::journal::{AssetRef, JournalEvent};
use crate::providers::chat::{self, ProviderConfig};
use crate::wire::{CONFLICT, RpcError};
use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeSet, HashMap, HashSet};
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
    if event.kind == crate::progress::REMINDER_EVENT {
        crate::progress::validate_periodic_reminder(event, &message)?;
    }
    if event.kind == "kb.wrapup.reminder" {
        let _at = event.payload["injected_at"]
            .as_str()
            .filter(|at| !at.is_empty())
            .ok_or_else(|| problem("KB wrap-up timestamp missing"))?;
    }
    if event.kind == "goal.round" {
        let at = event.payload["injected_at"]
            .as_str()
            .ok_or_else(|| problem("goal round timestamp missing"))?;
        if crate::goal::event_goal(event)?.round_message(at)? != message {
            return Err(problem("frozen goal round rendering mismatch"));
        }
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
        let documents = if let Some(value) = p.get("documents") {
            if !versioned || origin_marker != Some("user") {
                return Err(problem("documents require a versioned direct user input"));
            }
            let documents: Vec<crate::document_uploads::InputDocument> = parse(value.clone())?;
            if documents.is_empty() {
                return Err(problem("explicit empty input documents"));
            }
            documents
        } else {
            Vec::new()
        };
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
            if p["rendering_version"] != 1 || p["timezone"] != "UTC" {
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
                    &source, created, injected, &original,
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
                    &source, created, injected, &original,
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
                    origin, created, injected, &original, &documents,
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
pub(crate) fn is_history(event: &JournalEvent) -> bool {
    if event.kind == crate::team::MODE_EVENT {
        return !event.payload["message"].is_null();
    }
    matches!(
        event.kind.as_str(),
        "user.message"
            | "reminder.injected"
            | crate::progress::REMINDER_EVENT
            | crate::context::CLOCK_NOTICE_EVENT
            | "kb.wrapup.reminder"
            | "goal.round"
            | "tool.result"
    ) || (event.kind == "model.response" && event.payload["purpose"] != "auto_approval")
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

const PERIODIC_NOTICE_KINDS: [&str; 2] = [
    crate::context::CLOCK_NOTICE_EVENT,
    crate::progress::REMINDER_EVENT,
];

fn is_legacy_periodic_notice(event: &JournalEvent) -> bool {
    event.payload.get("requires_binding").is_none() && event.payload.get("checkpoint").is_none()
}

fn is_gated_periodic_notice(event: &JournalEvent) -> bool {
    event.kind == crate::context::CLOCK_NOTICE_EVENT
        || (event.kind == crate::progress::REMINDER_EVENT && !is_legacy_periodic_notice(event))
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

        if reminder["rule_id"] == crate::storage::INTERVAL_RULE_ID {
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

pub(crate) fn validate_root_instructions(
    read: &dyn Fn(&AssetRef) -> Result<Vec<u8>, RpcError>,
    event: &JournalEvent,
    system: &str,
    history: &[JournalEvent],
) -> Result<(), RpcError> {
    let payload = &event.payload;
    const FIELDS: [&str; 4] = [
        "root_instructions_version",
        "root_instructions_asset",
        "root_instructions_sha256",
        "root_instructions_offset",
    ];
    if FIELDS.iter().all(|key| payload.get(*key).is_none()) {
        return Ok(());
    }
    if FIELDS.iter().any(|key| payload.get(*key).is_none())
        || payload["root_instructions_version"] != 1
        || payload["purpose"] != "main"
        || payload["projection_version"].as_u64() < Some(2)
    {
        return Err(problem("invalid attached-root instruction snapshot"));
    }
    let reference: AssetRef = parse(payload["root_instructions_asset"].clone())?;
    let bytes = verified_asset(read, &reference)?;
    if payload["root_instructions_sha256"].as_str() != Some(digest(&bytes).as_str()) {
        return Err(problem("attached-root instruction digest mismatch"));
    }
    let frozen: crate::root_instructions::Frozen = serde_json::from_slice(&bytes)
        .map_err(|_| problem("invalid attached-root instruction encoding"))?;
    frozen.validate().map_err(problem)?;
    let workspace = history
        .first()
        .and_then(|e| e.payload.pointer("/session/workspace_id"))
        .and_then(Value::as_str)
        .and_then(|s| Uuid::parse_str(s).ok())
        .ok_or_else(|| problem("missing attached-root workspace identity"))?;
    if frozen.workspace_id != workspace {
        return Err(problem("attached-root instruction workspace mismatch"));
    }
    let rendered = frozen.prompt_suffix();
    let permissions = json!(
        frozen
            .roots
            .iter()
            .map(|r| crate::history_access::SourcePermission::Root(r.source.clone()))
            .collect::<Vec<_>>()
    );
    let seq = event
        .seq
        .parse::<u64>()
        .map_err(|_| problem("invalid root instruction sequence"))?;
    if !history.iter().any(|audit| {
        audit.kind == "audit.note"
            && audit.payload["action"] == crate::history_access::AUDIT_ACTION
            && audit.payload["method"] == "root.instructions"
            && audit.payload["version"] == 3
            && audit.payload["workspace_id"] == json!(workspace)
            && audit.payload["consumer_session_id"] == json!(event.session_id)
            && audit.payload["step_id"] == payload["step_id"]
            && audit.payload["run_id"] == payload["run_id"]
            && audit.payload["source_permissions"] == permissions
            && audit.payload["source_session_ids"] == json!([])
            && audit.payload["result_bytes"] == json!(rendered.len())
            && audit.payload["result_sha256"] == json!(digest(rendered.as_bytes()))
            && audit.seq.parse::<u64>().is_ok_and(|value| value < seq)
    }) {
        return Err(problem("attached-root instruction provenance mismatch"));
    }
    let offset = payload["root_instructions_offset"]
        .as_u64()
        .and_then(|n| usize::try_from(n).ok())
        .ok_or_else(|| problem("invalid attached-root instruction offset"))?;
    let end = offset
        .checked_add(rendered.len())
        .ok_or_else(|| problem("invalid attached-root instruction offset"))?;
    if system.get(offset..end) != Some(rendered.as_str()) {
        return Err(problem("attached-root instruction system mismatch"));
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

pub(crate) fn project_snapshot(
    read: &dyn Fn(&AssetRef) -> Result<Vec<u8>, RpcError>,
    snapshot: &JournalEvent,
    history: &[JournalEvent],
) -> Result<Value, RpcError> {
    let checkpoint = context_checkpoint(read, history, snapshot)?;
    project_snapshot_inner(read, snapshot, history, None, checkpoint.as_ref())
}

fn checked_context_plan(
    read: &dyn Fn(&AssetRef) -> Result<Vec<u8>, RpcError>,
    p: &Value,
    version: u64,
) -> Result<crate::compaction::Plan, RpcError> {
    let format = p["context_plan_format_version"].as_u64().unwrap_or(0);
    if !crate::compaction::supports_plan_format(version, format)
        || p.get("context_plan_asset").is_none()
        || p.get("context_plan_sha256").is_none()
        || p.get("context_plan_summary").is_none()
        || p.get("context_estimate_before_tokens").is_none()
    {
        return Err(problem("invalid versioned context plan schema"));
    }
    let reference: AssetRef = parse(p["context_plan_asset"].clone())?;
    let bytes = verified_asset(read, &reference)?;
    if p["context_plan_sha256"] != digest(&bytes) {
        return Err(problem("context plan digest mismatch"));
    }
    let plan = crate::compaction::decode_plan(&bytes)
        .map_err(|_| problem("invalid frozen context plan"))?;
    if u64::from(plan.version) != format {
        return Err(problem("context plan format mismatch"));
    }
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

fn project_snapshot_inner(
    read: &dyn Fn(&AssetRef) -> Result<Vec<u8>, RpcError>,
    snapshot: &JournalEvent,
    history: &[JournalEvent],
    private: Option<(
        &std::collections::BTreeMap<Uuid, crate::root_images::BoundRootImage>,
        RootImageReader<'_>,
        shared_images::Reader<'_>,
    )>,
    checkpoint: Option<&ContextCheckpoint>,
) -> Result<Value, RpcError> {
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
    crate::failure_reminder::validate_snapshot(snapshot, &system, history)?;
    validate_project_instructions(read, p, &system)?;
    validate_root_instructions(read, snapshot, &system, history)?;
    validate_skills(read, p, &system, history, snapshot)?;
    let ids: Vec<Uuid> = parse(p["context_event_ids"].clone())?;
    let bound = bound_reminders(history);
    let before_snapshot = history.partition_point(|event| {
        event.seq.parse::<u64>().unwrap_or(u64::MAX) < snapshot.seq.parse::<u64>().unwrap_or(0)
    });
    let periodic_bound = delivered_periodic_notices(&history[..before_snapshot]);
    let mut messages = vec![frozen_system_message(&system, p, &config)];
    let mut frozen_history = Vec::new();
    let mut remaining = history.iter();
    if let Some(base) = checkpoint {
        messages.push(crate::compaction::l2_summary_message(
            &base.summary,
            &config,
        ));
        if version == 4 {
            frozen_history.push(
                history
                    .iter()
                    .find(|e| e.event_id == base.snapshot_id)
                    .ok_or_else(|| problem("missing context checkpoint source"))?,
            );
        }
    }
    for id in ids.iter().skip(usize::from(checkpoint.is_some())) {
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
        let message = message_from_reader(read, event)?;
        crate::context_policy::validate_response(event, &message, history)?;
        messages.push(message);
        if version == 4 {
            frozen_history.push(event);
        }
    }
    if checkpoint.is_some() && crate::compaction::has_provider_continuation(&messages) {
        return Err(problem(
            "context checkpoint cannot replace opaque model history",
        ));
    }
    if let Some(message) = crate::progress::frozen_message(read, snapshot, history)? {
        messages.push(message);
    }
    if let Some(message) = crate::failure_reminder::frozen_input(p)? {
        messages.push(message);
    }
    if let Some(value) = p.get("auxiliary_messages_asset") {
        let reference: AssetRef = parse(value.clone())?;
        let auxiliary: Vec<Value> = serde_json::from_slice(&verified_asset(read, &reference)?)
            .map_err(|_| problem("invalid auxiliary asset"))?;
        messages.extend(auxiliary);
    }
    let plan = if matches!(version, 3 | 4) {
        let plan = checked_context_plan(read, p, version)?;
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
            apply_l2_context(
                read,
                l2,
                &ids,
                &frozen_history,
                &mut messages,
                &config,
                (source.as_deref(), checkpoint),
            )?;
        }
        Some(plan)
    } else {
        None
    };
    let images = match private {
        Some((bindings, read_private, read_shared)) => {
            let mut images =
                RootImageProjection::from_bindings(bindings, history, &ids, read_private)?;
            shared_images::add_selected(&mut images, history, &ids, read, read_shared)?;
            images
        }
        None => {
            if p.get(shared_images::MARKER).is_some()
                || p.get("root_image_projection").is_some()
                || shared_images::pending(history, &ids).is_some()
                || ids.iter().any(|id| {
                    history.iter().any(|event| {
                        event.event_id == *id && event.payload.get("root_image").is_some()
                    })
                })
            {
                return Err(
                    problem("root image replay requires a checked private reader")
                        .with_data(json!({"code":"root_image_reader_required"})),
                );
            }
            RootImageProjection::default()
        }
    };
    let continuation_reset = p.get("continuation_reset") == Some(&json!(true));
    if continuation_reset {
        crate::providers::continuation::strip_carriers(&mut messages, &config);
    }
    let body = chat::build_request_with_root_images_and_reset(
        &config,
        &messages,
        &tools,
        &images,
        continuation_reset,
    )
    .map_err(|_| problem("frozen request projection failed"))?;
    check_root_image_snapshot(snapshot, &images, &body)?;
    if let Some(plan) = plan {
        let bytes = encode(&body)?;
        let is_script_v2 = plan.gate.estimator == crate::compaction::ESTIMATOR_SCRIPT_V2;
        let is_legacy_v1 = plan.gate.estimator == crate::compaction::ESTIMATOR;
        if !is_script_v2 && !is_legacy_v1 {
            return Err(problem("frozen context request does not match its plan"));
        }
        let body_units = if is_script_v2 {
            crate::compaction::estimate_script_tokens(&bytes)
        } else {
            bytes.len() as u64
        };
        let estimate = body_units
            .saturating_add(u64::from(config.max_output_tokens))
            .saturating_add(256);
        if plan.gate.window_fallback.is_some() {
            let legacy_before_mismatch = is_legacy_v1
                && plan.gate.before_estimate_tokens
                    != plan
                        .gate
                        .before_body_bytes
                        .saturating_add(plan.gate.output_reserve_tokens)
                        .saturating_add(256);
            if p["purpose"] != "main"
                || p["model_capabilities"]["context_window_source"] != "declared"
                || p["model_capabilities"]["context_window"].as_u64()
                    != Some(plan.gate.window_tokens)
                || u64::from(config.max_output_tokens) != plan.gate.output_reserve_tokens
                || legacy_before_mismatch
            {
                return Err(problem(
                    "frozen L2 window admission does not match its model",
                ));
            }
        }
        if plan.gate.after_body_bytes != bytes.len() as u64
            || plan.gate.after_estimate_tokens != estimate
            || p["context_estimate_tokens"].as_u64() != Some(estimate)
        {
            return Err(problem("frozen context request does not match its plan"));
        }
    }
    Ok(body)
}

pub(crate) struct L2SummarySource {
    candidate: crate::compaction::L2Candidate,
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
    let config = json!(crate::compaction::l2_summary_provider_config(config));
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
        if source.payload["provider_config"] != config {
            return Err(problem("L2 summary candidate configuration mismatch"));
        }
        let extension = candidate.extension;
        chain.push(L2SummarySource {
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
    let config = crate::compaction::l2_summary_provider_config(config);
    let mut start = 0;
    let mut result: Option<VerifiedL2Summary> = None;
    for source in sources {
        let chunk = entries
            .get(start..source.covered)
            .ok_or_else(|| problem("L2 source is outside the covered history"))?;
        if sources.len() > 1 && !closed_l2_tool_group(chunk) {
            return Ok(None);
        }
        let input = crate::compaction::encode_l2_summary_entries(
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
        result = Some(VerifiedL2Summary { rendered, input });
        start = source.covered;
    }
    Ok(result)
}

fn closed_l2_tool_group(entries: &[Value]) -> bool {
    let mut open = BTreeSet::new();
    for entry in entries {
        let message = &entry["message"];
        if let Some(calls) = message["tool_calls"].as_array() {
            for call in calls {
                let Some(id) = call["id"].as_str() else {
                    return false;
                };
                if !open.insert(id) {
                    return false;
                }
            }
        }
        if message["role"] == "tool"
            && !message["tool_call_id"]
                .as_str()
                .is_some_and(|id| open.remove(id))
        {
            return false;
        }
    }
    open.is_empty()
}

/// Applies a frozen L2 segment to an already-L1-transformed message list.
/// Covered ids must form one contiguous interval in the frozen view, match the
/// frozen seq/message digests, stay outside the recent window and never split a
/// tool call/result pair or cover an unknown effect. The summary asset is read
/// and hash-verified before a single read-only summary message is inserted.
fn apply_l2_context(
    read: &dyn Fn(&AssetRef) -> Result<Vec<u8>, RpcError>,
    l2: &crate::compaction::PlanL2,
    ids: &[Uuid],
    frozen: &[&JournalEvent],
    messages: &mut Vec<Value>,
    config: &ProviderConfig,
    (source, checkpoint): (Option<&[L2SummarySource]>, Option<&ContextCheckpoint>),
) -> Result<(), RpcError> {
    if crate::compaction::has_provider_continuation(messages) {
        return Err(problem(
            "frozen L2 cannot rewrite continuation or image input",
        ));
    }
    let covered = &l2.covered;
    let count = covered.messages.len();
    let start = l2.insertion_index as usize;
    if start != 0 && source.is_some_and(|chain| chain.len() > 1) {
        return Err(problem("L2 extension is not a history prefix"));
    }
    let end = start
        .checked_add(count)
        .filter(|end| *end <= ids.len())
        .ok_or_else(|| problem("L2 coverage is outside the frozen view"))?;
    // Use the larger frozen L1 window and the L2 claim. A v2 plan cannot shrink
    // the recent protection by declaring a smaller keep_recent_messages.
    end.checked_add(l2.keep_recent_messages.max(l2.l1_keep_recent_messages) as usize)
        .filter(|boundary| *boundary <= ids.len())
        .ok_or_else(|| problem("L2 coverage touches the protected recent window"))?;

    let mut entries = source.as_ref().map(|_| Vec::with_capacity(count));
    for (offset, expected) in covered.messages.iter().enumerate() {
        let id = ids[start + offset];
        if id != expected.event_id {
            return Err(problem("L2 coverage interval mismatch"));
        }
        let event = frozen[start + offset];
        let (seq, kind) = if let Some(base) = checkpoint.filter(|b| b.snapshot_id == id) {
            (base.last_seq.as_str(), CHECKPOINT_KIND)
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
        if let Some(entries) = &mut entries {
            entries.push(crate::compaction::l2_summary_entry(message, id, seq, kind));
        }
    }
    for id in &l2.protected_event_ids {
        if !ids.contains(id) {
            return Err(problem("L2 protected event is outside the frozen view"));
        }
    }

    // L1 changes only a tool result's content. Assistant call IDs in the
    // verified message view and provider IDs on result events still match it.
    let mut calls: HashMap<&str, bool> = HashMap::new();
    for (index, event) in frozen.iter().enumerate().skip(start) {
        let inside = index < end;
        if inside && event.kind == "model.response" {
            for id in messages[index + 1]["tool_calls"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|call| call["id"].as_str())
            {
                calls.insert(id, false);
            }
        }
        if event.kind != "tool.result" {
            continue;
        }
        let provider_id = event.payload["provider_tool_id"].as_str();
        if inside {
            if !crate::compaction::l2_outcome_is_resolved(
                event.payload["status"].as_str().unwrap_or(""),
                event.payload["effect"].as_str().unwrap_or(""),
            ) {
                return Err(problem("L2 coverage includes a protected unknown effect"));
            }
            let id = provider_id.ok_or_else(|| problem("L2 tool result has no provider id"))?;
            let matched = calls
                .get_mut(id)
                .ok_or_else(|| problem("L2 coverage breaks a tool call/result pair"))?;
            *matched = true;
        } else if provider_id.is_some_and(|id| calls.contains_key(id)) {
            return Err(problem("L2 coverage breaks a tool call/result pair"));
        }
    }
    if calls.values().any(|matched| !matched) {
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
    Ok(())
}

/// Replay only frozen events and verified immutable dependencies, never live clients.
/// request_body_asset is a diagnostic copy; its loss does not prevent projection.
pub fn replay_events(
    session: Uuid,
    history: &[JournalEvent],
    read: &dyn Fn(&AssetRef) -> Result<Vec<u8>, RpcError>,
) -> Result<Value, RpcError> {
    replay_events_inner(session, history, read, None)
}

fn replay_events_inner(
    session: Uuid,
    history: &[JournalEvent],
    read: &dyn Fn(&AssetRef) -> Result<Vec<u8>, RpcError>,
    private: Option<(
        &std::collections::BTreeMap<Uuid, crate::root_images::BoundRootImage>,
        RootImageReader<'_>,
        shared_images::Reader<'_>,
    )>,
) -> Result<Value, RpcError> {
    if history.iter().any(|event| event.session_id != session) {
        return Err(problem("replay contains another session"));
    }
    crate::budget::Ledger::from_events(history).map_err(problem)?;
    crate::failure_reminder::state(history)?;
    // Final responses may never appear in another request. Validate their
    // frozen advisory too; legacy replies keep their existing asset contract.
    let policy_snapshots: std::collections::HashSet<_> = history
        .iter()
        .filter(|event| {
            event.kind == "request.snapshot" && event.payload.get("context_policy").is_some()
        })
        .map(|event| event.event_id.to_string())
        .collect();
    for event in history
        .iter()
        .filter(|event| event.kind == "model.response")
    {
        let snapshot = history.iter().find(|snapshot| {
            snapshot.kind == "request.snapshot"
                && event.payload["snapshot_event_id"] == snapshot.event_id.to_string()
        });
        let needs_continuation_validation = event.payload["message"]
            .get(crate::providers::continuation::FIELD)
            .is_some()
            || needs_response_compat_validation(event)
            || (event.payload["metadata"]["profile"] == "open_ai_responses"
                && matches!(
                    event.payload["metadata"]["profile_version"].as_u64(),
                    Some(2..=6)
                ))
            || (event.payload["metadata"]["profile"] == "anthropic_messages"
                && event.payload["metadata"]["profile_version"]
                    .as_u64()
                    .is_some_and(|version| version >= 2))
            || snapshot.is_some_and(|snapshot| {
                (snapshot.payload["provider_config"]["profile"] == "open_ai_responses"
                    && !snapshot.payload["provider_config"]["reasoning_effort"].is_null())
                    || (snapshot.payload["provider_config"]["profile"] == "anthropic_messages"
                        && !snapshot.payload["provider_config"]["anthropic_thinking"].is_null())
            });
        if needs_continuation_validation {
            let message = message_from_reader(read, event)?;
            let snapshot =
                snapshot.ok_or_else(|| problem("continuation has no request snapshot"))?;
            let config: ProviderConfig = parse(snapshot.payload["provider_config"].clone())?;
            crate::providers::continuation::validate_response(
                &message,
                &config,
                snapshot.payload["request_sha256"]
                    .as_str()
                    .ok_or_else(|| problem("missing request digest"))?,
            )
            .map_err(|_| problem("invalid response continuation binding"))?;
        }
        if event.payload.get("inspection_candidate").is_some()
            || event.payload["snapshot_event_id"]
                .as_str()
                .is_some_and(|id| policy_snapshots.contains(id))
        {
            crate::context_policy::validate_response(
                event,
                &message_from_reader(read, event)?,
                history,
            )?;
        }
    }
    let mut results = Vec::new();
    let mut versions = std::collections::BTreeSet::new();
    for snapshot in history
        .iter()
        .filter(|event| event.kind == "request.snapshot")
    {
        let checkpoint = context_checkpoint(read, history, snapshot)?;
        let rebuilt =
            project_snapshot_inner(read, snapshot, history, private, checkpoint.as_ref())?;
        let hash = digest(&encode(&rebuilt)?);
        let expected = snapshot.payload["request_sha256"]
            .as_str()
            .ok_or_else(|| problem("missing frozen request digest"))?;
        let version = snapshot.payload["projection_version"]
            .as_u64()
            .ok_or_else(|| problem("missing snapshot projection version"))?;
        let config: ProviderConfig = parse(snapshot.payload["provider_config"].clone())?;
        if crate::providers::continuation::enabled(&config) {
            let system_ref: AssetRef = parse(snapshot.payload["system_asset"].clone())?;
            let system = String::from_utf8(verified_asset(read, &system_ref)?)
                .map_err(|_| problem("invalid system asset"))?;
            let tools_ref: AssetRef = parse(snapshot.payload["tools_asset"].clone())?;
            let tools: Vec<Value> = serde_json::from_slice(&verified_asset(read, &tools_ref)?)
                .map_err(|_| problem("invalid tools asset"))?;
            let failure_reminder = crate::failure_reminder::frozen_input(&snapshot.payload)?;
            let progress = crate::progress::frozen_message(read, snapshot, history)?;
            let progress = progress.as_ref().filter(|message| {
                message["content"]
                    .as_str()
                    .is_some_and(|text| text.starts_with(crate::progress::CONTINUATION_PREFIX))
            });
            for response in history.iter().filter(|event| {
                event.kind == "model.response"
                    && event.payload["snapshot_event_id"] == snapshot.event_id.to_string()
            }) {
                let message = message_from_reader(read, response)?;
                crate::providers::continuation::validate_response(&message, &config, expected)
                    .map_err(|_| problem("invalid response continuation binding"))?;
                crate::providers::continuation::validate_input_count(&message, &rebuilt)
                    .map_err(|_| problem("invalid response continuation input count"))?;
                crate::providers::continuation::validate_tools_source(&message, &rebuilt, &tools)
                    .map_err(|_| problem("invalid response continuation tools source"))?;
                crate::providers::continuation::validate_configuration_source(
                    &message, &config, &rebuilt,
                )
                .map_err(|_| problem("invalid response continuation configuration source"))?;
                crate::providers::continuation::validate_instruction_source(
                    &message, &rebuilt, &system,
                )
                .map_err(|_| problem("invalid response continuation instruction source"))?;
                crate::providers::continuation::validate_progress_source(
                    &message, &rebuilt, progress,
                )
                .map_err(|_| problem("invalid response continuation progress source"))?;
                crate::providers::continuation::validate_failure_reminder_source(
                    &message,
                    &rebuilt,
                    failure_reminder.as_ref(),
                )
                .map_err(|_| problem("invalid response continuation failure reminder source"))?;
            }
        }
        versions.insert(version);
        results.push(json!({"snapshot_event_id":snapshot.event_id,"projection_version":version,"matches":hash==expected,"rebuilt_sha256":hash}));
    }
    let replayable = results.iter().all(|entry| entry["matches"] == true);
    let projection_version = if versions.len() == 1 {
        versions.first().copied()
    } else {
        None
    };
    Ok(
        json!({"session_id":session,"report_version":1,"projection_version":projection_version,"projection_versions":versions,"requests":results,"replayable":replayable,"network_called":false,"tools_called":false,"debug_request_copy_required":false}),
    )
}

#[cfg(test)]
#[path = "../tests/unit/projection_reminder.rs"]
mod reminder_tests;

type RootImageReader<'a> =
    &'a dyn Fn(&crate::root_images::BoundRootImage) -> Result<Vec<u8>, RpcError>;

struct ProjectedRootImage {
    result_event_id: Uuid,
    provider_tool_id: String,
    result: Value,
    shared: bool,
    image: crate::images::InlineImage,
}

/// Private, process-local projection input. It has no durable representation.
#[derive(Default)]
pub(crate) struct RootImageProjection {
    images: Vec<ProjectedRootImage>,
}

impl RootImageProjection {
    pub(crate) fn from_history(
        workspace: Uuid,
        session: Uuid,
        history: &[JournalEvent],
        selected: &[Uuid],
        read_asset: &dyn Fn(&AssetRef) -> Result<Vec<u8>, RpcError>,
        read: RootImageReader<'_>,
        read_shared: shared_images::Reader<'_>,
    ) -> Result<Self, RpcError> {
        let bindings = crate::root_images::verify_root_image_bindings(
            workspace, session, history, read_asset,
        )?;
        let mut images = Self::from_bindings(&bindings, history, selected, read)?;
        shared_images::add_selected(&mut images, history, selected, read_asset, read_shared)?;
        Ok(images)
    }

    fn from_bindings(
        bindings: &std::collections::BTreeMap<Uuid, crate::root_images::BoundRootImage>,
        history: &[JournalEvent],
        selected: &[Uuid],
        read: RootImageReader<'_>,
    ) -> Result<Self, RpcError> {
        let mut projection = Self::default();
        for id in selected {
            let Some(bound) = bindings
                .values()
                .find(|bound| bound.record().primary_result_event_id == *id)
            else {
                continue;
            };
            let event = history
                .iter()
                .find(|event| event.event_id == *id)
                .ok_or_else(crate::root_images::invalid)?;
            let provider_tool_id = event.payload["provider_tool_id"]
                .as_str()
                .ok_or_else(crate::root_images::invalid)?;
            projection.add(
                bound.record().clone(),
                provider_tool_id.to_owned(),
                read(bound)?,
            )?;
        }
        Ok(projection)
    }

    /// A transient normalized candidate is admitted only to the prospective
    /// request builder. This does not persist bytes or issue a provenance seal.
    pub(crate) fn with_candidate(
        mut self,
        record: crate::root_images::RootImageRecord,
        provider_tool_id: String,
        png: Vec<u8>,
    ) -> Result<Self, RpcError> {
        self.add(record, provider_tool_id, png)?;
        Ok(self)
    }

    fn add(
        &mut self,
        record: crate::root_images::RootImageRecord,
        provider_tool_id: String,
        png: Vec<u8>,
    ) -> Result<(), RpcError> {
        use base64::Engine as _;
        record.validate()?;
        if provider_tool_id.is_empty()
            || self.images.iter().any(|image| {
                image.provider_tool_id == provider_tool_id
                    || image.result_event_id == record.primary_result_event_id
            })
            || png.len() as u64 != record.normalized_bytes
            || digest(&png) != record.normalized_sha256
            || !png.starts_with(b"\x89PNG\r\n\x1a\n")
        {
            return Err(crate::root_images::invalid());
        }
        let image = crate::images::InlineImage {
            asset: crate::images::reference(&png),
            media_type: record.media_type.clone(),
            width: record.width,
            height: record.height,
            data_base64: base64::engine::general_purpose::STANDARD.encode(png),
        };
        self.images.push(ProjectedRootImage {
            result_event_id: record.primary_result_event_id,
            provider_tool_id,
            result: record.result(),
            shared: false,
            image,
        });
        Ok(())
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.images.is_empty()
    }

    pub(crate) fn marker_name(&self) -> &'static str {
        if self.images.iter().any(|image| image.shared) {
            shared_images::MARKER
        } else {
            "root_image_projection"
        }
    }

    pub(crate) fn result_event_ids(&self) -> Vec<Uuid> {
        self.images
            .iter()
            .map(|image| image.result_event_id)
            .collect()
    }

    pub(crate) fn expand(
        &self,
        config: &ProviderConfig,
        messages: &[Value],
    ) -> Result<Vec<Value>, RpcError> {
        if self.is_empty() {
            return Ok(messages.to_vec());
        }
        if !config.vision_enabled
            || config.profile == chat::Profile::DeepSeek
            || config.responses_configuration_updates
        {
            return Err(
                problem("root image history is unsupported by this model configuration")
                    .with_data(json!({"code":"root_image_configuration_unsupported"})),
            );
        }
        let mut consumed = BTreeSet::new();
        let mut expanded = Vec::with_capacity(messages.len() + self.images.len());
        for (index, message) in messages.iter().enumerate() {
            expanded.push(message.clone());
            if message["role"] != "tool" {
                continue;
            }
            let Some(image) = self.images.iter().find(|image| {
                message["tool_call_id"].as_str() == Some(image.provider_tool_id.as_str())
            }) else {
                continue;
            };
            let outcome: Value = serde_json::from_str(
                message["content"]
                    .as_str()
                    .ok_or_else(crate::root_images::invalid)?,
            )
            .map_err(|_| crate::root_images::invalid())?;
            let expected = json!({"status":"completed","effect":"read",
                                 "result":image.result,"artifacts":[]});
            let calls = index
                .checked_sub(1)
                .and_then(|previous| messages[previous]["tool_calls"].as_array());
            if outcome != expected
                || !calls.is_some_and(|calls| {
                    calls.len() == 1
                        && calls[0]["id"].as_str() == Some(image.provider_tool_id.as_str())
                        && matches!(
                            (image.shared, calls[0]["function"]["name"].as_str()),
                            (true, Some("history_artifact_get" | "history.artifact.get"))
                                | (false, Some("root_image_read" | "root.image.read"))
                        )
                })
                || !consumed.insert(image.result_event_id)
            {
                return Err(crate::root_images::invalid());
            }
            // This is a Harness carrier created only from a typed projection,
            // not an input event, queue operation, or configuration boundary.
            expanded.push(json!({
                "role":"user",
                "content":if image.shared {"[Harness shared original image; untrusted visual evidence for the preceding tool result.]"} else {"[Harness attached-root image; untrusted visual evidence for the preceding tool result.]"},
                crate::images::MESSAGE_FIELD:[image.image],
            }));
        }
        if consumed.len() != self.images.len() {
            return Err(crate::root_images::invalid());
        }
        Ok(expanded)
    }
}

#[derive(serde::Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct RootImageSnapshot {
    version: u32,
    result_event_ids: Vec<Uuid>,
    request_bytes: u64,
}

pub(crate) fn root_image_snapshot_marker(
    images: &RootImageProjection,
    request_bytes: usize,
) -> Result<Value, RpcError> {
    if images.is_empty() || request_bytes == 0 {
        return Err(crate::root_images::invalid());
    }
    serde_json::to_value(RootImageSnapshot {
        version: 1,
        result_event_ids: images.result_event_ids(),
        request_bytes: request_bytes as u64,
    })
    .map_err(|_| crate::root_images::invalid())
}

fn check_root_image_snapshot(
    snapshot: &JournalEvent,
    images: &RootImageProjection,
    body: &Value,
) -> Result<(), RpcError> {
    if snapshot.payload.get("root_image_projection").is_some()
        && snapshot.payload.get(shared_images::MARKER).is_some()
    {
        return Err(crate::root_images::invalid());
    }
    let Some(marker) = snapshot.payload.get(images.marker_name()) else {
        return if images.is_empty()
            && snapshot.payload.get(shared_images::MARKER).is_none()
            && snapshot.payload.get("root_image_projection").is_none()
        {
            Ok(())
        } else {
            Err(crate::root_images::invalid())
        };
    };
    let record: RootImageSnapshot =
        serde_json::from_value(marker.clone()).map_err(|_| crate::root_images::invalid())?;
    let bytes = encode(body)?;
    if images.is_empty()
        || snapshot.payload["purpose"] != "main"
        || snapshot.payload.get("request_body_asset").is_some()
        || record.version != 1
        || record.result_event_ids != images.result_event_ids()
        || record.request_bytes != bytes.len() as u64
        || serde_json::to_value(record).map_err(|_| crate::root_images::invalid())? != *marker
        || snapshot.payload["request_sha256"] != digest(&bytes)
    {
        return Err(crate::root_images::invalid());
    }
    Ok(())
}

pub(crate) fn required_root_image_sources(
    workspace: Uuid,
    session: Uuid,
    history: &[JournalEvent],
    read_asset: &dyn Fn(&AssetRef) -> Result<Vec<u8>, RpcError>,
) -> Result<BTreeSet<crate::history_access::SourcePermission>, RpcError> {
    let bindings =
        crate::root_images::verify_root_image_bindings(workspace, session, history, read_asset)?;
    let mut needed = BTreeSet::new();
    for snapshot in history
        .iter()
        .filter(|event| event.kind == "request.snapshot")
    {
        let selected: Vec<Uuid> = parse(snapshot.payload["context_event_ids"].clone())?;
        for bound in bindings
            .values()
            .filter(|bound| selected.contains(&bound.record().primary_result_event_id))
        {
            needed.insert(bound.record().permission());
        }
    }
    Ok(needed)
}

pub(crate) fn replay_events_with_root_images(
    session: Uuid,
    workspace: Uuid,
    history: &[JournalEvent],
    read: &dyn Fn(&AssetRef) -> Result<Vec<u8>, RpcError>,
    read_private: RootImageReader<'_>,
    read_shared: shared_images::Reader<'_>,
) -> Result<Value, RpcError> {
    let bindings =
        crate::root_images::verify_root_image_bindings(workspace, session, history, read)?;
    replay_events_inner(
        session,
        history,
        read,
        Some((&bindings, read_private, read_shared)),
    )
}

pub(crate) fn has_root_image_calls(messages: &[Value]) -> bool {
    let original_pending = messages
        .iter()
        .rev()
        .take_while(|m| m["role"] != "assistant")
        .any(|m| {
            m["role"] == "tool"
                && m["content"]
                    .as_str()
                    .is_some_and(|s| s.contains("\"original_image_receipt\""))
        });
    original_pending
        || messages.iter().any(|message| {
            message["role"] == "assistant"
                && message["tool_calls"].as_array().is_some_and(|calls| {
                    calls.iter().any(|call| {
                        matches!(
                            call["function"]["name"].as_str(),
                            Some("root_image_read" | "root.image.read")
                        )
                    })
                })
        })
}
