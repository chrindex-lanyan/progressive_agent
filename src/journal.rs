//! Persistence contracts only: records never grant permission to execute effects.
use crate::permission::PermissionMode;
use crate::prompts::PromptMode;
use crate::wire::RpcError;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JournalEvent {
    pub schema_version: u32,
    pub event_id: Uuid,
    pub session_id: Uuid,
    pub seq: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub created_at: String,
    pub payload: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checksum: Option<String>,
}

/// The envelope belongs to Core. The model-visible result (possibly an asset)
/// never decides admission. Older unknown receipts retain their review fence.
pub(crate) fn tool_result_requires_review(payload: &Value) -> bool {
    payload["requires_review"] != false
        && (payload["effect"] == "unknown"
            || matches!(
                payload["status"].as_str(),
                Some("unknown" | "outcome_unknown")
            ))
}

impl std::fmt::Debug for JournalEvent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JournalEvent")
            .field("schema_version", &self.schema_version)
            .field("event_id", &self.event_id)
            .field("session_id", &self.session_id)
            .field("seq", &self.seq)
            .field("kind", &self.kind)
            .field("created_at", &self.created_at)
            .field("payload", &"[redacted]")
            .field("checksum", &self.checksum)
            .finish()
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct EventDraft {
    pub event_id: Uuid,
    pub session_id: Uuid,
    pub kind: String,
    pub created_at: String,
    pub payload: Value,
}
impl std::fmt::Debug for EventDraft {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EventDraft")
            .field("event_id", &self.event_id)
            .field("session_id", &self.session_id)
            .field("kind", &self.kind)
            .field("created_at", &self.created_at)
            .field("payload", &"[redacted]")
            .finish()
    }
}
#[derive(Clone, Debug)]
pub enum AppendOutcome {
    Committed(JournalEvent),
    RejectedBeforeWrite(RpcError),
    Indeterminate { event_id: Uuid, error: RpcError },
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct AssetRef {
    pub sha256: String,
    pub bytes: u64,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct InputRecord {
    pub id: Uuid,
    pub session_id: Uuid,
    pub operation_id: Uuid,
    pub content: String,
    pub created_at: String,
    pub consumed_by: Option<Uuid>,
    #[serde(default, skip_serializing_if = "InputOrigin::is_user")]
    pub origin: InputOrigin,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<crate::images::InputImage>,
}
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct SessionControls {
    pub user_stopped: bool,
    pub budget_exhausted: bool,
    pub needs_review: bool,
}
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub enum ControlFlag {
    UserStopped,
    BudgetExhausted,
    NeedsReview,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RunRecord {
    pub id: Uuid,
    pub session_id: Uuid,
    pub status: String,
    pub reason: Option<String>,
    pub created_at: String,
    pub finished_at: Option<String>,
    pub steps: u64,
    pub requests: u64,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ApprovalRecord {
    pub id: Uuid,
    pub session_id: Uuid,
    pub call_id: Uuid,
    pub request: Value,
    pub status: String,
    pub reason: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct QuestionRecord {
    pub id: Uuid,
    pub session_id: Uuid,
    pub run_id: Uuid,
    pub step_id: Uuid,
    pub request: Value,
    pub status: String,
    pub answer: Option<Value>,
    pub reason: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct QuestionAnswerOutcome {
    pub question: QuestionRecord,
    pub outcome: String,
    pub replayed: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct QuestionCloseOutcome {
    pub question: QuestionRecord,
    pub changed: bool,
}

/// Impact is selected by trusted code, never by a payload's claimed authority.
/// Unknown kinds are rejected, including unknown audit kinds until understood.
pub(crate) fn event_impact(kind: &str) -> Option<&'static str> {
    Some(match kind {
        "user.message"
        | crate::team::MODE_EVENT
        | "reminder.injected"
        | "progress.reminder"
        | crate::context::CLOCK_NOTICE_EVENT
        | "kb.wrapup.reminder"
        | "goal.round"
        | "tool.repeat.reminder"
        | "request.snapshot"
        | crate::projection::CHECKPOINT_KIND
        | "model.request.started"
        | "model.response"
        | "model.failed" => "model_history",
        "run.started" | "run.finished" | "run.interrupted" => "run_state",
        "tool.intent" | "tool.started" | "tool.result" | "tool.late_evidence" => "effect_evidence",
        "approval.requested" | "approval.decided" | "question.requested" | "question.answered"
        | "question.closed" | "control.stop" | "control.resume" => "control_evidence",
        "audit.note"
        | "budget.opened"
        | "budget.admitted"
        | "budget.settled"
        | "context.summary"
        | crate::compaction::L2_CANDIDATE_EVENT
        | "injection.delivered"
        | "tasknode.updated"
        | "session.exported"
        | "session.archived"
        | "session.deleted"
        | "session.restored"
        | "session.settings.changed"
        | "session.permission.changed"
        | "session.title.updated"
        | "session.document_grant.access"
        | "session.asset_grant.access"
        | "skill.selection"
        | crate::blackboard::UPDATED_EVENT
        | "progress.updated"
        | "progress.failed"
        | "goal.changed"
        | "job.started"
        | "job.finished" => "audit_only",
        _ => return None,
    })
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum InputOrigin {
    #[default]
    User,
    OperatorVerification,
    TeamMessage,
    TeamCompletion,
    TeamManualCompletion,
    JobCompletion,
}
impl InputOrigin {
    pub fn is_user(&self) -> bool {
        *self == Self::User
    }

    /// Only a direct user/operator record grants ordinary tool authority.
    /// Team-originated inputs are informational and remain read-only alone.
    pub fn is_direct(&self) -> bool {
        matches!(self, Self::User | Self::OperatorVerification)
    }

    pub fn is_team(&self) -> bool {
        matches!(
            self,
            Self::TeamMessage | Self::TeamCompletion | Self::TeamManualCompletion
        )
    }
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ModelSelection {
    pub provider_id: String,
    pub model_id: String,
}
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SessionLifecycle {
    #[default]
    Active,
    Archived,
    Deleted,
}
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SessionMetadata {
    pub session_id: Uuid,
    pub lifecycle: SessionLifecycle,
    pub selection: Option<ModelSelection>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_level: Option<String>,
    pub system_prompt: Option<String>,
    #[serde(default)]
    pub prompt_mode: PromptMode,
    // The storage observation omits the default; live configuration reports it explicitly.
    #[serde(default, skip_serializing_if = "PermissionMode::is_workspace_write")]
    pub permission_mode: PermissionMode,
    pub revision: u64,
}
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SessionAction {
    Archive,
    Delete,
    Restore,
    SelectModel {
        selection: ModelSelection,
    },
    SetThinkingLevel {
        level: Option<String>,
        // Old v29 business audits did not carry a precondition. Preserve them
        // for replay; live management always supplies the revision.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected_revision: Option<u64>,
    },
    SetPrompt {
        prompt: Option<String>,
        #[serde(default)]
        mode: PromptMode,
    },
    SetPermissionMode {
        mode: PermissionMode,
        expected_revision: u64,
        confirm_dangerous: bool,
    },
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct SessionActionRecord {
    pub operation_id: Uuid,
    pub session_id: Uuid,
    pub action: SessionAction,
    pub metadata: SessionMetadata,
    pub event_id: Uuid,
    pub created_at: String,
}
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum VerificationResolution {
    ConfirmedNotExecuted,
    ConfirmedCompleted,
    AcknowledgedUnknown,
}
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct VerificationRecord {
    pub operation_id: Uuid,
    pub session_id: Uuid,
    pub call_id: Uuid,
    pub primary_event_id: Uuid,
    pub resolution: VerificationResolution,
    pub evidence: String,
    pub created_at: String,
    pub event_id: Uuid,
    pub input_id: Uuid,
}
impl std::fmt::Debug for SessionMetadata {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionMetadata")
            .field("session_id", &self.session_id)
            .field("lifecycle", &self.lifecycle)
            .field("selection", &self.selection)
            .field(
                "system_prompt",
                &self.system_prompt.as_ref().map(|_| "[redacted]"),
            )
            .field("prompt_mode", &self.prompt_mode)
            .field("permission_mode", &self.permission_mode)
            .field("revision", &self.revision)
            .finish()
    }
}
impl std::fmt::Debug for SessionAction {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Archive => f.write_str("Archive"),
            Self::Delete => f.write_str("Delete"),
            Self::Restore => f.write_str("Restore"),
            Self::SelectModel { selection } => f
                .debug_struct("SelectModel")
                .field("selection", selection)
                .finish(),
            Self::SetThinkingLevel { .. } => f.write_str("SetThinkingLevel"),
            Self::SetPermissionMode { mode, .. } => f
                .debug_struct("SetPermissionMode")
                .field("mode", mode)
                .finish(),
            Self::SetPrompt { prompt, mode } => f
                .debug_struct("SetPrompt")
                .field("prompt", &prompt.as_ref().map(|_| "[redacted]"))
                .field("mode", mode)
                .finish(),
        }
    }
}
impl std::fmt::Debug for VerificationRecord {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VerificationRecord")
            .field("operation_id", &self.operation_id)
            .field("session_id", &self.session_id)
            .field("call_id", &self.call_id)
            .field("primary_event_id", &self.primary_event_id)
            .field("resolution", &self.resolution)
            .field("evidence", &"[redacted]")
            .field("created_at", &self.created_at)
            .field("event_id", &self.event_id)
            .field("input_id", &self.input_id)
            .finish()
    }
}
impl std::fmt::Debug for InputRecord {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InputRecord")
            .field("id", &self.id)
            .field("session_id", &self.session_id)
            .field("operation_id", &self.operation_id)
            .field("origin", &self.origin)
            .field("content", &"[redacted]")
            .field("created_at", &self.created_at)
            .field("consumed_by", &self.consumed_by)
            .finish()
    }
}
