//! Saved, bounded per-item collection projections from the actual merge plan.
use super::merge_mapping::field_summary;
use super::*;

const COLLECTION_DETAIL_LIMIT: usize = 20;
const MAX_SAVED_DETAILS_BYTES: usize = 1024 * 1024;

pub(super) struct CollectionProjection {
    pub summary: Value,
    pub full: Value,
}

pub(super) struct DetailBudget {
    used: usize,
}
impl DetailBudget {
    pub fn new() -> Self {
        Self { used: 1024 }
    }
    pub fn remaining(&self) -> usize {
        MAX_SAVED_DETAILS_BYTES.saturating_sub(self.used)
    }
    pub fn reserve(&mut self, bytes: usize) -> KbResult<()> {
        if bytes > self.remaining() {
            return Err(details_quota());
        }
        self.used += bytes;
        Ok(())
    }
    fn push(&mut self, rows: &mut Vec<Value>, row: KbResult<Value>) -> KbResult<()> {
        let row = row?;
        self.reserve(serde_json::to_vec(&row).map_err(storage_error)?.len() + 1)?;
        rows.push(row);
        Ok(())
    }
}

fn details_quota() -> crate::wire::RpcError {
    capacity(
        KbScope::Workspace,
        "collection_details",
        "kb_merge_quota",
        "saved collection details exceed the 1 MiB budget; select fewer source items",
    )
}

pub(super) fn saved_details(
    items: Value,
    job: Uuid,
    plan: &str,
    workspace: Uuid,
    source: Uuid,
    target: Uuid,
) -> KbResult<Value> {
    let record = json!({"version":1,"job_id":job,"plan_digest":plan,
        "source_workspace_id":workspace,"source_scope_id":source,"target_scope_id":target,"items":items});
    let result = json!({"digest":canonical_digest(&record)?,"record":record});
    if serde_json::to_vec(&result).map_err(storage_error)?.len() > MAX_SAVED_DETAILS_BYTES {
        return Err(details_quota());
    }
    Ok(result)
}

pub(super) fn details_metadata(summary: &Value) -> Value {
    match summary.get("collection_details") {
        Some(details) if details["record"]["version"] == 1 && details["digest"].is_string() => {
            json!({"version":1,"digest":details["digest"]})
        }
        _ => Value::Null,
    }
}

fn details_unavailable() -> crate::wire::RpcError {
    conflict(
        KbScope::Workspace,
        "collection_details",
        "kb_merge_collection_unavailable",
        "this job has no valid saved collection details; current target data cannot reconstruct them",
    )
}

