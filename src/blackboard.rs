//! Independent per-session Markdown scratchpad (`@blackboard.md`).
//!
//! Stored as a real session-private file under `<data_dir>/sessions/<id>/blackboard/blackboard.md`
//! so models reuse `file_read` / `file_edit` / `file_write` / `file_search` with zero dedicated
//! blackboard tool schemas and zero pollution of the user's workspace or Git tree.
use crate::task_validation::nonempty_bounded;
use serde::Serialize;
use sha2::{Digest, Sha256};
use uuid::Uuid;

/// Legacy journal event kind retained only for journal event categorization.
pub(crate) const UPDATED_EVENT: &str = "blackboard.updated";

/// Virtual path exposed to models via `file_read`, `file_edit`, `file_write`, and `file_search`.
pub const VIRTUAL_PATH: &str = "@blackboard.md";

/// Backing filename inside the session-private blackboard directory.
pub const FILE_NAME: &str = "blackboard.md";

/// SHA-256 of an empty (0-byte) blackboard file.
pub const EMPTY_SHA256: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

pub const MAX_BOARD_KEY_BYTES: usize = 128;
pub const MAX_BOARD_TEXT_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, Serialize)]
pub(crate) struct Blackboard {
    pub(crate) session_id: Uuid,
    pub(crate) enabled: bool,
    pub(crate) path: &'static str,
    pub(crate) content: String,
    pub(crate) sha256: String,
    pub(crate) bytes: usize,
    pub(crate) lines: usize,
}

impl Blackboard {
    pub(crate) fn from_content(session_id: Uuid, enabled: bool, content: String) -> Self {
        let bytes = content.len();
        let lines = count_lines(&content);
        let sha256 = if bytes == 0 {
            EMPTY_SHA256.to_owned()
        } else {
            sha256_hex(content.as_bytes())
        };
        Self {
            session_id,
            enabled,
            path: VIRTUAL_PATH,
            content,
            sha256,
            bytes,
            lines,
        }
    }
}

pub(crate) fn count_lines(content: &str) -> usize {
    if content.is_empty() {
        0
    } else {
        content.lines().count()
    }
}

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    format!("{:x}", hasher.finalize())
}

pub(crate) fn is_virtual_path(path: &str) -> bool {
    path.trim() == VIRTUAL_PATH
}

/// Legacy system-context guidance preserved verbatim for pre-v0.2.7 protected
/// continuation snapshots so upgrading never triggers `continuation_prefix_changed`.
pub(crate) const LEGACY_PROMPT_GUIDANCE: &str = "Session blackboard is enabled at @blackboard.md (<=64 KiB, session-private): use file_read, file_edit, file_write, or file_search with path \"@blackboard.md\" to keep key goals, constraints, and paths across compactions (not visible to bash).";

/// Concise system-context guidance injected only when session blackboard is enabled.
pub(crate) fn prompt_guidance() -> &'static str {
    "Session blackboard is enabled at @blackboard.md (<=64 KiB, session-private; writes are auto-allowed even in read-only mode, not visible to shell commands). For complex or multi-step work, use file_read/file_write/file_edit/file_search on \"@blackboard.md\" to pin key goals, constraints, decisions, and file paths so they survive context compactions; skip it for trivial single-turn questions."
}

/// Format the 1-line post-compaction pointer reminder for an enabled blackboard.
/// Never dumps note contents; reminds the model to inspect `@blackboard.md` via `file_read`.
pub(crate) fn l2_compaction_hint(enabled: bool, lines: usize, bytes: usize) -> Option<String> {
    if !enabled {
        return None;
    }
    if bytes > 0 {
        Some(format!(
            "Blackboard: {VIRTUAL_PATH} has saved notes ({lines} lines, {bytes} bytes). Read \"{VIRTUAL_PATH}\" with file_read to recover pinned goals, constraints, decisions, and key paths before continuing (not visible to shell commands)."
        ))
    } else {
        Some(format!(
            "Blackboard: Session blackboard is enabled at {VIRTUAL_PATH} (empty). Use file_write or file_edit on \"{VIRTUAL_PATH}\" to pin key goals, constraints, decisions, or file paths across compactions (not visible to shell commands)."
        ))
    }
}

/// Validator for single-file blackboard content (empty allowed to clear the board).
pub fn valid_blackboard_content(text: &str) -> bool {
    text.len() <= MAX_BOARD_TEXT_BYTES && !text.chars().any(|c| c == '\0')
}

/// Shared key/text validators kept for Team metadata validation.
pub fn valid_board_key(key: &str) -> bool {
    nonempty_bounded(key, MAX_BOARD_KEY_BYTES)
        && key.trim() == key
        && !key.chars().any(char::is_control)
}

pub fn valid_board_text(text: &str) -> bool {
    !text.is_empty() && text.len() <= MAX_BOARD_TEXT_BYTES && !text.chars().any(|c| c == '\0')
}
