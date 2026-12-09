//! Pure team task dispatch selection predicates.
//!
//! This module owns no storage, clock, random source, or mutation. It projects
//! the team task/member rows into read-only views and answers only two questions:
//! which pending internal queue task should be offered next, and whether a
//! particular idle member may claim one offered task.
//!
//! The caller remains authoritative for the claim. After this predicate the
//! storage owner must re-read the task and CAS on its revision and free owner
//! (and lease, when the storage layer has one) in a single transaction. Two
//! members can both observe a claimable candidate before that CAS; only the CAS
//! may select the winner. These functions never reserve, assign, or write.
//!
//! External/lead-assigned subagents are projected with
//! external_lead_assigned = true and are deliberately excluded from the internal
//! queue. Explicitly assigned tasks use AssignmentMode::Manual or an owner;
//! neither is auto-stolen.
//!
//! The module is intentionally self-contained so it can be integrated without
//! touching storage or agent code. The integration owner adds
//! pub mod team_dispatch; to the crate root and maps the team rows into these
//! views. The test module is loaded through a #[path] attribute, following the
//! repository's unit-test convention.
//!
//! Mapping notes for the v10 team slice:
//! - TeamTask.owner_member_id maps to owner; TeamTask.blocked_by maps to
//!   dependency id strings.
//! - TeamMember role "member" maps to Worker, "leader" to Leader. Storage derives
//!   Busy from a running run or an active dispatch; active is never mapped to
//!   Idle without that real execution signal.
//! - assignment_mode comes from the v10 task row; queue_state is a read-only
//!   projection from status/owner/assignment_mode plus active dispatch. Missing
//!   or unknown values map to Manual/Assigned and fail closed.

use std::collections::{HashMap, HashSet};

/// Task-level dispatch mode. Auto and Queue are both internal queue modes;
/// Manual is an explicit assignment and is never auto-stolen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AssignmentMode {
    Auto,
    Queue,
    Manual,
}

impl AssignmentMode {
    /// Whether this mode participates in internal queue stealing. Unknown modes
    /// should be mapped to Manual by the storage integration to fail closed.
    pub const fn is_queue_eligible(self) -> bool {
        matches!(self, Self::Auto | Self::Queue)
    }
}

/// The storage-independent task status. Only Pending can be offered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TaskStatus {
    Pending,
    InProgress,
    Completed,
    Blocked,
    Cancelled,
}

/// Queue position separate from lifecycle status, matching the team reference
/// model. A task must be queued before it can be auto-claimed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QueueState {
    Queued,
    Assigned,
    InProgress,
    Done,
    Blocked,
}

/// A member's execution state. Only a currently idle member may claim.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MemberStatus {
    Idle,
    Busy,
    Paused,
    Stopped,
}

/// The leader is the main agent, not an internal subagent; it must never steal
/// from the internal queue.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MemberRole {
    Leader,
    Worker,
}

/// Read-only task projection. This is deliberately not the persisted TeamTask
/// type; the storage layer maps its row and owns revision/CAS/lease semantics.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TeamTaskView<'a> {
    pub id: &'a str,
    pub status: TaskStatus,
    pub assignment_mode: AssignmentMode,
    pub queue_state: QueueState,
    /// Larger values are dispatched first. Negative values are allowed; the
    /// storage owner decides the product range.
    pub priority: i64,
    /// Normalized, lexicographically sortable creation timestamp (for example
    /// RFC 3339 with a fixed UTC offset). Older timestamps are preferred within
    /// equal priority.
    pub created_at: &'a str,
    /// None means unowned. A task owned by anyone, including this member, is
    /// not claimable by a new queue-steal attempt.
    pub owner: Option<&'a str>,
    /// Optional preferred active child member id. If that member is active and
    /// busy, this task waits instead of falling back to another worker. If the
    /// preferred member is archived or absent, dispatch falls through to
    /// `preferred_model` or default dispatch.
    pub preferred_member_id: Option<&'a str>,
    /// Optional preferred `(provider_id, model_id)`. If any active worker in
    /// the team uses this model, only matching workers may take this task (and
    /// the task waits while matching workers are busy). Only when no active
    /// worker in the team has this model does dispatch fall back to default.
    pub preferred_model: Option<(&'a str, &'a str)>,
    /// Direct task dependencies. Every referenced task must exist and be
    /// completed; missing, self-referential, or non-completed dependencies fail
    /// closed.
    pub blocked_by: &'a [&'a str],
    /// An external subagent is assigned by the Lead outside the internal queue.
    /// Such a task is never stolen even if its owner is not yet populated.
    pub external_lead_assigned: bool,
    /// Caller-provided CAS precondition. The pure predicate does not compare it;
    /// the storage claim must use it with the expected revision.
    pub revision: u64,
}

/// Read-only member projection. active_run_id is checked in addition to status
/// so a stale idle status cannot claim while a run is still active.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TeamMemberView<'a> {
    pub id: &'a str,
    pub role: MemberRole,
    pub status: MemberStatus,
    pub active_run_id: Option<&'a str>,
    /// Effective resolved `(provider_id, model_id)` for this worker.
    pub model: Option<(&'a str, &'a str)>,
    /// Set on a subagent created/assigned by the Lead outside the team queue.
    pub external_lead_assigned: bool,
}

