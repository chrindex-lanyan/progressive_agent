//! Team collaboration vertical slice: team/member, task board, blackboard and messages.
//!
//! Persistence is owned by `storage::team` (SQLite v12). Existing member runs
//! remain single provider requests; opt-in member tool-loop runs persist their
//! canonical steps and tool intent/result evidence. Team delivery and waits
//! are limited to the leader–member relationship.
pub use crate::blackboard::{
    MAX_BOARD_KEY_BYTES, MAX_BOARD_TEXT_BYTES, valid_board_key, valid_board_text,
};
use crate::journal::ModelSelection;
pub use crate::task_validation::acyclic;
use crate::task_validation::nonempty_bounded;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

pub(crate) mod evidence;

pub(crate) const MODE_EVENT: &str = "team.mode.changed";
pub(crate) const SPAWN_TOOL: &str = "team.spawn";
pub(crate) const ARCHIVE_TOOL: &str = "team.archive";
pub(crate) const STOP_TOOL: &str = "team.stop";
pub(crate) const MESSAGE_TOOL: &str = "team.message";
pub(crate) const WAIT_TOOL: &str = "team.wait";
pub(crate) const LEGACY_CREATION_TOOL: &str = "team.member.create";
pub(crate) const LEGACY_MESSAGE_SEND_TOOL: &str = "team.message.send";
pub(crate) const MEMBER_MESSAGE_WAKE_INPUT: &str =
    "Respond to the pending message from your team lead.";

fn mode_change_payload_for(
    previous: bool,
    enabled: bool,
    tool_changed: bool,
    at: &str,
    tool: &str,
) -> Result<Value, crate::wire::RpcError> {
    if previous == enabled {
        return Err(crate::wire::RpcError::invalid_params(
            "team mode did not change",
        ));
    }
    let (added, removed, message) = if tool_changed {
        let (mode, action) = if enabled {
            ("enabled", "added")
        } else {
            ("disabled", "removed")
        };
        let content = format!(
            "Team mode is now {mode} for this session. Main tools {action}: {tool}. Use only tools offered in the current request; this notice grants no permission."
        );
        let message = crate::context::render_harness_message(
            crate::context::HarnessOrigin::SystemReminder,
            at,
            at,
            &content,
        )?;
        (
            if enabled { vec![tool] } else { vec![] },
            if enabled { vec![] } else { vec![tool] },
            message,
        )
    } else {
        (vec![], vec![], Value::Null)
    };
    Ok(
        serde_json::json!({"previous_enabled":previous,"enabled":enabled,
        "added_tools":added,"removed_tools":removed,"message":message}),
    )
}

pub(crate) fn mode_change_payload(
    previous: bool,
    enabled: bool,
    tool_changed: bool,
    at: &str,
) -> Result<Value, crate::wire::RpcError> {
    mode_change_payload_for(previous, enabled, tool_changed, at, SPAWN_TOOL)
}

pub(crate) fn validate_mode_change(
    payload: &Value,
    at: &str,
) -> Result<(bool, bool), crate::wire::RpcError> {
    let invalid = || crate::wire::RpcError::invalid_params("invalid team mode change");
    let previous = payload["previous_enabled"].as_bool().ok_or_else(invalid)?;
    let enabled = payload["enabled"].as_bool().ok_or_else(invalid)?;
    let has_message = !payload["message"].is_null();
    let matches_current =
        &mode_change_payload_for(previous, enabled, has_message, at, SPAWN_TOOL)? == payload;
    let matches_legacy =
        &mode_change_payload_for(previous, enabled, has_message, at, LEGACY_CREATION_TOOL)?
            == payload;
    if !matches_current && !matches_legacy {
        return Err(invalid());
    }
    Ok((previous, enabled))
}

pub const MAX_MEMBER_NAME_BYTES: usize = 64;
pub const MAX_MEMBER_CONTEXT_BYTES: usize = 8192;
/// Durable member tool-intent arguments are bounded independently of the
/// workspace tool schema; larger calls must be refused before they reach the
/// storage layer. Allows a 256 KiB team message body plus JSON escaping overhead.
pub(crate) const MAX_MEMBER_TOOL_ARGUMENT_BYTES: usize = 512 * 1024;
pub const DEFAULT_MAX_TEAM_MEMBERS: usize = 8;
pub const MAX_TEAM_MEMBERS: usize = 32;
pub const MAX_MESSAGE_BYTES: usize = 256 * 1024;
pub const MAX_MEMBER_OUTPUT_BYTES: usize = 256 * 1024;
pub const MAX_TASK_SUBJECT_BYTES: usize = 256;
pub const MAX_TASK_DESCRIPTION_BYTES: usize = 8192;
pub const MAX_TASK_DEPENDENCIES: usize = 64;
pub const MAX_WRITE_SCOPES: usize = 64;
/// A task has one initial attempt plus at most one admitted redispatch.
pub const MAX_TASK_ATTEMPTS: u32 = 2;
pub const MAX_SCOPE_BYTES: usize = 256;
pub const MAX_BOARD_LINK_BYTES: usize = 4096;
pub const DEFAULT_BOARD_LOCK_TTL_MS: u64 = 60_000;
pub const MAX_BOARD_LOCK_TTL_MS: u64 = 3_600_000;
pub const MEMBER_HISTORY_LIMIT: usize = 50;
pub const MEMBER_HISTORY_BYTES: usize = 768 * 1024;
/// Maximum number of running-member inbox messages delivered at one step
/// boundary. Anything above the cap stays above the drain cursor and is offered
/// again at a later boundary instead of enlarging one request without bound.
pub const MAX_INBOX_MESSAGES_PER_STEP: usize = 4;
/// Byte budget for messages delivered at one step boundary. A single message may
/// exceed it because the message bound is 256 KiB; the cap then applies to the
/// following messages of the same boundary.
pub const MAX_INBOX_BYTES_PER_STEP: usize = 256 * 1024;

