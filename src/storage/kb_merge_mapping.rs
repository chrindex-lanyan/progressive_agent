use super::*;
use crate::kb::MergeItemMapping;

pub(super) fn merge_explicit_item_target(
    conn: &Connection,
    target_scope: &str,
    mapping: &MergeItemMapping,
) -> KbResult<u64> {
    let target = get_item_row(conn, target_scope, mapping.target_item_id)?.ok_or_else(|| {
        conflict(
            KbScope::Global,
            "item_mappings",
            "kb_merge_mapping_target_missing",
            "explicit merge target must exist in the global scope",
        )
    })?;
    if target.status != "active" {
        return Err(conflict(
            KbScope::Global,
            "item_mappings",
            "kb_merge_mapping_target_inactive",
            "explicit merge target must be active",
        ));
    }
    let revision = u64::try_from(target.revision).map_err(|_| internal())?;
    if revision != mapping.expected_target_revision {
        return Err(conflict(
            KbScope::Global,
            "expected_target_revision",
            "kb_merge_mapping_revision_mismatch",
            "explicit merge target revision changed",
        )
        .with_data(json!({
            "section":"kb", "scope":"global", "field":"expected_target_revision",
            "code":"kb_merge_mapping_revision_mismatch", "source_ref":mapping.source_item_id,
            "target_id":mapping.target_item_id, "current_revision":revision,
        })));
    }
    Ok(revision)
}

pub(super) fn merge_has_item_source(
    conn: &Connection,
    source_scope: &str,
    target_scope: &str,
    source_item: Uuid,
    target_item: Uuid,
) -> KbResult<bool> {
    conn.query_row(
        "SELECT EXISTS(
        SELECT 1 FROM kb_merge_units u JOIN kb_merge_jobs j ON j.id=u.job_id
        WHERE j.source_scope_id=?1 AND j.target_scope_id=?2
          AND u.kind='item' AND u.source_ref=?3 AND u.target_id=?4
          AND u.status IN ('applied','skipped') AND u.applied_revision IS NOT NULL
          AND j.status IN ('completed','partial','cancelled','conflict','failed'))",
        params![
            source_scope,
            target_scope,
            source_item.to_string(),
            target_item.to_string()
        ],
        |row| row.get(0),
    )
    .map_err(storage_error)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn merge_explicit_mapping_history(
    conn: &Connection,
    source_scope: &str,
    target_scope: &str,
    kind: &str,
    source_ref: Uuid,
    owner: (Uuid, Uuid),
    other: Option<(Uuid, Uuid)>,
) -> KbResult<Option<MergeHistoryMapping>> {
    // A source may have been merged into several targets. Bind evidence to its
    // selected owner and relations to both selected endpoints before choosing
    // historical mappings; never retarget another origin's saved evidence.
    let mut statement = conn
        .prepare(
            "SELECT m.target_id,m.target_key
        FROM kb_merge_mappings m JOIN kb_merge_jobs j ON j.id=m.job_id
        WHERE j.source_scope_id=?1 AND j.target_scope_id=?2
          AND m.kind=?3 AND m.source_ref=?4 AND m.status='applied'
          AND j.status IN ('completed','partial','cancelled','conflict','failed')
          AND EXISTS(SELECT 1 FROM kb_merge_units u WHERE u.job_id=j.id
            AND u.kind='item' AND u.source_ref=?5 AND u.target_id=?6
            AND u.status IN ('applied','skipped') AND u.applied_revision IS NOT NULL)
          AND (?7 IS NULL OR EXISTS(SELECT 1 FROM kb_merge_units u WHERE u.job_id=j.id
            AND u.kind='item' AND u.source_ref=?7 AND u.target_id=?8
            AND u.status IN ('applied','skipped') AND u.applied_revision IS NOT NULL))
        ORDER BY m.applied_at DESC,j.rowid DESC",
        )
        .map_err(storage_error)?;
    let rows = statement
        .query_map(
            params![
                source_scope,
                target_scope,
                kind,
                source_ref.to_string(),
                owner.0.to_string(),
                owner.1.to_string(),
                other.map(|pair| pair.0.to_string()),
                other.map(|pair| pair.1.to_string())
            ],
            |row| {
                Ok(MergeHistoryMapping {
                    target_id: uuid_column(row, 0)?,
                    target_key: row.get(1)?,
                })
            },
        )
        .map_err(storage_error)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(storage_error)?;
    if rows
        .iter()
        .map(|row| row.target_id)
        .collect::<BTreeSet<_>>()
        .len()
        > 1
    {
        return Err(merge_history_ambiguous(kind, source_ref));
    }
    Ok(rows.into_iter().next())
}

pub(super) fn field_summary(value: &str) -> Value {
    use sha2::{Digest, Sha256};
    let mut end = value.len().min(128);
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    json!({"excerpt":&value[..end],"bytes":value.len(),
        "sha256":format!("{:x}",Sha256::digest(value.as_bytes())),"truncated":end<value.len()})
}

