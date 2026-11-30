//! Explicit confirmation of every frozen target in a bounded candidate plan.
use super::*;

pub const MERGE_CANDIDATE_APPLY_CAPABILITY: &str = "kb.merge.candidate.apply";

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct MergeCandidateTargetReview {
    pub target_item_id: Uuid,
    pub review_digest: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct MergeCandidateApplyArgs {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_workspace_id: Option<Uuid>,
    pub job_id: Uuid,
    pub plan_digest: String,
    pub expected_revision: u64,
    pub target_reviews: Vec<MergeCandidateTargetReview>,
    pub operation_id: Uuid,
    pub confirm: bool,
}

fn digest(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

impl MergeCandidateApplyArgs {
    pub(crate) fn validate(&self) -> Result<(), RpcError> {
        if !self.confirm
            || self.job_id.is_nil()
            || self.operation_id.is_nil()
            || self.source_workspace_id.is_some_and(|id| id.is_nil())
            || self.expected_revision == 0
            || self.expected_revision > i64::MAX as u64
            || !digest(&self.plan_digest)
            || !(1..=64).contains(&self.target_reviews.len())
            || self
                .target_reviews
                .iter()
                .any(|r| r.target_item_id.is_nil() || !digest(&r.review_digest))
            || self
                .target_reviews
                .iter()
                .map(|r| r.target_item_id)
                .collect::<BTreeSet<_>>()
                .len()
                != self.target_reviews.len()
        {
            return Err(RpcError::invalid_params(
                "candidate apply requires explicit confirmation, a saved job revision and plan, every target review, and a nonempty operation_id",
            ));
        }
        Ok(())
    }
}