pub const MEMBER_ROLE_LEADER: &str = "leader";
pub const MEMBER_ROLE_MEMBER: &str = "member";
/// Tools whose durable `started` evidence has no external side effect.
/// Shared by the member tool loop and storage terminal/recovery paths.
pub(crate) const MEMBER_READ_ONLY_TOOL_NAMES: [&str; 6] = [
    "file.read",
    "file.list",
    "file.glob",
    "file.search",
    crate::tools::GIT_DIFF_TOOL,
    "help",
];
/// Member tools that may mutate the shared workspace or execute commands.
/// Their started evidence remains `unknown` until a completed result confirms
/// the effect; they are never treated as read-only by recovery settlement.
pub(crate) const MEMBER_MUTATING_TOOL_NAMES: [&str; 3] =
    ["file.write", "file.edit", "command.execute"];
pub const MEMBER_STATUS_ACTIVE: &str = "active";
pub const MEMBER_STATUS_STOPPED: &str = "stopped";
pub const ASSIGNMENT_MODE_AUTO: &str = "auto";
pub const ASSIGNMENT_MODE_MANUAL: &str = "manual";
pub const TASK_STATUSES: [&str; 5] = [
    "pending",
    "in_progress",
    "completed",
    "blocked",
    "cancelled",
];
pub const BOARD_LOCK_MODE_WRITE: &str = "write";

/// A team name is a display label unique inside one team; the leader name is reserved.
pub fn valid_member_name(name: &str) -> bool {
    nonempty_bounded(name, MAX_MEMBER_NAME_BYTES)
        && name.trim() == name
        && name != MEMBER_ROLE_LEADER
        && !name.chars().any(char::is_control)
}

pub fn valid_member_context(context: &str) -> bool {
    context.len() <= MAX_MEMBER_CONTEXT_BYTES
        && !context
            .chars()
            .any(|c| c.is_control() && c != '\n' && c != '\t')
}

pub fn valid_thinking_level(level: &str) -> bool {
    nonempty_bounded(level, 64) && level.trim() == level && !level.chars().any(char::is_control)
}

pub fn valid_task_status(status: &str) -> bool {
    TASK_STATUSES.contains(&status)
}

/// Exact JSON-encoded byte length of `s` (including surrounding quotes `"..."`),
/// matching `serde_json::to_string(s).len()` with zero heap allocation.
pub(crate) fn json_string_encoded_len(s: &str) -> usize {
    let mut len = 2usize;
    for b in s.bytes() {
        len += match b {
            b'"' | b'\\' | 0x08 | 0x0c | b'\n' | b'\r' | b'\t' => 2,
            0x00..=0x1f => 6,
            _ => 1,
        };
    }
    len
}

/// Longest UTF-8 prefix of `s` whose JSON-encoded byte length (including quotes)
/// is at most `max_encoded`, plus whether truncation occurred.
pub(crate) fn truncate_str_to_json_encoded_len(s: &str, max_encoded: usize) -> (&str, bool) {
    if max_encoded < 2 {
        return ("", !s.is_empty());
    }
    let mut encoded = 2usize;
    let mut last_fit = 0usize;
    for (idx, ch) in s.char_indices() {
        let ch_len = match ch {
            '"' | '\\' | '\x08' | '\x0c' | '\n' | '\r' | '\t' => 2,
            '\x00'..='\x1f' => 6,
            _ => ch.len_utf8(),
        };
        if encoded + ch_len > max_encoded {
            return (&s[..last_fit], true);
        }
        encoded += ch_len;
        last_fit = idx + ch.len_utf8();
    }
    (s, false)
}

pub fn valid_message(content: &str) -> bool {
    // Keep 4 KiB envelope headroom inside MAX_MEMBER_TOOL_ARGUMENT_BYTES (512 KiB).
    nonempty_bounded(content, MAX_MESSAGE_BYTES)
        && json_string_encoded_len(content) <= MAX_MESSAGE_BYTES * 2 - 4096
}

/// A blackboard link is a workspace-relative reference only. It is never fetched.
pub fn valid_relative_link(link: &str) -> bool {
    if link.is_empty()
        || link.len() > MAX_BOARD_LINK_BYTES
        || link.trim() != link
        || link.chars().any(char::is_control)
        || link.contains("://")
        || link.starts_with('/')
        || link.starts_with('\\')
        || link.starts_with('~')
        || (link.len() >= 2 && link.as_bytes()[1] == b':')
    {
        return false;
    }
    !link.split(['/', '\\']).any(|part| part == "..")
}

pub fn valid_task_subject(subject: &str) -> bool {
    nonempty_bounded(subject, MAX_TASK_SUBJECT_BYTES)
        && subject.trim() == subject
        && !subject.chars().any(char::is_control)
}

pub fn valid_task_description(description: &str) -> bool {
    description.len() <= MAX_TASK_DESCRIPTION_BYTES
        && !description
            .chars()
            .any(|c| c.is_control() && c != '\n' && c != '\t')
}

/// The one canonical task input used by admission, auto candidates and
/// dispatches. It intentionally does not trim either field.
pub fn task_input(subject: &str, description: &str) -> String {
    if description.is_empty() {
        subject.to_owned()
    } else {
        format!("{subject}\n\n{description}")
    }
}

