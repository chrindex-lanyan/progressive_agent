//! Optional, consistent direct-relation query. Snapshots never grant access.
use super::*;

pub const RELATION_QUERY_CAPABILITY: &str = "kb.relation.query";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum RelationFilterDirection {
    #[default]
    All,
    Incoming,
    Outgoing,
    Bidirectional,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RelationQueryArgs {
    #[serde(default)]
    pub(crate) scope: KbScope,
    pub(crate) item_id: Uuid,
    pub(crate) relation_type: Option<KbRelationType>,
    #[serde(default)]
    pub(crate) direction: RelationFilterDirection,
    #[serde(default)]
    pub(crate) offset: u64,
    #[serde(default = "default_incident_limit")]
    pub(crate) limit: u64,
    pub(crate) snapshot: Option<String>,
}

impl RelationQueryArgs {
    pub(crate) fn page(&self) -> Result<(usize, usize), RpcError> {
        page_args(self.offset, self.limit, self.scope, "pagination")
    }
}
