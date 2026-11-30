//! Team collaboration vertical slice: team/member, task board, blackboard, plan, messages.
//!
//! Persistence is owned by `storage::team` (SQLite v12). Existing member runs
//! remain single provider requests; opt-in member tool-loop runs persist their
//! canonical steps and tool intent/result evidence. Team delivery and waits
//! are limited to the leader–member relationship.
use crate::journal::ModelSelection;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use uuid::Uuid;

pub(crate) const MODE_EVENT: &str = "team.mode.changed";
pub(crate) const CREATION_TOOL: &str = "team.member.create";
pub(crate) const MESSAGE_SEND_TOOL: &str = "team.message.send";
pub(crate) const MEMBER_MESSAGE_WAKE_INPUT: &str =
    "Respond to the pending message from your team lead.";

pub(crate) fn mode_change_payload(
    previous: bool,
    enabled: bool,
    tool_changed: bool,
    at: &str,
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
            "Team mode is now {mode} for this session. Main tools {action}: {CREATION_TOOL}. Use only tools offered in the current request; this notice grants no permission."
        );
        let message = crate::context::render_harness_message(
            crate::context::HarnessOrigin::SystemReminder,
            at,
            at,
            &content,
        )?;
        (
            if enabled { vec![CREATION_TOOL] } else { vec![] },
            if enabled { vec![] } else { vec![CREATION_TOOL] },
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

pub(crate) fn validate_mode_change(
    payload: &Value,
    at: &str,
) -> Result<(bool, bool), crate::wire::RpcError> {
    let invalid = || crate::wire::RpcError::invalid_params("invalid team mode change");
    let previous = payload["previous_enabled"].as_bool().ok_or_else(invalid)?;
    let enabled = payload["enabled"].as_bool().ok_or_else(invalid)?;
    if &mode_change_payload(previous, enabled, !payload["message"].is_null(), at)? != payload {
        return Err(invalid());
    }
    Ok((previous, enabled))
}

pub const MAX_MEMBER_NAME_BYTES: usize = 64;
pub const MAX_MEMBER_CONTEXT_BYTES: usize = 8192;
pub const MAX_TEAM_MEMBERS: usize = 32;
pub const MAX_MESSAGE_BYTES: usize = 32 * 1024;
pub const MAX_MEMBER_OUTPUT_BYTES: usize = 256 * 1024;
pub const MAX_TASK_SUBJECT_BYTES: usize = 256;
pub const MAX_TASK_DESCRIPTION_BYTES: usize = 8192;
pub const MAX_TASK_DEPENDENCIES: usize = 64;
pub const MAX_WRITE_SCOPES: usize = 64;
/// A task has one initial attempt plus at most one admitted redispatch.
pub const MAX_TASK_ATTEMPTS: u32 = 2;
/// System.info-only capability for the server-side redispatch admission seam.
/// It is deliberately not part of the base team capability group.
pub const TASK_REDISPATCH_CAPABILITY: &str = "team.task.redispatch";
pub const MAX_SCOPE_BYTES: usize = 256;
pub const MAX_BOARD_KEY_BYTES: usize = 128;
pub const MAX_BOARD_TEXT_BYTES: usize = 64 * 1024;
pub const MAX_BOARD_LINK_BYTES: usize = 4096;
pub const DEFAULT_BOARD_LOCK_TTL_MS: u64 = 60_000;
pub const MAX_BOARD_LOCK_TTL_MS: u64 = 3_600_000;
pub const MAX_PLAN_ITEMS: usize = 500;
pub const MAX_PLAN_TITLE_BYTES: usize = 512;
pub const MAX_PLAN_DETAIL_BYTES: usize = 8192;
pub const MAX_PLAN_BLOCKED_BYTES: usize = 4096;
pub const DEFAULT_PLAN_REMINDER_INTERVAL_SEC: u64 = 600;
pub const MIN_PLAN_REMINDER_INTERVAL_SEC: u64 = 60;
pub const MAX_PLAN_REMINDER_INTERVAL_SEC: u64 = 86_400;
pub const MAX_PLAN_DEPENDENCIES: usize = 64;
pub const MEMBER_HISTORY_LIMIT: usize = 50;
pub const MEMBER_HISTORY_BYTES: usize = 64 * 1024;
/// Maximum number of running-member inbox messages delivered at one step
/// boundary. Anything above the cap stays above the drain cursor and is offered
/// again at a later boundary instead of enlarging one request without bound.
pub const MAX_INBOX_MESSAGES_PER_STEP: usize = 4;
/// Byte budget for messages delivered at one step boundary. A single message may
/// exceed it because the message bound is 32 KiB; the cap then applies to the
/// following messages of the same boundary.
pub const MAX_INBOX_BYTES_PER_STEP: usize = 32 * 1024;

pub const MEMBER_ROLE_LEADER: &str = "leader";
pub const MEMBER_ROLE_MEMBER: &str = "member";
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
pub const PLAN_STATUSES: [&str; 4] = ["pending", "in_progress", "done", "blocked"];
pub const BOARD_LOCK_MODE_WRITE: &str = "write";

fn nonempty_bounded(value: &str, max: usize) -> bool {
    !value.trim().is_empty() && value.len() <= max && !value.chars().any(|c| c == '\0')
}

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

pub fn valid_task_status(status: &str) -> bool {
    TASK_STATUSES.contains(&status)
}

pub fn valid_plan_status(status: &str) -> bool {
    PLAN_STATUSES.contains(&status)
}

pub fn valid_message(content: &str) -> bool {
    nonempty_bounded(content, MAX_MESSAGE_BYTES)
}

pub fn valid_board_key(key: &str) -> bool {
    nonempty_bounded(key, MAX_BOARD_KEY_BYTES)
        && key.trim() == key
        && !key.chars().any(char::is_control)
}

pub fn valid_board_text(text: &str) -> bool {
    !text.is_empty() && text.len() <= MAX_BOARD_TEXT_BYTES && !text.chars().any(|c| c == '\0')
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

pub fn valid_plan_title(title: &str) -> bool {
    nonempty_bounded(title, MAX_PLAN_TITLE_BYTES)
        && title.trim() == title
        && !title.chars().any(char::is_control)
}

pub fn valid_plan_detail(detail: &str) -> bool {
    detail.len() <= MAX_PLAN_DETAIL_BYTES
        && !detail
            .chars()
            .any(|c| c.is_control() && c != '\n' && c != '\t')
}

pub fn valid_plan_blocked_value(value: &str) -> bool {
    !value.trim().is_empty()
        && value.len() <= MAX_PLAN_BLOCKED_BYTES
        && !value.chars().any(char::is_control)
}

/// One shared actionability predicate for self-stop and interval reminders.
/// A blocked item is actionable only while any of its three repair fields is
/// missing or invalid; a fully explained blocked item is not actionable.
pub fn plan_fields_actionable(
    status: &str,
    blocked_reason: Option<&str>,
    waiting_for: Option<&str>,
    unblock_condition: Option<&str>,
) -> bool {
    match status {
        "pending" | "in_progress" => true,
        "blocked" => {
            !(blocked_reason.is_some_and(valid_plan_blocked_value)
                && waiting_for.is_some_and(valid_plan_blocked_value)
                && unblock_condition.is_some_and(valid_plan_blocked_value))
        }
        _ => false,
    }
}

pub fn plan_node_actionable(item: &PlanItem) -> bool {
    plan_fields_actionable(
        &item.status,
        item.blocked_reason.as_deref(),
        item.waiting_for.as_deref(),
        item.unblock_condition.as_deref(),
    )
}

pub fn plan_actionable(items: &[PlanItem]) -> bool {
    items.iter().any(plan_node_actionable)
}

/// Kahn's algorithm over "task depends on blocked_by" edges. Every node must be
/// present in `nodes`; missing or self edges are rejected as malformed.
pub fn acyclic(nodes: &BTreeSet<Uuid>, edges: &BTreeMap<Uuid, Vec<Uuid>>) -> bool {
    let mut indegree: BTreeMap<Uuid, usize> = nodes.iter().map(|id| (*id, 0)).collect();
    let mut outgoing: BTreeMap<Uuid, Vec<Uuid>> = BTreeMap::new();
    for (task, dependencies) in edges {
        let Some(task_degree) = indegree.get_mut(task) else {
            return false;
        };
        let mut seen = BTreeSet::new();
        for dependency in dependencies {
            if !nodes.contains(dependency) || dependency == task || !seen.insert(*dependency) {
                return false;
            }
            outgoing.entry(*dependency).or_default().push(*task);
            *task_degree += 1;
        }
    }
    let mut queue: VecDeque<Uuid> = indegree
        .iter()
        .filter(|(_, degree)| **degree == 0)
        .map(|(id, _)| *id)
        .collect();
    let mut visited = 0usize;
    while let Some(id) = queue.pop_front() {
        visited += 1;
        if let Some(next) = outgoing.get(&id) {
            for candidate in next {
                let degree = indegree.get_mut(candidate).expect("known node");
                *degree -= 1;
                if *degree == 0 {
                    queue.push_back(*candidate);
                }
            }
        }
    }
    visited == nodes.len()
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
#[derive(Clone, Debug, Serialize, Deserialize)]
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
pub struct PlanItem {
    pub id: Uuid,
    pub title: String,
    pub detail: String,
    pub status: String,
    pub depends_on: Vec<Uuid>,
    pub revision: u64,
    pub order_index: u64,
    pub blocked_reason: Option<String>,
    pub waiting_for: Option<String>,
    pub unblock_condition: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    pub completed_at: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Plan {
    pub session_id: Uuid,
    pub revision: u64,
    pub reminder_interval_sec: u64,
    pub last_reminded_at: Option<String>,
    pub last_checked_turn_id: Option<String>,
    pub items: Vec<PlanItem>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlanItemInput {
    #[serde(default)]
    pub id: Option<Uuid>,
    pub title: String,
    #[serde(default)]
    pub detail: String,
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub depends_on: Vec<Uuid>,
    /// Accepted for clients that echo a stored item revision; replacement CAS is
    /// performed on the plan-level revision.
    #[serde(default)]
    pub revision: Option<u64>,
    #[serde(default)]
    pub blocked_reason: Option<String>,
    /// Canonical field is waiting_for; waiting_on is accepted only as input.
    #[serde(default, alias = "waiting_on")]
    pub waiting_for: Option<String>,
    #[serde(default)]
    pub unblock_condition: Option<String>,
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

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AutoDispatchCandidate {
    pub task: TeamTask,
    pub member: TeamMember,
    pub selection: ModelSelection,
    pub input: String,
    pub history: Vec<TeamMessage>,
    /// Copied from task.tools so the coordinator can reject a model without
    /// declared tool-calling capability without changing storage semantics.
    #[serde(default)]
    pub tools: bool,
}

/// One idle worker that automatic dispatch skipped because its frozen model
/// selection is not usable. A skip writes no dispatch, run, completion or
/// attempt row; the task stays pending for a later catalog-supported pass.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct AutoDispatchSkip {
    pub member_id: Uuid,
    pub selection: ModelSelection,
    /// Bounded reason copied from the shape/catalog rejection (for example
    /// `provider/model_not_found`), safe to log and never a prompt or payload.
    pub reason: String,
}

/// Result of one automatic candidate pass. `task_id` names the ready task that
/// was considered, so a caller can record why it was left pending when every
/// idle worker was skipped.
#[derive(Clone, Debug, Default)]
pub struct AutoDispatchDecision {
    pub task_id: Option<Uuid>,
    pub candidate: Option<AutoDispatchCandidate>,
    pub skipped: Vec<AutoDispatchSkip>,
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
}

pub const COMPLETION_NOTICE_VERSION: u32 = 1;
pub const MAX_COMPLETION_NOTICE_BYTES: usize = 32 * 1024;
const MAX_COMPLETION_NOTICE_ERROR_CHARS: usize = 256;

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
}

impl ManualCompletionNoticeSource {
    /// Construct only from a task-linked manual run. Mutable task fields are
    /// deliberately absent: frozen run/completion facts are notice authority.
    pub fn from_completion(
        team_id: Uuid,
        run_dispatch_id: Option<Uuid>,
        run_attempt: u64,
        completion: &CompletionView,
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
    /// Display/discovery capability for the member pending KB proposal tool.
    /// It is not a second tools=true admission gate.
    #[serde(default)]
    pub kb_proposal: bool,
}

impl Default for TeamCapabilities {
    fn default() -> Self {
        Self {
            single_turn: true,
            tools: false,
            auto_dispatch: false,
            queue_stealing: true,
            await_support: false,
            auto_wake: false,
            message_wake: false,
            completion_wake: false,
            task_invoke: false,
            manual_completion_wake: false,
            kb_proposal: false,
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
    pub plan: Plan,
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