pub fn valid_write_scope(scope: &str) -> bool {
    nonempty_bounded(scope, MAX_SCOPE_BYTES) && !scope.chars().any(char::is_control)
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Team {
    pub id: Uuid,
    pub root_session_id: Uuid,
    pub leader_member_id: Uuid,
    pub revision: u64,
    pub created_at: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct TeamMember {
    pub id: Uuid,
    pub team_id: Uuid,
    pub name: String,
    pub role: String,
    pub model_selection: Option<ModelSelection>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_level: Option<String>,
    /// A lifetime restriction on this member. Otherwise follow the session.
    #[serde(default)]
    pub read_only: bool,
    pub status: String,
    pub context: String,
    pub revision: u64,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Clone, Debug)]
pub struct SendMessageOutcome {
    pub message: TeamMessage,
    pub leader_directed: bool,
    pub(crate) inserted: bool,
    pub(crate) committed_call: Option<MemberToolCall>,
}

pub(crate) fn member_message_result(id: Uuid) -> Value {
    serde_json::json!({
        "status":"completed","effect":"confirmed","artifacts":[],
        "result":{"message_id":id,"sent_to_leader":true}
    })
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct TeamMessage {
    pub id: Uuid,
    pub team_id: Uuid,
    pub member_id: Option<Uuid>,
    pub sender_member_id: Option<Uuid>,
    pub recipient_member_id: Option<Uuid>,
    pub role: String,
    pub content: String,
    pub status: String,
    pub created_at: String,
}

/// Identity of the durable object a leader wait refers to. The storage layer
/// resolves it inside the session's own team and never across teams.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum MemberWaitTarget {
    Run(Uuid),
    Message(Uuid),
    Task(Uuid),
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct TeamTask {
    pub id: Uuid,
    pub team_id: Uuid,
    pub subject: String,
    pub description: String,
    pub status: String,
    pub assignment_mode: String,
    /// Explicit opt-in for the member tool loop. Omitted/legacy rows are false.
    #[serde(default)]
    pub tools: bool,
    pub owner_member_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preferred_member_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preferred_model: Option<ModelSelection>,
    pub blocked_by: Vec<Uuid>,
    pub write_scopes: Vec<String>,
    pub priority: i64,
    pub revision: u64,
    pub created_at: String,
    pub updated_at: String,
}

/// Field names intentionally use `TaskSave` at the RPC boundary. A save without
/// an id creates; a save with an id replaces the stored fields and requires
/// `expected_revision` at the call site.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskSave {
    #[serde(default)]
    pub id: Option<Uuid>,
    #[serde(alias = "title")]
    pub subject: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub assignment_mode: Option<String>,
    /// None preserves the stored value on update and defaults to false on create.
    #[serde(default)]
    pub tools: Option<bool>,
    #[serde(default)]
    pub owner_member_id: Option<Uuid>,
    /// Explicitly release an owner; None alone preserves it on partial update.
    #[serde(default)]
    pub clear_owner: bool,
    #[serde(default)]
    pub preferred_member_id: Option<Uuid>,
    #[serde(default)]
    pub clear_preferred_member: bool,
    #[serde(default)]
    pub preferred_model: Option<ModelSelection>,
    #[serde(default)]
    pub clear_preferred_model: bool,
    #[serde(default)]
    pub blocked_by: Vec<Uuid>,
    /// Explicitly remove every dependency; an empty list alone preserves them.
    #[serde(default)]
    pub clear_blocked_by: bool,
    #[serde(default)]
    pub write_scopes: Vec<String>,
    #[serde(default)]
    pub priority: Option<i64>,
    /// Accepted for clients that echo a stored revision. The RPC-level
    /// `expected_revision` remains authoritative; this field is only a fallback.
    #[serde(default)]
    pub revision: Option<u64>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct BoardEntry {
    pub id: Uuid,
    pub team_id: Uuid,
    pub key: String,
    pub text: Option<String>,
    pub relative_link: Option<String>,
    pub revision: u64,
    pub created_by: Option<Uuid>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct BoardLock {
    pub team_id: Uuid,
    pub key: String,
    pub mode: String,
    pub lock_token: Uuid,
    pub owner_member_id: Option<Uuid>,
    pub expires_at: String,
    pub created_at: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct BoardView {
    pub entries: Vec<BoardEntry>,
    pub locks: Vec<BoardLock>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_key: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, PartialEq, Eq)]
pub struct BoardHistoryPage {
    pub revisions: Vec<BoardHistoryEntry>,
    pub next_revision: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_id: Option<Uuid>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct BoardHistoryEntry {
    pub id: Uuid,
    pub team_id: Uuid,
    pub key: String,
    pub revision: u64,
    pub text: Option<String>,
    pub relative_link: Option<String>,
    pub actor_member_id: Option<Uuid>,
    pub operation: String,
    pub created_at: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct MemberRun {
    pub id: Uuid,
    pub team_id: Uuid,
    pub member_id: Uuid,
    pub task_id: Option<Uuid>,
    pub dispatch_id: Option<Uuid>,
    pub attempt: u64,
    pub status: String,
    pub selection: Option<ModelSelection>,
    pub input: String,
    pub output: Option<String>,
    pub finish_reason: Option<String>,
    pub usage: Option<Value>,
    pub error_kind: Option<String>,
    pub error_code: Option<String>,
    pub http_status: Option<u16>,
    /// True only for an explicitly admitted tool-loop run.
    #[serde(default)]
    pub tools: bool,
    #[serde(default)]
    pub steps_used: u64,
    #[serde(default)]
    pub requests_used: u64,
    #[serde(default)]
    pub tools_used: u64,
    #[serde(default)]
    pub active_ms: u64,
    pub created_at: String,
    pub finished_at: Option<String>,
}

/// Durable provider-step evidence. It deliberately omits request and response
/// bodies from ordinary DTO surfaces; those remain private storage columns.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct MemberStep {
    pub id: Uuid,
    pub team_id: Uuid,
    pub member_id: Uuid,
    pub run_id: Uuid,
    pub step_index: u32,
    pub request_sha256: String,
    pub finish_reason: Option<String>,
    pub usage: Option<Value>,
    pub error_kind: Option<String>,
    pub error_code: Option<String>,
    pub http_status: Option<u16>,
    pub created_at: String,
    pub completed_at: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct MemberStepError {
    pub kind: String,
    pub code: String,
    pub http_status: Option<u16>,
}

/// Public tool-call evidence. arguments and result bodies are private columns
/// and must never be returned by activity or RPC projections.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct MemberToolCall {
    pub id: Uuid,
    pub team_id: Uuid,
    pub member_id: Uuid,
    pub run_id: Uuid,
    pub step_index: u32,
    pub provider_tool_id: String,
    pub tool_name: String,
    pub status: String,
    pub risk: Option<String>,
    pub effect: Option<String>,
    pub format_error: bool,
    pub created_at: String,
    pub started_at: Option<String>,
    pub finished_at: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct MemberRunProgress {
    pub steps_used: u64,
    pub requests_used: u64,
    pub tools_used: u64,
    pub active_ms: u64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct MemberReplayReport {
    pub run_id: Uuid,
    pub member_id: Uuid,
    pub tools: bool,
    pub steps: usize,
    pub tool_calls: usize,
    pub ok: bool,
    pub issues: Vec<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct TeamRecoveryReport {
    pub orphaned_dispatches: usize,
    pub orphaned_runs: usize,
    pub completions: usize,
    #[serde(default)]
    pub interrupted_tools: usize,
    #[serde(default)]
    pub unknown_tools: usize,
    /// Claim-only rows returned to the pending manual queue. A legitimate
    /// operator reservation never has a claim marker and is never counted.
    #[serde(default)]
    pub released_claims: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct FinalizedRun {
    pub run: MemberRun,
    pub late: bool,
    pub completion_id: Option<Uuid>,
    /// Derived from the same-id automatic or manual completion input; proves enqueue only.
    #[serde(default)]
    pub notice_input_id: Option<Uuid>,
    pub completion_status: Option<String>,
    /// Current task status after this finalize, read back rather than assumed.
    /// `None` when the run has no task.
    pub task_status: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct TeamActivity {
    pub members: Vec<MemberActivity>,
    pub active_dispatches: Vec<DispatchView>,
    pub active_runs: Vec<ActiveRunView>,
    pub recent_completions: Vec<CompletionView>,
    /// Bounded, content-free tool evidence for the activity projection.
    #[serde(default)]
    pub recent_tools: Vec<MemberToolCall>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct MemberActivity {
    pub member_id: Uuid,
    pub name: String,
    pub state: String,
    pub active_dispatch_id: Option<Uuid>,
    pub active_run_id: Option<Uuid>,
    pub lease_deadline: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct DispatchView {
    pub id: Uuid,
    pub task_id: Uuid,
    pub member_id: Uuid,
    pub run_id: Uuid,
    pub status: String,
    pub attempt: u64,
    pub process_epoch: String,
    pub lease_deadline: Option<String>,
    pub created_at: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ActiveRunView {
    pub id: Uuid,
    pub member_id: Uuid,
    pub task_id: Option<Uuid>,
    pub status: String,
    #[serde(default)]
    pub tools: bool,
    #[serde(default)]
    pub steps_used: u64,
    #[serde(default)]
    pub requests_used: u64,
    #[serde(default)]
    pub tools_used: u64,
    #[serde(default)]
    pub active_ms: u64,
    pub created_at: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct CompletionView {
    pub id: Uuid,
    pub member_id: Uuid,
    pub run_id: Uuid,
    pub task_id: Option<Uuid>,
    pub status: String,
    pub summary: String,
    pub error_kind: Option<String>,
    pub error_code: Option<String>,
    pub created_at: String,
    /// Same-id automatic or task-linked manual completion input, when atomically enqueued.
    #[serde(default)]
    pub notice_input_id: Option<Uuid>,
    /// True when the durable notice body carries a non-empty full report. The
    /// list endpoint deliberately stays small and never returns the report.
    #[serde(default)]
    pub has_full_report: bool,
}

pub const COMPLETION_NOTICE_VERSION: u32 = 1;
/// A completion notice is its own transport artifact: it may carry the full
/// member report, unlike ordinary team messages, so it has a separate bound.
pub const MAX_COMPLETION_NOTICE_BYTES: usize = 512 * 1024;
pub const MAX_COMPLETION_REPORT_BYTES: usize = 256 * 1024;
const REPORT_TRUNCATION_MARKER: &str =
    "\n\n[Harness: member report truncated to fit the completion notice size limit]";
const MAX_COMPLETION_NOTICE_ERROR_CHARS: usize = 256;

fn skip_false(value: &bool) -> bool {
    !*value
}

fn bounded_completion_report(report: Option<&str>) -> Option<&str> {
    report.filter(|value| !value.trim().is_empty())
}

/// Find the longest report prefix whose canonical notice still fits the
/// independent completion-notice bound, appending a visible truncation marker.
/// The caller supplies the canonical encoder so identity fields and JSON
/// escaping are part of the measurement.
fn truncate_completion_report(report: &str, fits: impl Fn(&str) -> bool) -> Option<String> {
    if fits(report) {
        return Some(report.to_owned());
    }
    let chars: Vec<char> = report.chars().collect();
    let mut low = 0usize;
    let mut high = chars.len();
    while low < high {
        let mid = (low + high).div_ceil(2);
        let mut candidate: String = chars[..mid].iter().collect();
        candidate.push_str(REPORT_TRUNCATION_MARKER);
        if fits(&candidate) {
            low = mid;
        } else {
            high = mid - 1;
        }
    }
    if low == 0 {
        return None;
    }
    let mut candidate: String = chars[..low].iter().collect();
    candidate.push_str(REPORT_TRUNCATION_MARKER);
    Some(candidate)
}

/// Build the canonical JSON notice for a taskless member run completion,
/// carrying up to `MAX_COMPLETION_REPORT_BYTES` (256 KiB) of `untrusted_report`
/// when completed and fitting inside `MAX_COMPLETION_NOTICE_BYTES` (512 KiB).
pub fn encode_member_message_completion_notice(
    run_id: Uuid,
    member_id: Uuid,
    status: &str,
    error_code: Option<&str>,
    summary: &str,
    report: Option<&str>,
) -> String {
    let encode_payload = |report_text: Option<&str>, truncated: bool| -> String {
        let mut obj = serde_json::Map::new();
        obj.insert(
            "kind".into(),
            serde_json::json!("member_message_completion"),
        );
        obj.insert("run_id".into(), serde_json::json!(run_id));
        obj.insert("member_id".into(), serde_json::json!(member_id));
        obj.insert("status".into(), serde_json::json!(status));
        obj.insert("error_code".into(), serde_json::json!(error_code));
        // The automatic summary is the first 1024 characters of the answer.
        // Only omit it when those exact bytes are already in the delivered report.
        if report_text.is_none_or(|text| !text.starts_with(summary)) {
            obj.insert("untrusted_summary".into(), serde_json::json!(summary));
        }
        if let Some(text) = report_text {
            obj.insert("untrusted_report".into(), serde_json::json!(text));
            if truncated {
                obj.insert("untrusted_report_truncated".into(), serde_json::json!(true));
            }
        }
        Value::Object(obj).to_string()
    };
    let report = (status == "completed").then_some(report).flatten();
    let Some(report) = bounded_completion_report(report) else {
        return encode_payload(None, false);
    };
    if report.len() <= MAX_COMPLETION_REPORT_BYTES {
        let direct = encode_payload(Some(report), false);
        if direct.len() <= MAX_COMPLETION_NOTICE_BYTES {
            return direct;
        }
    }
    truncate_completion_report(report, |candidate| {
        candidate.len() <= MAX_COMPLETION_REPORT_BYTES
            && encode_payload(Some(candidate), true).len() <= MAX_COMPLETION_NOTICE_BYTES
    })
    .map_or_else(
        || encode_payload(None, false),
        |clipped| encode_payload(Some(&clipped), true),
    )
}

/// Extract the full report from a `member_message_completion` notice stored
/// under `origin = 'team_message'`, verifying its identity and truncation fields.
pub fn parse_member_message_completion_report(
    content: &str,
    expected_run_id: Uuid,
    expected_member_id: Uuid,
) -> Result<Option<(String, bool)>, &'static str> {
    let value: Value =
        serde_json::from_str(content).map_err(|_| "member message completion notice is invalid")?;
    let Some(obj) = value.as_object() else {
        return Err("member message completion notice must be an object");
    };
    if obj.get("kind").and_then(Value::as_str) != Some("member_message_completion") {
        return Ok(None);
    }
    let notice_run = obj
        .get("run_id")
        .and_then(Value::as_str)
        .and_then(|s| Uuid::parse_str(s).ok());
    let notice_member = obj
        .get("member_id")
        .and_then(Value::as_str)
        .and_then(|s| Uuid::parse_str(s).ok());
    if notice_run != Some(expected_run_id) || notice_member != Some(expected_member_id) {
        return Err("member message completion notice identity mismatch");
    }
    let status = obj.get("status").and_then(Value::as_str);
    let Some(report) = obj.get("untrusted_report") else {
        return Ok(None);
    };
    if status != Some("completed") {
        return Err("non-completed member message notice must not carry a report");
    }
    let Some(report) = report.as_str() else {
        return Err("member message completion report must be a string");
    };
    if report.trim().is_empty() || report.len() > MAX_COMPLETION_REPORT_BYTES {
        return Err("member message completion report is blank or too long");
    }
    let truncated = match obj.get("untrusted_report_truncated") {
        None => false,
        Some(Value::Bool(flag)) => *flag,
        Some(_) => return Err("member message completion truncation flag must be a boolean"),
    };
    if truncated && !report.ends_with(REPORT_TRUNCATION_MARKER) {
        return Err("truncated member message completion report lacks marker");
    }
    Ok(Some((report.to_owned(), truncated)))
}

/// Authoritative fields used to construct and validate one automatic terminal
/// notice. It deliberately excludes member names and provider finish reasons.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompletionNoticeSource {
    pub completion_id: Uuid,
    pub team_id: Uuid,
    pub member_id: Uuid,
    pub run_id: Uuid,
    pub task_id: Uuid,
    pub status: String,
    pub summary: String,
    pub error_kind: Option<String>,
    pub error_code: Option<String>,
    pub error_kind_truncated: bool,
    pub error_code_truncated: bool,
    pub created_at: String,
    /// Full member final answer, verbatim. Never synthesized from the summary.
    pub untrusted_report: Option<String>,
    pub untrusted_report_truncated: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct CompletionNoticeBody {
    notice_version: u32,
    completion_id: Uuid,
    team_id: Uuid,
    member_id: Uuid,
    run_id: Uuid,
    task_id: Uuid,
    status: String,
    created_at: String,
    summary: String,
    error_kind: Option<String>,
    error_code: Option<String>,
    error_kind_truncated: bool,
    error_code_truncated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    untrusted_report: Option<String>,
    #[serde(default, skip_serializing_if = "skip_false")]
    untrusted_report_truncated: bool,
}

fn completion_error_fallback(value: Option<&String>, fallback: &str) -> String {
    value
        .filter(|value| !value.trim().is_empty())
        .cloned()
        .unwrap_or_else(|| fallback.to_owned())
}

fn completion_error_excerpt(value: &str) -> String {
    value
        .chars()
        .take(MAX_COMPLETION_NOTICE_ERROR_CHARS)
        .collect()
}

impl CompletionNoticeSource {
    /// Construct from a durable auto completion. Blank legacy failure fields
    /// retain the completion but use stable notice fallbacks.
    pub fn from_completion(
        team_id: Uuid,
        completion: &CompletionView,
        report: Option<&str>,
    ) -> Result<Self, &'static str> {
        let task_id = completion
            .task_id
            .ok_or("automatic completion task is missing")?;
        let (error_kind, error_code) = match completion.status.as_str() {
            "completed" => {
                if completion.error_kind.is_some() || completion.error_code.is_some() {
                    return Err("completed notice contains error fields");
                }
                (None, None)
            }
            "failed" => (
                Some(completion_error_fallback(
                    completion.error_kind.as_ref(),
                    "provider",
                )),
                Some(completion_error_fallback(
                    completion.error_code.as_ref(),
                    "member_run_failed",
                )),
            ),
            _ => return Err("completion status is not eligible for a notice"),
        };
        let error_kind_truncated = error_kind
            .as_ref()
            .is_some_and(|value| value.chars().count() > MAX_COMPLETION_NOTICE_ERROR_CHARS);
        let error_code_truncated = error_code
            .as_ref()
            .is_some_and(|value| value.chars().count() > MAX_COMPLETION_NOTICE_ERROR_CHARS);
        let source = Self {
            completion_id: completion.id,
            team_id,
            member_id: completion.member_id,
            run_id: completion.run_id,
            task_id,
            status: completion.status.clone(),
            summary: completion.summary.clone(),
            error_kind,
            error_code,
            error_kind_truncated,
            error_code_truncated,
            created_at: completion.created_at.clone(),
            untrusted_report: bounded_completion_report(report).map(str::to_owned),
            untrusted_report_truncated: false,
        };
        source.validate()?;
        Ok(source)
    }

    /// Parse a frozen body for replay. Canonical serialization is checked by
    /// the renderer so formatting/key-order/body-source disagreements fail.
    pub(crate) fn from_notice_content(content: &str) -> Result<Self, serde_json::Error> {
        let body: CompletionNoticeBody = serde_json::from_str(content)?;
        if body.notice_version != COMPLETION_NOTICE_VERSION {
            return Err(<serde_json::Error as serde::de::Error>::custom(
                "unsupported completion notice version",
            ));
        }
        Ok(Self {
            completion_id: body.completion_id,
            team_id: body.team_id,
            member_id: body.member_id,
            run_id: body.run_id,
            task_id: body.task_id,
            status: body.status,
            summary: body.summary,
            error_kind: body.error_kind,
            error_code: body.error_code,
            error_kind_truncated: body.error_kind_truncated,
            error_code_truncated: body.error_code_truncated,
            created_at: body.created_at,
            untrusted_report: body.untrusted_report,
            untrusted_report_truncated: body.untrusted_report_truncated,
        })
    }

    pub fn validate(&self) -> Result<(), &'static str> {
        if self.completion_id.is_nil()
            || self.team_id.is_nil()
            || self.member_id.is_nil()
            || self.run_id.is_nil()
            || self.task_id.is_nil()
        {
            return Err("completion notice contains a nil identity");
        }
        if !matches!(self.status.as_str(), "completed" | "failed") {
            return Err("completion notice status is unsupported");
        }
        if self.summary.trim().is_empty() || self.summary.chars().count() > 1024 {
            return Err("completion notice summary is blank or too long");
        }
        if self.created_at.trim().is_empty() {
            return Err("completion notice creation time is missing");
        }
        match self.untrusted_report.as_deref() {
            Some(report) => {
                if self.status != "completed" {
                    return Err("failed completion notice carries a report");
                }
                if report.trim().is_empty() || report.len() > MAX_COMPLETION_REPORT_BYTES {
                    return Err("completion notice report is blank or too long");
                }
                if self.untrusted_report_truncated && !report.ends_with(REPORT_TRUNCATION_MARKER) {
                    return Err("completion notice report truncation flag is inconsistent");
                }
            }
            None if self.untrusted_report_truncated => {
                return Err("completion notice has a dangling report truncation flag");
            }
            None => {}
        }
        match self.status.as_str() {
            "completed"
                if self.error_kind.is_some()
                    || self.error_code.is_some()
                    || self.error_kind_truncated
                    || self.error_code_truncated =>
            {
                return Err("completed notice contains error fields");
            }
            "failed"
                if self
                    .error_kind
                    .as_ref()
                    .is_none_or(|value| value.trim().is_empty())
                    || self
                        .error_code
                        .as_ref()
                        .is_none_or(|value| value.trim().is_empty()) =>
            {
                return Err("failed notice requires error fields");
            }
            _ => {}
        }
        for (value, truncated) in [
            (self.error_kind.as_ref(), self.error_kind_truncated),
            (self.error_code.as_ref(), self.error_code_truncated),
        ] {
            let Some(value) = value else {
                if truncated {
                    return Err("completion notice has a dangling truncation flag");
                }
                continue;
            };
            let chars = value.chars().count();
            if (truncated && chars < MAX_COMPLETION_NOTICE_ERROR_CHARS)
                || (!truncated && chars > MAX_COMPLETION_NOTICE_ERROR_CHARS)
            {
                return Err("completion notice truncation flag is inconsistent");
            }
        }
        Ok(())
    }

    /// JSON Value serialization of this flat scalar struct is total in
    /// practice. An unexpected serializer failure yields an empty string,
    /// which storage/render validation rejects instead of panicking.
    pub fn notice_content(&self) -> String {
        let direct = self.encode_notice(
            self.untrusted_report.as_deref(),
            self.untrusted_report_truncated,
        );
        if direct.len() <= MAX_COMPLETION_NOTICE_BYTES {
            return direct;
        }
        let Some(report) = self.untrusted_report.as_deref() else {
            return String::new();
        };
        truncate_completion_report(report, |candidate| {
            candidate.len() <= MAX_COMPLETION_REPORT_BYTES
                && self.encode_notice(Some(candidate), true).len() <= MAX_COMPLETION_NOTICE_BYTES
        })
        .map_or_else(String::new, |report| {
            self.encode_notice(Some(&report), true)
        })
    }

    fn encode_notice(&self, report: Option<&str>, report_truncated: bool) -> String {
        let body = CompletionNoticeBody {
            notice_version: COMPLETION_NOTICE_VERSION,
            completion_id: self.completion_id,
            team_id: self.team_id,
            member_id: self.member_id,
            run_id: self.run_id,
            task_id: self.task_id,
            status: self.status.clone(),
            created_at: self.created_at.clone(),
            summary: self.summary.clone(),
            error_kind: self.error_kind.as_deref().map(completion_error_excerpt),
            error_code: self.error_code.as_deref().map(completion_error_excerpt),
            error_kind_truncated: self.error_kind_truncated,
            error_code_truncated: self.error_code_truncated,
            untrusted_report: report.map(str::to_owned),
            untrusted_report_truncated: report_truncated,
        };
        serde_json::to_string(&body).unwrap_or_default()
    }
}

pub const MANUAL_COMPLETION_NOTICE_VERSION: u32 = 1;
pub const MANUAL_COMPLETION_NOTICE_PRODUCER: &str = "manual_member_invoke";

/// Independent execution authority for a task-linked manual terminal notice.
/// Automatic completion v1 deliberately uses a separate source and body.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ManualCompletionNoticeSource {
    pub completion_id: Uuid,
    pub team_id: Uuid,
    pub member_id: Uuid,
    pub run_id: Uuid,
    pub task_id: Uuid,
    pub attempt: u64,
    pub status: String,
    pub summary: String,
    pub error_kind: Option<String>,
    pub error_code: Option<String>,
    pub error_kind_truncated: bool,
    pub error_code_truncated: bool,
    pub created_at: String,
    /// Full member final answer, verbatim. Never synthesized from the summary.
    pub untrusted_report: Option<String>,
    pub untrusted_report_truncated: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct ManualCompletionNoticeBody {
    manual_notice_version: u32,
    producer: String,
    completion_id: Uuid,
    team_id: Uuid,
    member_id: Uuid,
    run_id: Uuid,
    task_id: Uuid,
    attempt: u64,
    status: String,
    created_at: String,
    summary: String,
    error_kind: Option<String>,
    error_code: Option<String>,
    error_kind_truncated: bool,
    error_code_truncated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    untrusted_report: Option<String>,
    #[serde(default, skip_serializing_if = "skip_false")]
    untrusted_report_truncated: bool,
}

impl ManualCompletionNoticeSource {
    /// Construct only from a task-linked manual run. Mutable task fields are
    /// deliberately absent: frozen run/completion facts are notice authority.
    pub fn from_completion(
        team_id: Uuid,
        run_dispatch_id: Option<Uuid>,
        run_attempt: u64,
        completion: &CompletionView,
        report: Option<&str>,
    ) -> Result<Self, &'static str> {
        if run_dispatch_id.is_some() {
            return Err("manual completion unexpectedly has a dispatch");
        }
        if run_attempt != 1 {
            return Err("manual completion attempt is unsupported");
        }
        let task_id = completion
            .task_id
            .ok_or("manual completion task is missing")?;
        let (error_kind, error_code) = match completion.status.as_str() {
            "completed" => {
                if completion.error_kind.is_some() || completion.error_code.is_some() {
                    return Err("completed manual notice contains error fields");
                }
                (None, None)
            }
            "failed" => (
                Some(completion_error_fallback(
                    completion.error_kind.as_ref(),
                    "provider",
                )),
                Some(completion_error_fallback(
                    completion.error_code.as_ref(),
                    "member_run_failed",
                )),
            ),
            _ => return Err("manual completion status is not eligible for a notice"),
        };
        let error_kind_truncated = error_kind
            .as_ref()
            .is_some_and(|value| value.chars().count() > MAX_COMPLETION_NOTICE_ERROR_CHARS);
        let error_code_truncated = error_code
            .as_ref()
            .is_some_and(|value| value.chars().count() > MAX_COMPLETION_NOTICE_ERROR_CHARS);
        let source = Self {
            completion_id: completion.id,
            team_id,
            member_id: completion.member_id,
            run_id: completion.run_id,
            task_id,
            attempt: run_attempt,
            status: completion.status.clone(),
            summary: completion.summary.clone(),
            error_kind,
            error_code,
            error_kind_truncated,
            error_code_truncated,
            created_at: completion.created_at.clone(),
            untrusted_report: bounded_completion_report(report).map(str::to_owned),
            untrusted_report_truncated: false,
        };
        source.validate()?;
        Ok(source)
    }

    pub(crate) fn from_notice_content(content: &str) -> Result<Self, serde_json::Error> {
        let body: ManualCompletionNoticeBody = serde_json::from_str(content)?;
        if body.manual_notice_version != MANUAL_COMPLETION_NOTICE_VERSION
            || body.producer != MANUAL_COMPLETION_NOTICE_PRODUCER
        {
            return Err(<serde_json::Error as serde::de::Error>::custom(
                "unsupported manual completion notice provenance",
            ));
        }
        Ok(Self {
            completion_id: body.completion_id,
            team_id: body.team_id,
            member_id: body.member_id,
            run_id: body.run_id,
            task_id: body.task_id,
            attempt: body.attempt,
            status: body.status,
            summary: body.summary,
            error_kind: body.error_kind,
            error_code: body.error_code,
            error_kind_truncated: body.error_kind_truncated,
            error_code_truncated: body.error_code_truncated,
            created_at: body.created_at,
            untrusted_report: body.untrusted_report,
            untrusted_report_truncated: body.untrusted_report_truncated,
        })
    }

    pub fn validate(&self) -> Result<(), &'static str> {
        if self.completion_id.is_nil()
            || self.team_id.is_nil()
            || self.member_id.is_nil()
            || self.run_id.is_nil()
            || self.task_id.is_nil()
        {
            return Err("manual completion notice contains a nil identity");
        }
        if self.attempt != 1 {
            return Err("manual completion notice attempt is unsupported");
        }
        if !matches!(self.status.as_str(), "completed" | "failed") {
            return Err("manual completion notice status is unsupported");
        }
        if self.summary.trim().is_empty() || self.summary.chars().count() > 1024 {
            return Err("manual completion notice summary is blank or too long");
        }
        if self.created_at.trim().is_empty() {
            return Err("manual completion notice creation time is missing");
        }
        match self.untrusted_report.as_deref() {
            Some(report) => {
                if self.status != "completed" {
                    return Err("failed manual completion notice carries a report");
                }
                if report.trim().is_empty() || report.len() > MAX_COMPLETION_REPORT_BYTES {
                    return Err("manual completion notice report is blank or too long");
                }
                if self.untrusted_report_truncated && !report.ends_with(REPORT_TRUNCATION_MARKER) {
                    return Err("manual completion notice report truncation flag is inconsistent");
                }
            }
            None if self.untrusted_report_truncated => {
                return Err("manual completion notice has a dangling report truncation flag");
            }
            None => {}
        }
        match self.status.as_str() {
            "completed"
                if self.error_kind.is_some()
                    || self.error_code.is_some()
                    || self.error_kind_truncated
                    || self.error_code_truncated =>
            {
                return Err("completed manual notice contains error fields");
            }
            "failed"
                if self
                    .error_kind
                    .as_ref()
                    .is_none_or(|value| value.trim().is_empty())
                    || self
                        .error_code
                        .as_ref()
                        .is_none_or(|value| value.trim().is_empty()) =>
            {
                return Err("failed manual notice requires error fields");
            }
            _ => {}
        }
        for (value, truncated) in [
            (self.error_kind.as_ref(), self.error_kind_truncated),
            (self.error_code.as_ref(), self.error_code_truncated),
        ] {
            let Some(value) = value else {
                if truncated {
                    return Err("manual completion notice has a dangling truncation flag");
                }
                continue;
            };
            let chars = value.chars().count();
            if (truncated && chars < MAX_COMPLETION_NOTICE_ERROR_CHARS)
                || (!truncated && chars > MAX_COMPLETION_NOTICE_ERROR_CHARS)
            {
                return Err("manual completion notice truncation flag is inconsistent");
            }
        }
        Ok(())
    }

    pub fn notice_content(&self) -> String {
        let direct = self.encode_notice(
            self.untrusted_report.as_deref(),
            self.untrusted_report_truncated,
        );
        if direct.len() <= MAX_COMPLETION_NOTICE_BYTES {
            return direct;
        }
        let Some(report) = self.untrusted_report.as_deref() else {
            return String::new();
        };
        truncate_completion_report(report, |candidate| {
            candidate.len() <= MAX_COMPLETION_REPORT_BYTES
                && self.encode_notice(Some(candidate), true).len() <= MAX_COMPLETION_NOTICE_BYTES
        })
        .map_or_else(String::new, |report| {
            self.encode_notice(Some(&report), true)
        })
    }

    fn encode_notice(&self, report: Option<&str>, report_truncated: bool) -> String {
        let body = ManualCompletionNoticeBody {
            manual_notice_version: MANUAL_COMPLETION_NOTICE_VERSION,
            producer: MANUAL_COMPLETION_NOTICE_PRODUCER.to_owned(),
            completion_id: self.completion_id,
            team_id: self.team_id,
            member_id: self.member_id,
            run_id: self.run_id,
            task_id: self.task_id,
            attempt: self.attempt,
            status: self.status.clone(),
            created_at: self.created_at.clone(),
            summary: self.summary.clone(),
            error_kind: self.error_kind.as_deref().map(completion_error_excerpt),
            error_code: self.error_code.as_deref().map(completion_error_excerpt),
            error_kind_truncated: self.error_kind_truncated,
            error_code_truncated: self.error_code_truncated,
            untrusted_report: report.map(str::to_owned),
            untrusted_report_truncated: report_truncated,
        };
        serde_json::to_string(&body).unwrap_or_default()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct TeamCapabilities {
    pub single_turn: bool,
    pub tools: bool,
    pub auto_dispatch: bool,
    /// Explicit idle-worker claim with storage CAS; no background dispatcher.
    pub queue_stealing: bool,
    #[serde(rename = "await")]
    pub await_support: bool,
    pub auto_wake: bool,
    pub message_wake: bool,
    #[serde(default)]
    pub completion_wake: bool,
    /// Independent opt-in for manual member.invoke bound to a claimed task.
    #[serde(default)]
    pub task_invoke: bool,
    /// Durable task-linked manual terminal notices; independent of auto wake.
    #[serde(default)]
    pub manual_completion_wake: bool,
}

impl Default for TeamCapabilities {
    fn default() -> Self {
        Self {
            single_turn: true,
            tools: false,
            auto_dispatch: false,
            queue_stealing: false,
            await_support: false,
            auto_wake: false,
            message_wake: false,
            completion_wake: false,
            task_invoke: false,
            manual_completion_wake: false,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TeamView {
    pub session_id: Uuid,
    #[serde(default)]
    pub enabled: bool,
    pub team: Option<Team>,
    pub leader: Option<TeamMember>,
    pub members: Vec<TeamMember>,
    pub tasks: Vec<TeamTask>,
    pub board: BoardView,
    pub plan: crate::plan::Plan,
    pub capabilities: TeamCapabilities,
    pub activity: TeamActivity,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MemberInvocation {
    pub invocation_id: Uuid,
    pub member_id: Uuid,
    pub selection: ModelSelection,
    pub mode: String,
    pub tools: bool,
    pub content: String,
    pub finish_reason: String,
    pub usage: Option<Value>,
    pub run: MemberRun,
    #[serde(default)]
    pub outcome: String,
    #[serde(default)]
    pub completion_id: Option<Uuid>,
}

#[cfg(test)]
#[path = "../tests/unit/team_types.rs"]
mod tests;
