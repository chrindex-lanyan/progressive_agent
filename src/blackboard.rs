//! Independent per-session PA text board. Only the text validators are shared with Team.
use crate::task_validation::nonempty_bounded;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub(crate) const UPDATED_EVENT: &str = "blackboard.updated";

#[derive(Debug, Serialize)]
pub(crate) struct Blackboard {
    pub(crate) session_id: Uuid,
    pub(crate) entries: Vec<Entry>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Entry {
    pub(crate) key: String,
    pub(crate) text: String,
    pub(crate) revision: u64,
}

pub const MAX_BOARD_KEY_BYTES: usize = 128;
pub const MAX_BOARD_TEXT_BYTES: usize = 64 * 1024;

pub fn valid_board_key(key: &str) -> bool {
    nonempty_bounded(key, MAX_BOARD_KEY_BYTES)
        && key.trim() == key
        && !key.chars().any(char::is_control)
}

pub fn valid_board_text(text: &str) -> bool {
    !text.is_empty() && text.len() <= MAX_BOARD_TEXT_BYTES && !text.chars().any(|c| c == '\0')
}
