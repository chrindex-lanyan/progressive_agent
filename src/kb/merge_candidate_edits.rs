//! Explicit pending text edits never change the selected source representation.
use super::*;
use std::collections::BTreeMap;

pub const MERGE_CANDIDATE_EDITS_CAPABILITY: &str = "kb.merge.candidate.edits";

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct MergeCandidateContentEdit {
    pub source_item_id: Uuid,
    pub fields: BTreeMap<String, String>,
}

pub(crate) fn validate_content_edits(edits: &[MergeCandidateContentEdit]) -> Result<(), RpcError> {
    let mut seen = BTreeSet::new();
    if edits.is_empty() || edits.len() > 64 {
        return Err(RpcError::invalid_params(
            "content_edits must contain 1..64 explicit targets",
        ));
    }
    for edit in edits {
        if edit.source_item_id.is_nil()
            || !seen.insert(edit.source_item_id)
            || edit.fields.is_empty()
        {
            return Err(RpcError::invalid_params(
                "content edits require unique source identities and nonempty fields",
            ));
        }
        for (name, text) in &edit.fields {
            let field = match name.as_str() {
                "title" => "title",
                "body" => "body",
                "process" => "process",
                "structure" => "structure",
                "relation_summary" => "relation_summary",
                _ => {
                    return Err(RpcError::invalid_params(
                        "only title, body and the three knowledge text fields may be organized",
                    ));
                }
            };
            if field != "body" && text.trim().is_empty() {
                return Err(RpcError::invalid_params(
                    "organized title and knowledge elements must not be blank",
                ));
            }
            if field == "title" && text.trim() != text {
                return Err(RpcError::invalid_params(
                    "organized title must not have surrounding whitespace",
                ));
            }
            check_text(
                text,
                if field == "title" {
                    MAX_TITLE_BYTES
                } else {
                    MAX_TEXT_BYTES
                },
                KbScope::Workspace,
                field,
                "kb_text_too_long",
            )?;
        }
    }
    let bytes = serde_json::to_vec(edits)
        .map_err(|_| RpcError::invalid_params("invalid content edits"))?
        .len();
    if bytes > 1024 * 1024 {
        return Err(RpcError::invalid_params(
            "content edits exceed the bounded candidate snapshot",
        ));
    }
    Ok(())
}
