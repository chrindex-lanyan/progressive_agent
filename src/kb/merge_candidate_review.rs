//! Read a frozen candidate target without approving it or changing the job.
use super::merge_candidates::MergeCandidateFingerprint;
use super::*;

pub const MERGE_CANDIDATE_REVIEW_CAPABILITY: &str = "kb.merge.candidate.review";
pub const MERGE_CANDIDATE_REVIEW_CONTENT_CAPABILITY: &str = "kb.merge.candidate.review.content";

pub(crate) const TARGET_FIELDS: &[&str] = &[
    "title",
    "body",
    "process",
    "structure",
    "relation_summary",
    "confidence",
    "status",
    "category_path",
    "tags",
    "related_labels",
    "evidence",
    "relations",
];

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct MergeCandidateReviewArgs {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_workspace_id: Option<Uuid>,
    pub job_id: Uuid,
    pub plan_digest: String,
    pub target_item_id: Uuid,
}

fn digest(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

impl MergeCandidateReviewArgs {
    pub(crate) fn validate(&self) -> Result<(), RpcError> {
        if self.job_id.is_nil()
            || self.target_item_id.is_nil()
            || self.source_workspace_id.is_some_and(|id| id.is_nil())
            || !digest(&self.plan_digest)
        {
            return Err(RpcError::invalid_params(
                "target review requires a saved job, plan digest and target identity",
            ));
        }
        Ok(())
    }
}

fn page_limit() -> u64 {
    16 * 1024
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct MergeCandidateReviewContentArgs {
    pub review: MergeCandidateReviewArgs,
    pub expected_review_digest: String,
    pub field: String,
    pub fingerprint: MergeCandidateFingerprint,
    #[serde(default)]
    pub offset: u64,
    #[serde(default = "page_limit")]
    pub limit: u64,
}

impl MergeCandidateReviewContentArgs {
    pub(crate) fn validate(&self) -> Result<(), RpcError> {
        self.review.validate()?;
        if !digest(&self.expected_review_digest)
            || !digest(&self.fingerprint.sha256)
            || !TARGET_FIELDS.contains(&self.field.as_str())
            || self.offset > self.fingerprint.bytes
            || self.fingerprint.bytes > 1024 * 1024
            || !(4..=16 * 1024).contains(&self.limit)
        {
            return Err(RpcError::invalid_params(
                "target content requires a supported field, frozen digest and a UTF-8 page limit from 4 to 16384",
            ));
        }
        Ok(())
    }
}
