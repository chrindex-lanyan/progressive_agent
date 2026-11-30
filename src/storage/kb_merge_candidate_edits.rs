//! Text organized for a target is stored separately from immutable source facts.
use super::*;
use crate::kb::MergeCandidatePlanArgs;

pub(super) fn apply(
    items: &mut BTreeMap<Uuid, MergeSourceItem>,
    args: &MergeCandidatePlanArgs,
) -> KbResult<Option<(Value, Value)>> {
    let Some(edits) = &args.content_edits else {
        return Ok(None);
    };
    crate::kb::validate_content_edits(edits)?;
    let mut edits = edits.clone();
    edits.sort_by_key(|edit| edit.source_item_id);
    let mut summaries = Vec::new();
    for edit in &edits {
        let primary = args.item_groups.as_ref().is_none_or(|groups| {
            groups
                .iter()
                .any(|group| group.primary_source_item_id == edit.source_item_id)
        });
        let item = items
            .get_mut(&edit.source_item_id)
            .filter(|_| primary)
            .ok_or_else(|| {
                conflict(
                    KbScope::Workspace,
                    "content_edits",
                    "kb_merge_candidate_edit_target_invalid",
                    "organized fields must name an explicitly selected target's primary source",
                )
            })?;
        for (name, text) in &edit.fields {
            let field = match name.as_str() {
                "title" => &mut item.title,
                "body" => &mut item.body,
                "process" => &mut item.process,
                "structure" => &mut item.structure,
                "relation_summary" => &mut item.relation_summary,
                _ => return Err(internal()),
            };
            *field = text.clone();
        }
        item.digest = merge_source_item_digest(item)?;
        summaries.push(json!({"source_item_id":edit.source_item_id,
            "fields":merge_candidates::field_summaries(&json!(edit.fields))?}));
    }
    let record = json!(edits);
    let metadata = json!({"version":1,"sha256":canonical_digest(&record)?,"items":summaries});
    Ok(Some((record, metadata)))
}
