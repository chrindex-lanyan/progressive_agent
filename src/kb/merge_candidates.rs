//! Explicit source candidates are read-only; selecting one never approves it.
use super::*;

pub const MERGE_CANDIDATE_LIST_CAPABILITY: &str = "kb.merge.candidate.list";
pub const MERGE_CANDIDATE_PREVIEW_CAPABILITY: &str = "kb.merge.candidate.preview";
pub const MERGE_CANDIDATE_PLAN_CAPABILITY: &str = "kb.merge.candidate.plan";
pub const MERGE_CANDIDATE_ACTIVE_CAPABILITY: &str = "kb.merge.candidate.active";

/// Saving a target plan is separate from approving either source or target.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct MergeCandidatePlanArgs {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_workspace_id: Option<Uuid>,
    #[serde(default)]
    pub allow_archived_source: bool,
    pub expected_source_scope_id: Uuid,
    pub expected_source_policy: Value,
    pub expected_preview_digest: String,
    pub candidates: Vec<MergeCandidateRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item_mappings: Option<Vec<MergeItemMapping>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item_groups: Option<Vec<MergeItemGroup>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_edits: Option<Vec<MergeCandidateContentEdit>>,
    #[serde(default, skip_serializing)]
    pub operation_id: Option<Uuid>,
}

impl MergeCandidatePlanArgs {
    pub(crate) fn validate(&self) -> Result<(), RpcError> {
        normalize_candidate_refs(self.candidates.clone())?;
        if let Some(edits) = &self.content_edits {
            validate_content_edits(edits)?;
        }
        merge_check_digest(&self.expected_preview_digest, "expected_preview_digest")?;
        if self.expected_source_scope_id.is_nil()
            || self.source_workspace_id.is_some_and(|id| id.is_nil())
            || !self.expected_source_policy.is_object()
            || !self
                .expected_preview_digest
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err(RpcError::invalid_params(
                "candidate plan requires an explicit source identity, policy and preview digest",
            ));
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub(crate) enum MergeCandidateKind {
    Draft,
    Proposal,
    Active,
}

impl MergeCandidateKind {
    pub(crate) fn item_status(self) -> Option<&'static str> {
        match self {
            Self::Draft => Some("draft"),
            Self::Active => Some("active"),
            Self::Proposal => None,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct MergeCandidateRef {
    pub kind: MergeCandidateKind,
    pub id: Uuid,
    pub expected_revision: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_candidate_digest: Option<String>,
}

fn candidate_limit() -> u64 {
    20
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct MergeCandidateListArgs {
    #[serde(default)]
    pub source_workspace_id: Option<Uuid>,
    #[serde(default)]
    pub allow_archived_source: bool,
    pub kind: MergeCandidateKind,
    #[serde(default)]
    pub offset: u64,
    #[serde(default = "candidate_limit")]
    pub limit: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct MergeCandidatePreviewArgs {
    #[serde(default)]
    pub source_workspace_id: Option<Uuid>,
    #[serde(default)]
    pub allow_archived_source: bool,
    pub expected_source_scope_id: Uuid,
    pub candidates: Vec<MergeCandidateRef>,
}

pub(crate) fn normalize_candidate_refs(
    mut refs: Vec<MergeCandidateRef>,
) -> Result<Vec<MergeCandidateRef>, RpcError> {
    if refs.is_empty() || refs.len() > 64 {
        return Err(RpcError::invalid_params(
            "select 1..64 explicit source candidates",
        ));
    }
    let mut seen = BTreeSet::new();
    for entry in &refs {
        let digest_valid =
            match entry.kind {
                MergeCandidateKind::Draft | MergeCandidateKind::Active => {
                    entry.expected_candidate_digest.is_none()
                }
                MergeCandidateKind::Proposal => entry
                    .expected_candidate_digest
                    .as_ref()
                    .is_some_and(|digest| {
                        digest.len() == 64
                            && digest
                                .bytes()
                                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                    }),
            };
        if entry.id.is_nil()
            || entry.expected_revision == 0
            || entry.expected_revision > i64::MAX as u64
            || !digest_valid
            || !seen.insert((entry.kind, entry.id))
        {
            return Err(RpcError::invalid_params(
                "candidate identities, positive revisions and proposal digests must be explicit and unique",
            ));
        }
    }
    refs.sort_by_key(|entry| (entry.kind, entry.id));
    Ok(refs)
}

pub const MERGE_CANDIDATE_CONTENT_CAPABILITY: &str = "kb.merge.candidate.content";

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct MergeCandidateFingerprint {
    pub bytes: u64,
    pub sha256: String,
}

fn candidate_content_limit() -> u64 {
    16 * 1024
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct MergeCandidateContentArgs {
    #[serde(default)]
    pub source_workspace_id: Option<Uuid>,
    #[serde(default)]
    pub allow_archived_source: bool,
    pub expected_source_scope_id: Uuid,
    pub expected_source_policy: Value,
    pub candidate: MergeCandidateRef,
    pub expected_source_digest: String,
    pub field: String,
    pub fingerprint: MergeCandidateFingerprint,
    #[serde(default)]
    pub offset: u64,
    #[serde(default = "candidate_content_limit")]
    pub limit: u64,
}

impl MergeCandidateContentArgs {
    pub(crate) fn validate(&self) -> Result<(), RpcError> {
        normalize_candidate_refs(vec![self.candidate.clone()])?;
        merge_check_digest(&self.expected_source_digest, "expected_source_digest")?;
        merge_check_digest(&self.fingerprint.sha256, "fingerprint")?;
        if self.expected_source_scope_id.is_nil()
            || !self.expected_source_policy.is_object()
            || ![&self.expected_source_digest, &self.fingerprint.sha256]
                .iter()
                .all(|digest| {
                    digest
                        .bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                })
            || self.offset > self.fingerprint.bytes
            || self.fingerprint.bytes > 1024 * 1024
            || !(4..=16 * 1024).contains(&self.limit)
            || ![
                "title",
                "body",
                "process",
                "structure",
                "relation_summary",
                "confidence",
                "status",
                "category_id",
                "category_path",
                "tags",
                "related_labels",
                "evidence",
                "relations",
                "relation_endpoint_revisions",
                "reason",
            ]
            .contains(&self.field.as_str())
        {
            return Err(RpcError::invalid_params(
                "candidate content requires a supported field, bounded fingerprint and UTF-8 page limit from 4 to 16384",
            ));
        }
        Ok(())
    }
}
