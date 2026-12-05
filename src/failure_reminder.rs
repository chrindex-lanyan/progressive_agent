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

struct ReminderSnapshot {
    session: Uuid,
    seq: Option<u64>,
    run: Value,
    step: Value,
    record: Result<Record, RpcError>,
}

#[derive(Default)]
struct FailureStreak {
    counted: HashSet<Uuid>,
    failures: u32,
    reminded: u32,
}

impl FailureStreak {
    fn observe_result(&mut self, event: &JournalEvent) {
        if event.kind != "tool.result" {
            return;
        }
        if let Some(id) = event.payload["call_id"]
            .as_str()
            .and_then(|id| Uuid::parse_str(id).ok())
            && !self.counted.insert(id)
        {
            return;
        }
        if event.payload["tool_layer_failure"] == true {
            self.failures = self.failures.saturating_add(1);
        } else if event.payload["status"] == "completed" {
            self.failures = 0;
            self.reminded = 0;
        }
    }
}

/// Index only the facts that can affect reminder delivery. An admission can
/// be cancelled by a later model_not_sent audit, so delivery is checked last.
#[derive(Default)]
pub(crate) struct ReminderHistory {
    not_sent: HashSet<String>,
    snapshots: HashMap<String, ReminderSnapshot>,
    streak: FailureStreak,
}

impl ReminderHistory {
    pub(crate) fn observe(&mut self, event: &JournalEvent) {
        self.streak.observe_result(event);
        if event.kind == "audit.note"
            && event.payload["action"] == "model_not_sent"
            && let Some(id) = event.payload["attempt_id"].as_str()
        {
            self.not_sent.insert(id.to_owned());
        }
        if event.kind == "request.snapshot"
            && let Some(record) = frozen(&event.payload).transpose()
        {
            self.snapshots.insert(
                event.event_id.to_string(),
                ReminderSnapshot {
                    session: event.session_id,
                    seq: event.seq.parse().ok(),
                    run: event.payload["run_id"].clone(),
                    step: event.payload["step_id"].clone(),
                    record,
                },
            );
        }
    }

    pub(crate) fn finish(
        mut self,
        revisit: impl FnOnce(
            &mut dyn FnMut(&JournalEvent) -> Result<(), RpcError>,
        ) -> Result<(), RpcError>,
    ) -> Result<(u32, u32), RpcError> {
        if !self.snapshots.is_empty() {
            self.streak = FailureStreak::default();
            revisit(&mut |event| {
                self.streak.observe_result(event);
                if event.kind != "model.request.started"
                    || event.payload["attempt_id"]
                        .as_str()
                        .is_some_and(|id| self.not_sent.contains(id))
                {
                    return Ok(());
                }
                let Some(snapshot) = event.payload["snapshot_event_id"]
                    .as_str()
                    .and_then(|id| self.snapshots.get(id))
                else {
                    return Ok(());
                };
                let record = snapshot.record.as_ref().map_err(Clone::clone)?;
                if event.session_id != snapshot.session
                    || event.payload["run_id"] != snapshot.run
                    || event.payload["step_id"] != snapshot.step
                    || record.consecutive_failures != self.streak.failures
                    || event
                        .seq
                        .parse::<u64>()
                        .ok()
                        .zip(snapshot.seq)
                        .is_none_or(|(e, s)| e <= s)
                {
                    return Err(invalid());
                }
                self.streak.reminded = self.streak.reminded.max(record.consecutive_failures);
                Ok(())
            })?;
        }
        Ok((self.streak.failures, self.streak.reminded))
    }
}

pub(crate) fn state(history: &[JournalEvent]) -> Result<(u32, u32), RpcError> {
    let mut reminders = ReminderHistory::default();
    for event in history {
        reminders.observe(event);
    }
    reminders.finish(|visitor| history.iter().try_for_each(visitor))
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
