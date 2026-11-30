//! Explicit primary-source groups; one source workspace and one target per group.
use super::*;

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct MergeItemGroup {
    pub(crate) source_item_ids: Vec<Uuid>,
    pub(crate) primary_source_item_id: Uuid,
    pub(crate) target_item_id: Uuid,
    pub(crate) expected_target_revision: u64,
}

pub(crate) fn normalize_groups(
    mut groups: Vec<MergeItemGroup>,
    scope: KbScope,
) -> Result<Vec<MergeItemGroup>, RpcError> {
    let bad = |message| invalid(scope, "item_groups", "kb_merge_group_invalid", message);
    if groups.is_empty() || groups.len() > 64 {
        return Err(bad("item_groups must contain between 1 and 64 groups"));
    }
    let mut sources = BTreeSet::new();
    let mut targets = BTreeSet::new();
    for group in &mut groups {
        if group.target_item_id.is_nil()
            || group.primary_source_item_id.is_nil()
            || group.expected_target_revision == 0
            || group.expected_target_revision > i64::MAX as u64
            || group.source_item_ids.is_empty()
            || group.source_item_ids.len() > 64
            || !group
                .source_item_ids
                .contains(&group.primary_source_item_id)
            || !targets.insert(group.target_item_id)
        {
            return Err(bad(
                "each group requires a distinct target, explicit primary member and valid target revision",
            ));
        }
        for source in &group.source_item_ids {
            if source.is_nil() || *source == group.target_item_id || !sources.insert(*source) {
                return Err(bad(
                    "each source may occur only once across all groups and must differ from the target",
                ));
            }
        }
        if sources.len() > 64 {
            return Err(bad(
                "item_groups may select at most 64 source items in total",
            ));
        }
        group.source_item_ids.sort_unstable();
    }
    groups.sort_by_key(|group| group.target_item_id);
    Ok(groups)
}

impl MergeUpdateOptions {
    pub(crate) fn is_explicit(&self) -> bool {
        self.item_mappings.is_some() || self.item_groups.is_some()
    }

    pub(crate) fn group_for(&self, source: Uuid) -> Option<&MergeItemGroup> {
        self.item_groups
            .as_ref()?
            .iter()
            .find(|group| group.source_item_ids.contains(&source))
    }

    pub(crate) fn explicit_mapping(&self, source: Uuid) -> Option<MergeItemMapping> {
        if let Some(group) = self.group_for(source) {
            return Some(MergeItemMapping {
                source_item_id: source,
                target_item_id: group.target_item_id,
                expected_target_revision: group.expected_target_revision,
            });
        }
        self.item_mappings
            .as_ref()?
            .iter()
            .find(|row| row.source_item_id == source)
            .cloned()
    }
}
