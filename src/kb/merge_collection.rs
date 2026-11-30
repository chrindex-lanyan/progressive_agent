//! Immutable collection pages from a saved explicit merge plan.
use super::*;

pub const MERGE_COLLECTION_CAPABILITY: &str = "kb.merge.collection.query";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct MergeCollectionArgs {
    #[serde(default)]
    pub source_workspace_id: Option<Uuid>,
    pub job_id: Uuid,
    pub plan_digest: String,
    pub expected_details_digest: String,
    pub source_item_id: Uuid,
    pub collection: String,
    #[serde(default)]
    pub offset: u64,
    #[serde(default = "collection_limit")]
    pub limit: u64,
}

fn collection_limit() -> u64 {
    20
}

impl MergeCollectionArgs {
    pub(super) fn validate(&self) -> Result<(), RpcError> {
        merge_check_digest(&self.plan_digest, "plan_digest")?;
        merge_check_digest(&self.expected_details_digest, "expected_details_digest")?;
        if self.job_id.is_nil()
            || self.source_item_id.is_nil()
            || !(1..=20).contains(&self.limit)
            || self.offset > i64::MAX as u64
            || !["tags", "related_labels", "evidence", "relations"]
                .contains(&self.collection.as_str())
        {
            return Err(invalid(
                KbScope::Workspace,
                "collection",
                "kb_merge_collection_invalid",
                "collection pages require non-nil identities, a supported collection and a limit from 1 to 20",
            ));
        }
        Ok(())
    }
}
