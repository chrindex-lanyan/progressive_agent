//! A target group is one atomic write, with a durable unit for every origin.
use super::*;
use crate::kb::MergeItemGroup;

pub(super) fn saved_group(job: &MergeJobRow, source: Uuid) -> KbResult<Option<MergeItemGroup>> {
    let Some(value) = merge_job_update(job).and_then(|update| update.get("item_groups").cloned())
    else {
        return Ok(None);
    };
    let groups: Vec<MergeItemGroup> = serde_json::from_value(value).map_err(storage_error)?;
    Ok(
        crate::kb::normalize_merge_groups(groups, KbScope::Workspace)?
            .into_iter()
            .find(|group| group.source_item_ids.contains(&source)),
    )
}

pub(super) fn projection(
    source: &MergeSourceSnapshot,
    group: &MergeItemGroup,
) -> KbResult<MergeSourceItem> {
    let mut primary = source
        .items
        .iter()
        .find(|item| item.id == group.primary_source_item_id)
        .cloned()
        .ok_or_else(internal)?;
    let mut tags: BTreeMap<Uuid, MergeTag> = primary
        .tags
        .iter()
        .map(|tag| (tag.id, tag.clone()))
        .collect();
    let mut evidence: BTreeMap<Uuid, MergeEvidence> = primary
        .evidence
        .iter()
        .map(|entry| (entry.id, entry.clone()))
        .collect();
    for id in &group.source_item_ids {
        if *id == primary.id {
            continue;
        }
        let item = source
            .items
            .iter()
            .find(|item| item.id == *id)
            .ok_or_else(internal)?;
        for tag in &item.tags {
            tags.entry(tag.id).or_insert_with(|| tag.clone());
        }
        primary.labels = merge_union_labels(&primary.labels, &item.labels);
        for entry in &item.evidence {
            if evidence.insert(entry.id, entry.clone()).is_some() {
                return Err(internal());
            }
        }
    }
    primary.tags = tags.into_values().collect();
    primary.evidence = evidence.into_values().collect();
    Ok(primary)
}

pub(super) fn category_needed(
    source: &MergeSourceSnapshot,
    update: Option<&MergeUpdateOptions>,
    path: &[String],
) -> bool {
    let Some(groups) = update.and_then(|update| update.item_groups.as_ref()) else {
        return true;
    };
    groups.iter().any(|group| {
        source.items.iter().any(|item| {
            item.id == group.primary_source_item_id && item.category_path.starts_with(path)
        })
    })
}

pub(super) fn validate_relations(
    source: &MergeSourceSnapshot,
    targets: &HashMap<Uuid, Uuid>,
) -> KbResult<()> {
    let mut keys = BTreeMap::<(Uuid, Uuid, String, String), Vec<Uuid>>::new();
    let mut conflicts = Vec::new();
    for relation in &source.relations {
        let from = *targets.get(&relation.from_item_id).ok_or_else(internal)?;
        let to = *targets.get(&relation.to_item_id).ok_or_else(internal)?;
        if from == to {
            conflicts.push(json!({"kind":"relation","source_ref":relation.id,"code":"kb_merge_group_self_relation"}));
        } else {
            keys.entry((
                from,
                to,
                relation.relation_type.clone(),
                relation.direction.clone(),
            ))
            .or_default()
            .push(relation.id);
        }
    }
    for ids in keys.into_values().filter(|ids| ids.len() > 1) {
        for id in ids {
            conflicts.push(json!({"kind":"relation","source_ref":id,"code":"kb_merge_group_relation_collision"}));
        }
    }
    if conflicts.is_empty() {
        let acyclic: Vec<_> = source
            .relations
            .iter()
            .filter(|relation| {
                matches!(
                    relation.relation_type.as_str(),
                    "causal" | "composition" | "dependency"
                )
            })
            .collect();
        let mut edges = BTreeMap::<Uuid, Vec<Uuid>>::new();
        for relation in &acyclic {
            edges
                .entry(targets[&relation.from_item_id])
                .or_default()
                .push(targets[&relation.to_item_id]);
        }
        for relation in acyclic {
            let from = targets[&relation.from_item_id];
            let mut pending = vec![targets[&relation.to_item_id]];
            let mut visited = BTreeSet::new();
            while let Some(node) = pending.pop() {
                if node == from {
                    conflicts.push(json!({"kind":"relation","source_ref":relation.id,"code":"kb_merge_group_relation_cycle"}));
                    break;
                }
                if visited.insert(node)
                    && let Some(next) = edges.get(&node)
                {
                    pending.extend(next);
                }
            }
        }
    }
    if conflicts.is_empty() {
        return Ok(());
    }
    conflicts.sort_by_key(|row| row["source_ref"].to_string());
    let total = conflicts.len();
    conflicts.truncate(20);
    Err(conflict(KbScope::Workspace,"item_groups","kb_merge_group_relation_conflict",
        "grouped sources collapse relations or create a directed cycle; revise the groups before planning")
        .with_data(json!({"section":"kb","scope":"workspace","field":"item_groups","code":"kb_merge_group_relation_conflict",
            "total":total,"limit":20,"truncated":total>20,"conflicts":conflicts})))
}