impl Storage {
    pub(crate) fn kb_merge_collection_query(
        &self,
        args: &crate::kb::MergeCollectionArgs,
    ) -> KbResult<Value> {
        self.check_healthy().map_err(storage_error)?;
        let (workspace, source) = self.kb_resolve_merge_source(MergeSourceOptions {
            scope: KbScope::Workspace,
            source_workspace_id: args.source_workspace_id,
            allow_archived_source: false,
        })?;
        let job = merge_job(&self.db, &source.to_string(), args.job_id)?;
        if job.plan_digest != args.plan_digest {
            return Err(conflict(
                KbScope::Workspace,
                "plan_digest",
                "kb_merge_collection_stale",
                "collection page does not match the selected saved plan",
            ));
        }
        let summary: Value =
            serde_json::from_str(&job.summary_json).map_err(|_| details_unavailable())?;
        let saved = summary
            .get("collection_details")
            .ok_or_else(details_unavailable)?;
        let record = &saved["record"];
        let digest = saved["digest"].as_str().ok_or_else(details_unavailable)?;
        if record["version"] != 1
            || record["job_id"] != json!(job.id)
            || record["plan_digest"] != job.plan_digest
            || record["source_workspace_id"] != json!(workspace)
            || record["source_scope_id"] != json!(source)
            || record["target_scope_id"] != json!(job.target_scope_id)
            || serde_json::to_vec(saved).map_err(storage_error)?.len() > MAX_SAVED_DETAILS_BYTES
            || canonical_digest(record)? != digest
        {
            return Err(details_unavailable());
        }
        if digest != args.expected_details_digest {
            return Err(conflict(
                KbScope::Workspace,
                "expected_details_digest",
                "kb_merge_collection_stale",
                "collection page does not match the selected saved details",
            ));
        }
        let item = record["items"]
            .as_array()
            .ok_or_else(details_unavailable)?
            .iter()
            .find(|item| item["source_item_id"] == json!(args.source_item_id))
            .ok_or_else(|| {
                invalid(
                    KbScope::Workspace,
                    "source_item_id",
                    "kb_merge_collection_invalid",
                    "source item is not part of this job's explicit collection details",
                )
            })?;
        let collection = &item["collections"][&args.collection];
        let entries = collection["entries"]
            .as_array()
            .ok_or_else(details_unavailable)?;
        let total = entries.len() as u64;
        if collection["total"] != total {
            return Err(details_unavailable());
        }
        if args.offset > total {
            return Err(invalid(
                KbScope::Workspace,
                "offset",
                "kb_merge_collection_invalid",
                "collection page offset exceeds the saved total",
            ));
        }
        let end = total.min(args.offset.saturating_add(args.limit));
        Ok(
            json!({"version":1,"job_id":job.id,"plan_digest":job.plan_digest,"details_digest":digest,
            "source_workspace_id":workspace,"source_scope_id":source,"target_scope_id":job.target_scope_id,
            "source_item_id":args.source_item_id,"source_revision":item["source_revision"],
            "target_item_id":item["target_item_id"],"expected_target_revision":item["expected_target_revision"],
            "collection":args.collection,"total":total,"counts":collection["counts"],
            "offset":args.offset,"limit":args.limit,"next_offset":(end<total).then_some(end),
            "entries":&entries[args.offset as usize..end as usize]}),
        )
    }
}

/// Preserve the target's spelling for an existing normalized label key.
/// The database key is (item_id, label_key), rather than the displayed text.
pub(super) fn merge_union_labels(current: &[String], incoming: &[String]) -> Vec<String> {
    let mut labels = BTreeMap::new();
    for label in current.iter().chain(incoming) {
        labels
            .entry(name_key(label))
            .or_insert_with(|| label.clone());
    }
    labels.into_values().collect()
}

fn summary(value: &Value) -> KbResult<Value> {
    Ok(field_summary(&match value {
        Value::String(text) => text.clone(),
        other => serde_json::to_string(other).map_err(storage_error)?,
    }))
}

fn entry(
    source: Option<Uuid>,
    target: Option<Uuid>,
    action: &'static str,
    before: Option<Value>,
    after: Option<Value>,
) -> KbResult<Value> {
    Ok(
        json!({"source_ref":source,"target_ref":target,"action":action,
        "before":before.as_ref().map(summary).transpose()?,
        "after":after.as_ref().map(summary).transpose()?}),
    )
}

fn action(before: &Option<Value>, after: &Value) -> &'static str {
    match before {
        None => "add",
        Some(before) if before == after => "unchanged",
        Some(_) => "update",
    }
}

fn section(mut entries: Vec<Value>) -> (Value, Value) {
    let mut counts = json!({"add":0,"update":0,"unchanged":0,"retain":0,"conflict":0});
    for row in &entries {
        let key = row["action"].as_str().expect("internal collection action");
        counts[key] = json!(counts[key].as_u64().unwrap_or_default() + 1);
    }
    let rank = |row: &Value| match row["action"].as_str() {
        Some("conflict") => 0,
        Some("update") => 1,
        Some("add") => 2,
        Some("unchanged") => 3,
        _ => 4,
    };
    entries.sort_by(|a, b| {
        rank(a)
            .cmp(&rank(b))
            .then_with(|| a.to_string().cmp(&b.to_string()))
    });
    let total = entries.len();
    let summary = json!({"total":total,"counts":counts,"limit":COLLECTION_DETAIL_LIMIT,
        "truncated":total>COLLECTION_DETAIL_LIMIT,"entries":&entries[..total.min(COLLECTION_DETAIL_LIMIT)]});
    (
        summary,
        json!({"total":total,"counts":counts,"entries":entries}),
    )
}

