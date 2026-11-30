use super::{KbScope, Uuid};

pub(super) fn default_source_policy(value: &bool) -> bool {
    !*value
}

#[derive(Clone, Copy)]
pub(crate) struct MergeSourceOptions {
    pub(crate) scope: KbScope,
    pub(crate) source_workspace_id: Option<Uuid>,
    pub(crate) allow_archived_source: bool,
}

impl From<KbScope> for MergeSourceOptions {
    fn from(scope: KbScope) -> Self {
        Self {
            scope,
            source_workspace_id: None,
            allow_archived_source: false,
        }
    }
}