pub(super) struct ExplicitChanges {
    pub summary: Value,
    pub collections: Value,
}

pub(super) fn merge_explicit_changes(
    conn: &Connection,
    plan: &MergePlan,
) -> KbResult<Option<ExplicitChanges>> {
    let source = &plan.source;
    let target_scope = &plan.target_scope_id.to_string();
    let Some(update) = plan.update.as_ref().filter(|update| update.is_explicit()) else {
        return Ok(None);
    };
    let mappings: Vec<MergeItemMapping> = if let Some(groups) = &update.item_groups {
        groups
            .iter()
            .map(|group| MergeItemMapping {
                source_item_id: group.primary_source_item_id,
                target_item_id: group.target_item_id,
                expected_target_revision: group.expected_target_revision,
            })
            .collect()
    } else {
        update.item_mappings.clone().ok_or_else(internal)?
    };
    let categories = merge_category_map(conn, target_scope)?;
    let mut paths = HashMap::new();
    let mut output = Vec::new();
    let mut collections = Vec::new();
    let mut budget = merge_collections::DetailBudget::new();
    for mapping in &mappings {
        let original = source
            .items
            .iter()
            .find(|item| item.id == mapping.source_item_id)
            .ok_or_else(internal)?;
        let group = update.group_for(mapping.source_item_id);
        let projected = group
            .map(|group| merge_groups::projection(source, group))
            .transpose()?;
        let item = projected.as_ref().unwrap_or(original);
        let target =
            get_item_row(conn, target_scope, mapping.target_item_id)?.ok_or_else(internal)?;
        let before_category = serde_json::to_string(&merge_category_path(
            &categories,
            target.category_id,
            &mut paths,
        )?)
        .map_err(storage_error)?;
        let after_category = serde_json::to_string(&item.category_path).map_err(storage_error)?;
        let before_confidence = target.confidence.to_string();
        let after_confidence = item.confidence.to_string();
        let mut replacements = Vec::new();
        for (field, before, after) in [
            (
                "category",
                before_category.as_str(),
                after_category.as_str(),
            ),
            ("title", target.title.as_str(), item.title.as_str()),
            ("body", target.body.as_str(), item.body.as_str()),
            ("process", target.process.as_str(), item.process.as_str()),
            (
                "structure",
                target.structure.as_str(),
                item.structure.as_str(),
            ),
            (
                "relation_summary",
                target.relation_summary.as_str(),
                item.relation_summary.as_str(),
            ),
            (
                "confidence",
                before_confidence.as_str(),
                after_confidence.as_str(),
            ),
        ] {
            if before != after {
                replacements.push(json!({"field":field,"before":field_summary(before),"after":field_summary(after)}));
            }
        }
        budget.reserve(1024)?;
        let collection = merge_collection_changes(conn, plan, item, target.id, &mut budget)?;
        collections.push(
            json!({"source_item_id":item.id,"source_revision":item.revision,
            "target_item_id":target.id,"expected_target_revision":mapping.expected_target_revision,
            "collections":collection.full}),
        );
        let mut row = json!({"source_item_id":item.id,"source_revision":item.revision,
            "target_item_id":target.id,"expected_target_revision":mapping.expected_target_revision,
            "replacements":replacements,
            "collection_changes":collection.summary,
            "append_source":!merge_has_item_source(conn,&source.scope_id.to_string(),target_scope,item.id,target.id)?,
            "collection_policy":{"tags":"union","related_labels":"union","evidence":"upsert","relations":"upsert"},
        });
        if let Some(group) = group {
            let mut origins = Vec::new();
            for id in &group.source_item_ids {
                let member = source
                    .items
                    .iter()
                    .find(|item| item.id == *id)
                    .ok_or_else(internal)?;
                origins.push(json!({"source_item_id":id,"source_revision":member.revision,
                    "append_source":!merge_has_item_source(conn,&source.scope_id.to_string(),target_scope,*id,target.id)?}));
            }
            row["append_source"] =
                json!(origins.iter().any(|origin| origin["append_source"] == true));
            row["group_sources"] = json!(origins);
        }
        output.push(row);
    }
    Ok(Some(ExplicitChanges {
        summary: Value::Array(output),
        collections: Value::Array(collections),
    }))
}

pub(super) fn merge_explicit_response_limit(
    response: &Value,
    update: Option<&MergeUpdateOptions>,
) -> KbResult<()> {
    if update.is_some_and(MergeUpdateOptions::is_explicit)
        && serde_json::to_vec(response).map_err(storage_error)?.len() > 512 * 1024
    {
        return Err(invalid(
            KbScope::Workspace,
            "item_mappings",
            "kb_merge_quota",
            "explicit merge response exceeds 512 KiB; select fewer source items",
        ));
    }
    Ok(())
}
