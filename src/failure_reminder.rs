//! Frozen, advisory help reminders. This state never grants tool authority.
use crate::journal::JournalEvent;
use crate::wire::RpcError;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use uuid::Uuid;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Record {
    pub(crate) version: u32,
    pub(crate) consecutive_failures: u32,
    pub(crate) threshold: u32,
    pub(crate) injected_at: String,
    pub(crate) system_offset: usize,
}

fn invalid() -> RpcError {
    RpcError::invalid_params("invalid frozen tool failure reminder")
}

pub(crate) fn eligible(failures: u32, reminded: u32, threshold: u32) -> bool {
    (1..=100).contains(&threshold)
        && failures >= threshold
        && failures.saturating_sub(reminded) >= threshold
}

impl Record {
    fn message(&self) -> Result<Value, RpcError> {
        if !matches!(self.version, 1 | 2)
            || (self.version == 2 && self.system_offset != 0)
            || !(1..=100).contains(&self.threshold)
            || self.consecutive_failures < self.threshold
        {
            return Err(invalid());
        }
        let mut text = format!(
            "Consecutive tool-layer failures: {} (help threshold: {}); consult help. Help does not clear required manual approval.",
            self.consecutive_failures, self.threshold
        );
        if self.version == 2 {
            text = format!(
                "At this request boundary: {text} This is a historical advisory when replayed in later requests; it does not state their current failure count or grant execution authority."
            );
        }
        crate::context::render_harness_message(
            crate::context::HarnessOrigin::SystemReminder,
            &self.injected_at,
            &self.injected_at,
            &text,
        )
    }

    pub(crate) fn suffix(&self) -> Result<String, RpcError> {
        if self.version != 1 {
            return Err(invalid());
        }
        let message = self.message()?;
        Ok(format!(
            "\n\n{}",
            message["content"].as_str().ok_or_else(invalid)?
        ))
    }

    pub(crate) fn input_message(&self) -> Result<Option<Value>, RpcError> {
        let message = self.message()?;
        Ok((self.version == 2).then_some(message))
    }
}

pub(crate) fn frozen(payload: &Value) -> Result<Option<Record>, RpcError> {
    let Some(value) = payload.get("tool_failure_reminder") else {
        return Ok(None);
    };
    let record: Record = serde_json::from_value(value.clone()).map_err(|_| invalid())?;
    record.message()?;
    if record.version == 2 {
        let config: crate::providers::chat::ProviderConfig =
            serde_json::from_value(payload["provider_config"].clone()).map_err(|_| invalid())?;
        if !crate::providers::continuation::enabled(&config) {
            return Err(invalid());
        }
    }
    if payload["purpose"] != "main"
        || !matches!(payload["projection_version"].as_u64(), Some(2..=4))
        || payload["step_clock"]["utc"].as_str() != Some(record.injected_at.as_str())
    {
        return Err(invalid());
    }
    Ok(Some(record))
}

pub(crate) fn frozen_input(payload: &Value) -> Result<Option<Value>, RpcError> {
    match frozen(payload)? {
        Some(record) => record.input_message(),
        None => Ok(None),
    }
}

/// Reconstruct the same per-agent streak and rate limit after a restart.
/// A prepared snapshot alone is not a delivery. Admission is conservatively
/// may-send; a durable final-admission refusal cancels that observation.
pub(crate) fn state(history: &[JournalEvent]) -> Result<(u32, u32), RpcError> {
    let not_sent: HashSet<_> = history
        .iter()
        .filter(|e| e.kind == "audit.note" && e.payload["action"] == "model_not_sent")
        .filter_map(|e| e.payload["attempt_id"].as_str())
        .collect();
    let snapshots: HashMap<_, _> = history
        .iter()
        .filter(|e| e.kind == "request.snapshot")
        .map(|e| (e.event_id.to_string(), e))
        .collect();
    let mut counted = HashSet::<Uuid>::new();
    let (mut failures, mut reminded) = (0u32, 0u32);
    for event in history {
        if event.kind == "tool.result" {
            if let Some(id) = event.payload["call_id"]
                .as_str()
                .and_then(|id| Uuid::parse_str(id).ok())
                && !counted.insert(id)
            {
                continue;
            }
            if event.payload["tool_layer_failure"] == true {
                failures = failures.saturating_add(1);
            } else if event.payload["status"] == "completed" {
                failures = 0;
                reminded = 0;
            }
        }
        if event.kind != "model.request.started"
            || event.payload["attempt_id"]
                .as_str()
                .is_some_and(|id| not_sent.contains(id))
        {
            continue;
        }
        let Some(snapshot) = event.payload["snapshot_event_id"]
            .as_str()
            .and_then(|id| snapshots.get(id))
        else {
            continue;
        };
        let Some(record) = frozen(&snapshot.payload)? else {
            continue;
        };
        if event.session_id != snapshot.session_id
            || event.payload["run_id"] != snapshot.payload["run_id"]
            || event.payload["step_id"] != snapshot.payload["step_id"]
            || record.consecutive_failures != failures
            || event
                .seq
                .parse::<u64>()
                .ok()
                .zip(snapshot.seq.parse::<u64>().ok())
                .is_none_or(|(e, s)| e <= s)
        {
            return Err(invalid());
        }
        reminded = reminded.max(record.consecutive_failures);
    }
    Ok((failures, reminded))
}

pub(crate) fn validate_snapshot(
    snapshot: &JournalEvent,
    system: &str,
    history: &[JournalEvent],
) -> Result<(), RpcError> {
    let Some(record) = frozen(&snapshot.payload)? else {
        return Ok(());
    };
    if record.version == 1 {
        let suffix = record.suffix()?;
        let end = record
            .system_offset
            .checked_add(suffix.len())
            .ok_or_else(invalid)?;
        if system.get(record.system_offset..end) != Some(suffix.as_str()) {
            return Err(invalid());
        }
    }
    let index = history
        .iter()
        .position(|e| e.event_id == snapshot.event_id)
        .ok_or_else(invalid)?;
    let (failures, reminded) = state(&history[..index])?;
    if record.consecutive_failures != failures || !eligible(failures, reminded, record.threshold) {
        return Err(invalid());
    }
    Ok(())
}