fn mapping(plan: &MergePlan, kind: &str, source: Uuid) -> KbResult<Uuid> {
    plan.mappings
        .iter()
        .find(|row| row.kind == kind && row.source_ref == source)
        .map(|row| row.target_id)
        .ok_or_else(internal)
}

fn evidence_value(evidence: &MergeEvidence) -> Value {
    json!({"kind":evidence.kind,"locator":evidence.locator,
        "excerpt":evidence.excerpt,"captured_at":evidence.captured_at})
}

fn relation_value(relation: &MergeSourceRelation) -> Value {
    json!({"from_item_id":relation.from_item_id,"to_item_id":relation.to_item_id,
        "relation_type":relation.relation_type,"direction":relation.direction,
        "process_note":relation.process_note,"structure_note":relation.structure_note,
        "confidence":relation.confidence,"evidence_ids":relation.evidence_ids})
}

pub(super) fn merge_collection_changes(
    conn: &Connection,
    plan: &MergePlan,
    source: &MergeSourceItem,
    target: Uuid,
    budget: &mut DetailBudget,
) -> KbResult<CollectionProjection> {
    let target_scope = plan.target_scope_id.to_string();
    let source_ids = plan
        .update
        .as_ref()
        .and_then(|update| update.group_for(source.id))
        .map(|group| group.source_item_ids.clone())
        .unwrap_or_else(|| vec![source.id]);
    // Every existing target row must occur in the projection (including retain).
    // Reject impossible sizes before loading their payloads into memory.
    let count: i64 = conn.query_row("SELECT
        (SELECT COUNT(*) FROM kb_item_tags WHERE item_id=?1) +
        (SELECT COUNT(*) FROM kb_item_related_labels WHERE item_id=?1) +
        (SELECT COUNT(*) FROM kb_evidence WHERE item_id=?1) +
        (SELECT COUNT(*) FROM kb_relations WHERE scope_id=?2 AND (from_item_id=?1 OR to_item_id=?1))",
        params![target.to_string(),&target_scope], |row| row.get(0)).map_err(storage_error)?;
    if count as usize > budget.remaining() / 128 {
        return Err(details_quota());
    }
    let current_tags = merge_item_tags(conn, target)?;
    let mut used_tags = HashSet::new();
    let mut tags = Vec::new();
    for tag in &source.tags {
        let id = mapping(plan, "tag", tag.id)?;
        used_tags.insert(id);
        let before = current_tags
            .iter()
            .find(|row| row.id == id)
            .map(|row| json!(row.name));
        let stored_name: Option<String> = conn
            .query_row(
                "SELECT name FROM kb_tags WHERE scope_id=?1 AND id=?2",
                params![&target_scope, id.to_string()],
                |row| row.get(0),
            )
            .optional()
            .map_err(storage_error)?;
        let after = json!(stored_name.as_deref().unwrap_or(&tag.name));
        budget.push(
            &mut tags,
            entry(
                Some(tag.id),
                Some(id),
                action(&before, &after),
                before,
                Some(after),
            ),
        )?;
    }
    for tag in current_tags
        .iter()
        .filter(|row| !used_tags.contains(&row.id))
    {
        budget.push(
            &mut tags,
            entry(
                None,
                Some(tag.id),
                "retain",
                Some(json!(tag.name)),
                Some(json!(tag.name)),
            ),
        )?;
    }

    let current_labels = merge_item_labels(conn, target)?;
    let desired_labels = merge_union_labels(&current_labels, &source.labels);
    let source_keys: HashSet<_> = source.labels.iter().map(|label| name_key(label)).collect();
    let mut labels = Vec::new();
    for label in desired_labels {
        let key = name_key(&label);
        let before = current_labels
            .iter()
            .find(|label| name_key(label) == key)
            .map(|label| json!(label));
        let after = json!(label);
        let label_action = if source_keys.contains(&key) {
            action(&before, &after)
        } else {
            "retain"
        };
        budget.push(
            &mut labels,
            entry(None, None, label_action, before, Some(after)),
        )?;
    }

    let current_evidence = merge_evidence_map(conn, &target_scope, &[target])?
        .remove(&target)
        .unwrap_or_default();
    let mut used_evidence = HashSet::new();
    let mut evidence = Vec::new();
    for item in &source.evidence {
        let id = mapping(plan, "evidence", item.id)?;
        used_evidence.insert(id);
        let before = current_evidence
            .iter()
            .find(|row| row.id == id)
            .map(evidence_value);
        let after = evidence_value(item);
        budget.push(
            &mut evidence,
            entry(
                Some(item.id),
                Some(id),
                action(&before, &after),
                before,
                Some(after),
            ),
        )?;
    }
    for item in current_evidence
        .iter()
        .filter(|row| !used_evidence.contains(&row.id))
    {
        let value = evidence_value(item);
        budget.push(
            &mut evidence,
            entry(
                None,
                Some(item.id),
                "retain",
                Some(value.clone()),
                Some(value),
            ),
        )?;
    }

    let mut statement = conn.prepare("SELECT id FROM kb_relations WHERE scope_id=?1 AND (from_item_id=?2 OR to_item_id=?2) ORDER BY id").map_err(storage_error)?;
    let ids = statement
        .query_map(params![&target_scope, target.to_string()], |row| {
            uuid_column(row, 0)
        })
        .map_err(storage_error)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(storage_error)?;
    drop(statement);
    let mut current_relations = BTreeMap::new();
    for id in ids {
        let relation =
            merge_source_relation_by_id(conn, &target_scope, id)?.ok_or_else(internal)?;
        current_relations.insert(id, relation_value(&relation));
    }
    let mut used_relations = HashSet::new();
    let mut relations = Vec::new();
    let item_target = |id| {
        plan.units
            .iter()
            .find(|unit| unit.kind == "item" && unit.source_ref == id)
            .map(|unit| unit.target_id)
            .ok_or_else(internal)
    };
    for relation in plan.source.relations.iter().filter(|row| {
        source_ids.contains(&row.from_item_id) || source_ids.contains(&row.to_item_id)
    }) {
        let unit = plan
            .units
            .iter()
            .find(|unit| unit.kind == "relation" && unit.source_ref == relation.id)
            .ok_or_else(internal)?;
        used_relations.insert(unit.target_id);
        let mut desired = relation.clone();
        desired.from_item_id = item_target(relation.from_item_id)?;
        desired.to_item_id = item_target(relation.to_item_id)?;
        desired.evidence_ids.clear();
        for source_evidence in &relation.evidence_ids {
            match mapping(plan, "evidence", *source_evidence) {
                Ok(id) => desired.evidence_ids.push(id),
                // The planner records a conflict and omits unmapped evidence.
                // Preserve that candidate projection without claiming success.
                Err(_) if unit.error_code.is_some() => {}
                Err(error) => return Err(error),
            }
        }
        desired.evidence_ids.sort_unstable();
        let before = current_relations.get(&unit.target_id).cloned();
        let after = relation_value(&desired);
        let relation_action = if unit.error_code.is_some() {
            "conflict"
        } else {
            action(&before, &after)
        };
        budget.push(
            &mut relations,
            entry(
                Some(relation.id),
                Some(unit.target_id),
                relation_action,
                before,
                Some(after),
            ),
        )?;
    }
    for (id, value) in current_relations
        .into_iter()
        .filter(|(id, _)| !used_relations.contains(id))
    {
        budget.push(
            &mut relations,
            entry(None, Some(id), "retain", Some(value.clone()), Some(value)),
        )?;
    }
    let (tags, full_tags) = section(tags);
    let (labels, full_labels) = section(labels);
    let (evidence, full_evidence) = section(evidence);
    let (relations, full_relations) = section(relations);
    Ok(CollectionProjection {
        summary: json!({"version":1,"tags":tags,"related_labels":labels,"evidence":evidence,"relations":relations}),
        full: json!({"tags":full_tags,"related_labels":full_labels,"evidence":full_evidence,"relations":full_relations}),
    })
}