/// Structural pre-CAS claim predicate.
///
/// Returns true only when the task is a pending, unowned, queued internal task
/// and the member is an idle, non-leader internal worker. It intentionally does
/// not inspect dependencies because it receives only one task and one member;
/// use next_ready_task for the dependency-aware ready predicate. It also does
/// not reserve the task: the storage owner must CAS on revision and the free
/// owner before writing.
pub fn should_claim(task: &TeamTaskView<'_>, member: &TeamMemberView<'_>) -> bool {
    if task.id.is_empty() || member.id.is_empty() {
        return false;
    }
    if task.external_lead_assigned || member.external_lead_assigned {
        return false;
    }
    if member.role != MemberRole::Worker
        || member.status != MemberStatus::Idle
        || member.active_run_id.is_some()
    {
        return false;
    }
    task.status == TaskStatus::Pending
        && task.assignment_mode.is_queue_eligible()
        && task.queue_state == QueueState::Queued
        && task.owner.is_none()
}

/// Returns the highest-priority dependency-ready pending internal queue task
/// that at least one idle internal worker could claim.
///
/// Ordering is deterministic: priority descending, then created_at ascending,
/// then id ascending. Input order and member order never affect the result.
/// Duplicate or empty task ids fail closed as None because dependency lookup and
/// ownership would otherwise be ambiguous. The returned task is only a
/// candidate; the caller must choose a member and perform the CAS claim.
fn is_active_internal_worker(member: &TeamMemberView<'_>) -> bool {
    !member.id.is_empty()
        && member.role == MemberRole::Worker
        && !member.external_lead_assigned
        && member.status != MemberStatus::Stopped
}

/// Ordered idle workers allowed to claim `task` under team affinity rules:
/// 1. If `preferred_member_id` matches an active internal worker, only that
///    member may take the task (returning empty while it is busy so it waits).
/// 2. Otherwise, if `preferred_model` matches at least one active internal
///    worker in the team, only idle workers with that model are returned
///    (returning empty while all matching workers are busy).
/// 3. If no active worker matches the preferred target/model (or none was
///    specified), fall back to all idle claimable internal workers.
pub fn eligible_workers<'a, 'b>(
    task: &TeamTaskView<'a>,
    members: &'b [TeamMemberView<'b>],
) -> Vec<&'b TeamMemberView<'b>> {
    if let Some(pref_id) = task.preferred_member_id
        && let Some(member) = members
            .iter()
            .find(|m| is_active_internal_worker(m) && m.id == pref_id)
    {
        return should_claim(task, member)
            .then_some(member)
            .into_iter()
            .collect();
    }
    if let Some(pref_model) = task.preferred_model {
        let matching_active: Vec<&TeamMemberView<'b>> = members
            .iter()
            .filter(|m| is_active_internal_worker(m) && m.model == Some(pref_model))
            .collect();
        if !matching_active.is_empty() {
            return matching_active
                .into_iter()
                .filter(|m| should_claim(task, m))
                .collect();
        }
    }
    members.iter().filter(|m| should_claim(task, m)).collect()
}

/// Returns the highest-priority dependency-ready pending internal queue task
/// paired with its affinity-eligible idle workers.
///
/// Tasks waiting for a busy preferred member/model are skipped without
/// head-of-line blocking lower-priority tasks that another idle worker can run.
pub fn next_dispatch<'a, 'b>(
    tasks: &'a [TeamTaskView<'a>],
    members: &'b [TeamMemberView<'b>],
) -> Option<(&'a TeamTaskView<'a>, Vec<&'b TeamMemberView<'b>>)> {
    if tasks.is_empty() || members.is_empty() {
        return None;
    }

    let mut seen = HashSet::with_capacity(tasks.len());
    for task in tasks {
        if task.id.is_empty() || !seen.insert(task.id) {
            return None;
        }
    }

    let statuses: HashMap<&str, TaskStatus> =
        tasks.iter().map(|task| (task.id, task.status)).collect();

    let mut candidates: Vec<(&TeamTaskView<'a>, Vec<&TeamMemberView<'b>>)> = tasks
        .iter()
        .filter(|task| dependencies_completed(task, &statuses))
        .filter_map(|task| {
            let workers = eligible_workers(task, members);
            (!workers.is_empty()).then_some((task, workers))
        })
        .collect();

    candidates.sort_by(|(left, _), (right, _)| {
        right
            .priority
            .cmp(&left.priority)
            .then_with(|| left.created_at.cmp(right.created_at))
            .then_with(|| left.id.cmp(right.id))
    });
    candidates.into_iter().next()
}

pub fn next_ready_task<'a, 'b>(
    tasks: &'a [TeamTaskView<'a>],
    members: &'b [TeamMemberView<'b>],
) -> Option<&'a TeamTaskView<'a>> {
    next_dispatch(tasks, members).map(|(task, _)| task)
}

fn dependencies_completed(task: &TeamTaskView<'_>, statuses: &HashMap<&str, TaskStatus>) -> bool {
    if task
        .blocked_by
        .iter()
        .any(|dependency| dependency.is_empty() || *dependency == task.id)
    {
        return false;
    }
    task.blocked_by.iter().all(|dependency| {
        statuses
            .get(dependency)
            .is_some_and(|status| *status == TaskStatus::Completed)
    })
}

#[cfg(test)]
#[path = "../tests/unit/team_dispatch.rs"]
mod tests;
