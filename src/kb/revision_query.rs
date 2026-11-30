//! Retained revision metadata, with per-item consistency across pages.
use super::*;

pub const REVISION_QUERY_CAPABILITY: &str = "kb.revision.query";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RevisionQueryArgs {
    #[serde(default)]
    pub(crate) scope: KbScope,
    pub(crate) item_id: Uuid,
    #[serde(default)]
    pub(crate) offset: u64,
    #[serde(default = "default_revision_query_limit")]
    pub(crate) limit: u64,
    pub(crate) expected_item_revision: Option<u64>,
}

fn default_revision_query_limit() -> u64 {
    20
}

impl RevisionQueryArgs {
    pub(crate) fn page(&self) -> Result<(usize, usize), RpcError> {
        page_args(self.offset, self.limit, self.scope, "pagination")
    }
}
