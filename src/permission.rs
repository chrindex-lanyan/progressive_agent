//! Standing authority for a single local session. Model review cannot widen it.

use serde::{Deserialize, Serialize};

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PermissionMode {
    ReadOnly,
    #[default]
    WorkspaceWrite,
    DangerFullAccess,
}

impl PermissionMode {
    pub(crate) fn is_workspace_write(&self) -> bool {
        *self == Self::WorkspaceWrite
    }
}