pub(super) fn origins(job: &MergeJobRow, source: Uuid) -> KbResult<Vec<Uuid>> {
    Ok(saved_group(job, source)?
        .map(|group| group.source_item_ids)
        .unwrap_or_else(|| vec![source]))
}

pub(super) fn append_source(
    conn: &Connection,
    job: &MergeJobRow,
    source: Uuid,
    target: Uuid,
) -> KbResult<bool> {
    if !merge_job_update(job).is_some_and(|update| {
        update.get("item_mappings").is_some() || update.get("item_groups").is_some()
    }) {
        return Ok(false);
    }
    for origin in origins(job, source)? {
        if !merge_has_item_source(
            conn,
            &job.source_scope_id.to_string(),
            &job.target_scope_id.to_string(),
            origin,
            target,
        )? {
            return Ok(true);
        }
    }
    Ok(false)
}

pub(super) fn apply_group(
    tx: &Transaction<'_>,
    job: &MergeJobRow,
    source: &MergeSourceSnapshot,
    group: &MergeItemGroup,
    target_scope: &str,
    actor: &str,
    limits: &KbLimits,
) -> KbResult<()> {
    let units = merge_units_for_job(tx, job.id)?;
    for id in &group.source_item_ids {
        let unit = units
            .iter()
            .find(|unit| unit.kind == "item" && unit.source_ref == *id)
            .ok_or_else(internal)?;
        let item = source
            .items
            .iter()
            .find(|item| item.id == *id)
            .ok_or_else(|| merge_stale(&source.digest))?;
        if unit.action != "update"
            || unit.status != "pending"
            || unit.target_id != group.target_item_id
            || unit.base_target_revision != Some(group.expected_target_revision)
            || unit.applied_revision.is_some()
        {
            return Err(merge_target_stale("item_group"));
        }
        if item.digest != unit.source_digest {
            return Err(merge_stale(&source.digest));
        }
    }
    let primary = units
        .iter()
        .find(|unit| unit.kind == "item" && unit.source_ref == group.primary_source_item_id)
        .ok_or_else(internal)?;
    let merged = projection(source, group)?;
    merge_apply_item_update(tx, job, primary, &merged, target_scope, actor, limits)?;
    let applied =
        merge_item_unit_for_source(tx, job.id, primary.source_ref)?.ok_or_else(internal)?;
    if !matches!(applied.status.as_str(), "applied" | "skipped")
        || applied.applied_revision.is_none()
    {
        return Err(internal());
    }
    for unit in units.iter().filter(|unit| {
        unit.kind == "item"
            && unit.id != primary.id
            && group.source_item_ids.contains(&unit.source_ref)
    }) {
        merge_update_unit(tx, unit.id, &applied.status, applied.applied_revision, None)?;
    }
    Ok(())
}
