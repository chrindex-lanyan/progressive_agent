//! Session-scoped personal plans and actionability rules.
use crate::task_validation::nonempty_bounded;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub const MAX_PLAN_ITEMS: usize = 500;
pub const MAX_PLAN_TITLE_BYTES: usize = 512;
pub const MAX_PLAN_DETAIL_BYTES: usize = 8192;
pub const MAX_PLAN_BLOCKED_BYTES: usize = 4096;
pub const DEFAULT_PLAN_REMINDER_INTERVAL_SEC: u64 = 600;
pub const MIN_PLAN_REMINDER_INTERVAL_SEC: u64 = 60;
pub const MAX_PLAN_REMINDER_INTERVAL_SEC: u64 = 86_400;
pub const MAX_PLAN_DEPENDENCIES: usize = 64;
pub const PLAN_STATUSES: [&str; 4] = ["pending", "in_progress", "done", "blocked"];

pub fn valid_plan_status(status: &str) -> bool {
    PLAN_STATUSES.contains(&status)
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
