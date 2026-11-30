use super::*;

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct MergeItemMapping {
    pub(crate) source_item_id: Uuid,
    pub(crate) target_item_id: Uuid,
    pub(crate) expected_target_revision: u64,
}

pub(super) fn normalize_explicit_mappings(
    mut mappings: Vec<MergeItemMapping>,
    scope: KbScope,
) -> Result<Vec<MergeItemMapping>, RpcError> {
    let bad = |message| invalid(scope, "item_mappings", "kb_merge_mapping_invalid", message);
    if mappings.is_empty() || mappings.len() > 64 {
        return Err(bad("item_mappings must contain between 1 and 64 entries"));
    }
    let mut sources = BTreeSet::new();
    let mut targets = BTreeSet::new();
    for mapping in &mappings {
        if mapping.source_item_id.is_nil()
            || mapping.target_item_id.is_nil()
            || mapping.source_item_id == mapping.target_item_id
            || mapping.expected_target_revision == 0
            || mapping.expected_target_revision > i64::MAX as u64
        {
            return Err(bad(
                "each mapping requires distinct non-nil item UUIDs and a valid target revision",
            ));
        }
        if !sources.insert(mapping.source_item_id) || !targets.insert(mapping.target_item_id) {
            return Err(bad(
                "each source and target may occur only once in a merge plan",
            ));
        }
    }
    mappings.sort_by_key(|mapping| mapping.source_item_id);
    Ok(mappings)
}
