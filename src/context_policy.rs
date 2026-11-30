//! Versioned, opt-in scenario guidance and observational reasoning diagnostics.
//! Neither changes provider continuation state, tool authority or compaction.
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::journal::JournalEvent;
use crate::wire::RpcError;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Scenario {
    #[default]
    Off,
    Coding,
    Document,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct ContextPolicy {
    pub scenario: Scenario,
    pub explain_read_scope: bool,
    /// UTF-8 bytes of canonical reasoning_content, not tokens or hidden state.
    /// None disables observation. No task-complexity inference is made.
    pub inspection_reasoning_bytes: Option<usize>,
}

impl Default for ContextPolicy {
    fn default() -> Self {
        Self {
            scenario: Scenario::Off,
            explain_read_scope: true,
            inspection_reasoning_bytes: None,
        }
    }
}

impl ContextPolicy {
    pub fn validate(&self) -> Result<(), &'static str> {
        if self
            .inspection_reasoning_bytes
            .is_some_and(|n| !(1024..=16_777_216).contains(&n))
        {
            return Err("context_policy.inspection_reasoning_bytes is outside supported bounds");
        }
        Ok(())
    }

    pub(crate) fn active(&self) -> bool {
        self.scenario != Scenario::Off || self.inspection_reasoning_bytes.is_some()
    }

    // This is the v1 rendering contract. Changes require a new version; replay
    // must not substitute today's guidance for an older frozen request.
    pub(crate) fn suffix(&self) -> String {
        let guidance = match self.scenario {
            Scenario::Off => return String::new(),
            Scenario::Coding => {
                "Coding: locate symbols and files with bounded search, then read relevant ranges and necessary neighbors. Keep tool output bounded; expand when correctness requires it. Validate edits with focused checks. Never discard reasoning continuation state to save tokens. Only use effort/budget controls actually supported by the selected model; this policy does not set them."
            }
            Scenario::Document => {
                "Documents: inspect structure, read target blocks with necessary neighbors, edit locally, then check differences and consistency. Bind text references to the controlled path, observed version/fingerprint and line/block range; re-read and relocate after structural changes before writing. Whole-document reads are appropriate for global layout, references, tables of contents, complete summaries or format constraints. Use only capabilities declared by the available tools; no Office/PDF block editing is implied. Preserve originals and existing approval/path checks."
            }
        };
        let reason = if self.explain_read_scope {
            " Briefly explain why the chosen local range is sufficient, or why a whole-document read is necessary, before reading."
        } else {
            ""
        };
        format!("\n\nContext scenario guidance (v1):\n{guidance}{reason}")
    }

    pub(crate) fn candidate(&self, message: &Value) -> Option<Value> {
        let threshold = self.inspection_reasoning_bytes?;
        let bytes = message.get("reasoning_content")?.as_str()?.len();
        (bytes >= threshold).then(|| {
            json!({
                "version": 1,
                "reason": "canonical_reasoning_bytes_threshold",
                "scenario": self.scenario,
                "reasoning_bytes": bytes,
                "threshold_bytes": threshold,
                "advisory_only": true,
            })
        })
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct FrozenPolicy {
    pub(crate) version: u32,
    pub(crate) settings: ContextPolicy,
    pub(crate) system_offset: usize,
}

fn invalid() -> RpcError {
    RpcError::invalid_params("invalid frozen context policy or inspection candidate")
}

pub(crate) fn frozen(payload: &Value) -> Result<Option<FrozenPolicy>, RpcError> {
    let Some(value) = payload.get("context_policy") else {
        return Ok(None);
    };
    let policy: FrozenPolicy = serde_json::from_value(value.clone()).map_err(|_| invalid())?;
    // Runtime settings allow omitted defaults for old configuration files; a
    // frozen v1 policy must carry every field exactly as it was recorded.
    if serde_json::to_value(&policy).map_err(|_| invalid())? != *value {
        return Err(invalid());
    }
    if policy.version != 1
        || !policy.settings.active()
        || payload["purpose"] != "main"
        || !matches!(payload["projection_version"].as_u64(), Some(2..=4))
    {
        return Err(invalid());
    }
    policy.settings.validate().map_err(|_| invalid())?;
    Ok(Some(policy))
}

pub(crate) fn validate_snapshot(payload: &Value, system: &str) -> Result<(), RpcError> {
    if let Some(policy) = frozen(payload)? {
        let suffix = policy.settings.suffix();
        let end = policy
            .system_offset
            .checked_add(suffix.len())
            .ok_or_else(invalid)?;
        if system.get(policy.system_offset..end) != Some(suffix.as_str()) {
            return Err(invalid());
        }
    }
    Ok(())
}

pub(crate) fn validate_response(
    event: &JournalEvent,
    message: &Value,
    history: &[JournalEvent],
) -> Result<(), RpcError> {
    if event.kind != "model.response" {
        return Ok(());
    }
    let snapshot = history.iter().find(|snapshot| {
        snapshot.kind == "request.snapshot"
            && snapshot.payload["purpose"] == "main"
            && event.payload["snapshot_event_id"] == json!(snapshot.event_id)
    });
    let candidate = event.payload.get("inspection_candidate");
    let policy = snapshot.map(|s| frozen(&s.payload)).transpose()?.flatten();
    if candidate.is_none() && policy.is_none() {
        return Ok(());
    }
    let snapshot = snapshot.ok_or_else(invalid)?;
    if event.session_id != snapshot.session_id
        || event.payload["purpose"] != "main"
        || event.payload["run_id"] != snapshot.payload["run_id"]
        || event.payload["step_id"] != snapshot.payload["step_id"]
        || event
            .seq
            .parse::<u64>()
            .ok()
            .zip(snapshot.seq.parse::<u64>().ok())
            .is_none_or(|(e, s)| e <= s)
    {
        return Err(invalid());
    }
    let expected = policy.and_then(|policy| policy.settings.candidate(message));
    if candidate != expected.as_ref() {
        return Err(invalid());
    }
    Ok(())
}
