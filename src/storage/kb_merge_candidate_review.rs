//! Complete prospective target fields, bound to the saved candidate plan.
use super::*;
use crate::kb::{MergeCandidateReviewArgs, MergeCandidateReviewContentArgs};

const CONTENT_LIMIT: usize = 1024 * 1024;

fn stale() -> RpcError {
    conflict(
        KbScope::Workspace,
        "review",
        "kb_merge_candidate_review_stale",
        "saved source, target or mapping changed; create a new target plan",
    )
}

fn unavailable() -> RpcError {
    conflict(
        KbScope::Workspace,
        "review",
        "kb_merge_candidate_review_unavailable",
        "this job has no frozen target content; save a new candidate plan",
    )
}

fn check_size(value: &Value) -> KbResult<usize> {
    let bytes = serde_json::to_vec(value).map_err(storage_error)?.len();
    if bytes > CONTENT_LIMIT {
        return Err(merge_candidates::snapshot_limit());
    }
    Ok(bytes)
}

fn mapped(plan: &MergePlan, kind: &str, id: Uuid) -> KbResult<Uuid> {
    if kind == "item" {
        return plan
            .units
            .iter()
            .find(|u| u.kind == kind && u.source_ref == id)
            .map(|u| u.target_id)
            .ok_or_else(internal);
    }
    plan.mappings
        .iter()
        .find(|m| m.kind == kind && m.source_ref == id)
        .map(|m| m.target_id)
        .ok_or_else(internal)
}

fn evidence_value(entry: &MergeEvidence, id: Uuid) -> Value {
    json!({"id":id,"kind":entry.kind,"locator":entry.locator,"excerpt":entry.excerpt,"captured_at":entry.captured_at})
}

fn relation_value(entry: &MergeSourceRelation) -> Value {
    json!({"id":entry.id,"from_item_id":entry.from_item_id,"to_item_id":entry.to_item_id,
        "relation_type":entry.relation_type,"direction":entry.direction,"process_note":entry.process_note,
        "structure_note":entry.structure_note,"confidence":entry.confidence,"evidence_ids":entry.evidence_ids})
}

fn target_fields(conn: &Connection, plan: &MergePlan, target: Uuid) -> KbResult<Value> {
    let unit = plan
        .units
        .iter()
        .find(|unit| unit.kind == "item" && unit.target_id == target)
        .ok_or_else(|| {
            invalid(
                KbScope::Workspace,
                "target_item_id",
                "kb_merge_candidate_target_invalid",
                "target must be an item in the saved candidate plan",
            )
        })?;
    let group = plan
        .update
        .as_ref()
        .and_then(|update| update.group_for(unit.source_ref));
    let item = match group {
        Some(group) => merge_groups::projection(&plan.source, group)?,
        None => plan
            .source
            .items
            .iter()
            .find(|item| item.id == unit.source_ref)
            .cloned()
            .ok_or_else(internal)?,
    };
    let sources = group
        .map(|group| group.source_item_ids.clone())
        .unwrap_or_else(|| vec![item.id]);
    let scope = plan.target_scope_id.to_string();
    merge_candidates::check_draft_collections(conn, &scope, target)?;
    let mut tags: BTreeMap<_, _> = merge_item_tags(conn, target)?
        .into_iter()
        .map(|tag| (tag.id, json!({"id":tag.id,"name":tag.name})))
        .collect();
    for tag in &item.tags {
        let id = mapped(plan, "tag", tag.id)?;
        let name: Option<String> = conn
            .query_row(
                "SELECT name FROM kb_tags WHERE scope_id=?1 AND id=?2",
                params![scope, id.to_string()],
                |row| row.get(0),
            )
            .optional()
            .map_err(storage_error)?;
        tags.insert(
            id,
            json!({"id":id,"name":name.as_deref().unwrap_or(&tag.name)}),
        );
    }
    let labels = merge_union_labels(&merge_item_labels(conn, target)?, &item.labels);
    let mut evidence: BTreeMap<_, _> = merge_evidence_map(conn, &scope, &[target])?
        .remove(&target)
        .unwrap_or_default()
        .iter()
        .map(|entry| (entry.id, evidence_value(entry, entry.id)))
        .collect();
    for entry in &item.evidence {
        let id = mapped(plan, "evidence", entry.id)?;
        evidence.insert(id, evidence_value(entry, id));
    }
    let mut relations = BTreeMap::new();
    for relation in merge_candidates::complete_relations(conn, &scope, target)? {
        let mut evidence_ids = relation.evidence_ids;
        evidence_ids.sort();
        relations.insert(relation.id,json!({"id":relation.id,"from_item_id":relation.from_item_id,"to_item_id":relation.to_item_id,
            "relation_type":relation.relation_type,"direction":relation.direction,"process_note":relation.process_note,
            "structure_note":relation.structure_note,"confidence":relation.confidence,"evidence_ids":evidence_ids}));
    }
    for relation in plan
        .source
        .relations
        .iter()
        .filter(|r| sources.contains(&r.from_item_id) || sources.contains(&r.to_item_id))
    {
        let mut desired = relation.clone();
        desired.id = mapped(plan, "relation", relation.id)?;
        desired.from_item_id = mapped(plan, "item", relation.from_item_id)?;
        desired.to_item_id = mapped(plan, "item", relation.to_item_id)?;
        desired.evidence_ids = relation
            .evidence_ids
            .iter()
            .map(|id| mapped(plan, "evidence", *id))
            .collect::<KbResult<_>>()?;
        desired.evidence_ids.sort();
        relations.insert(desired.id, relation_value(&desired));
    }
    let fields = json!({"title":item.title,"body":item.body,"process":item.process,"structure":item.structure,
        "relation_summary":item.relation_summary,"confidence":item.confidence,"status":"active",
        "category_path":item.category_path,"tags":tags.into_values().collect::<Vec<_>>(),"related_labels":labels,
        "evidence":evidence.into_values().collect::<Vec<_>>(),"relations":relations.into_values().collect::<Vec<_>>()});
    check_size(&fields)?;
    Ok(
        json!({"target_item_id":target,"primary_source_item_id":item.id,"source_item_ids":sources,
        "action":unit.action,"expected_target_revision":unit.base_target_revision,"fields":fields}),
    )
}

/// Store only the complete target fingerprints, never a second copy of bodies.
/// This also binds retained data and the spelling of reused global tags.
pub(super) fn freeze(conn: &Connection, plan: &MergePlan) -> KbResult<Value> {
    let targets: BTreeSet<_> = plan
        .units
        .iter()
        .filter(|u| u.kind == "item")
        .map(|u| u.target_id)
        .collect();
    let mut digests = serde_json::Map::new();
    let mut bytes = 0usize;
    for target in targets {
        let value = target_fields(conn, plan, target)?;
        bytes = bytes.saturating_add(check_size(&value)?);
        if bytes > CONTENT_LIMIT {
            return Err(merge_candidates::snapshot_limit());
        }
        digests.insert(target.to_string(), json!(canonical_digest(&value)?));
    }
    Ok(json!({"version":1,"targets":digests}))
}

pub(super) fn checked_plan(
    tx: &Transaction<'_>,
    workspace: Uuid,
    job: &MergeJobRow,
    limits: &KbLimits,
) -> KbResult<MergePlan> {
    if !matches!(job.status.as_str(), "planned" | "cancelled") {
        return Err(unavailable());
    }
    let summary: Value = serde_json::from_str(&job.summary_json).map_err(storage_error)?;
    let frozen = &summary["candidate_target_digests"];
    if frozen["version"] != 1 {
        return Err(unavailable());
    }
    let (candidate, update) = merge_candidate_plan::saved_source(tx, workspace, job, limits)?;
    let mut source = candidate.source;
    let ids = merge_apply_update_selection(&mut source, update.as_ref(), KbScope::Workspace)?;
    let mut plan = build_merge_plan(
        tx,
        source,
        job.target_scope_id,
        update.as_ref(),
        ids.as_ref(),
    )?;
    plan.conflicts.extend(candidate.conflicts);
    if plan.target_digest != job.target_digest || merge_plan_digest(&plan)? != job.plan_digest {
        return Err(stale());
    }
    if let Some(changes) = merge_explicit_changes(tx, &plan)?
        && (changes.summary != summary["target_changes"]
            || changes.collections != summary["collection_details"]["record"]["items"])
    {
        return Err(stale());
    }
    Ok(plan)
}

pub(super) fn target_review(
    tx: &Transaction<'_>,
    workspace: Uuid,
    job: &MergeJobRow,
    plan: &MergePlan,
    target: Uuid,
) -> KbResult<(Value, Value)> {
    let summary: Value = serde_json::from_str(&job.summary_json).map_err(storage_error)?;
    let expected = summary["candidate_target_digests"]["targets"]
        .get(target.to_string())
        .and_then(Value::as_str)
        .ok_or_else(|| {
            invalid(
                KbScope::Workspace,
                "target_item_id",
                "kb_merge_candidate_target_invalid",
                "target must be an item in the saved candidate plan",
            )
        })?;
    let mut value = target_fields(tx, plan, target)?;
    if canonical_digest(&value)? != expected {
        return Err(stale());
    }
    let fields = value["fields"].take();
    value["fields"] = merge_candidates::field_summaries(&fields)?;
    value["version"] = json!(1);
    value["job_id"] = json!(job.id);
    value["plan_digest"] = json!(job.plan_digest);
    value["source_workspace_id"] = json!(workspace);
    value["source_scope_id"] = json!(job.source_scope_id);
    value["target_scope_id"] = json!(job.target_scope_id);
    value["source_digest"] = json!(job.source_digest);
    value["target_digest"] = json!(job.target_digest);
    value["source_policy"] = plan.source.selection["source_policy"].clone();
    value["conflicts"] = json!(plan.conflicts);
    value["read_only"] = json!(true);
    value["requires_review"] = json!(true);
    value["review_digest"] = json!(canonical_digest(&value)?);
    merge_candidates::check_response(&value)?;
    Ok((value, fields))
}

fn read_target(
    tx: &Transaction<'_>,
    workspace: Uuid,
    job: &MergeJobRow,
    args: &MergeCandidateReviewArgs,
    limits: &KbLimits,
) -> KbResult<(Value, Value)> {
    if job.plan_digest != args.plan_digest {
        return Err(stale());
    }
    let plan = checked_plan(tx, workspace, job, limits)?;
    target_review(tx, workspace, job, &plan, args.target_item_id)
}

impl Storage {
    pub(crate) fn kb_merge_candidate_review(
        &self,
        args: &MergeCandidateReviewArgs,
        limits: &KbLimits,
    ) -> KbResult<Value> {
        self.check_healthy()?;
        args.validate()?;
        let (workspace, scope) = self.kb_resolve_merge_source(MergeSourceOptions {
            scope: KbScope::Workspace,
            source_workspace_id: args.source_workspace_id,
            allow_archived_source: true,
        })?;
        let tx = self.db.unchecked_transaction().map_err(storage_error)?;
        let job = merge_job(&tx, &scope.to_string(), args.job_id)?;
        let (value, _) = read_target(&tx, workspace, &job, args, limits)?;
        tx.commit().map_err(storage_error)?;
        Ok(value)
    }

    pub(crate) fn kb_merge_candidate_review_content(
        &self,
        args: &MergeCandidateReviewContentArgs,
        limits: &KbLimits,
    ) -> KbResult<Value> {
        self.check_healthy()?;
        args.validate()?;
        let (workspace, scope) = self.kb_resolve_merge_source(MergeSourceOptions {
            scope: KbScope::Workspace,
            source_workspace_id: args.review.source_workspace_id,
            allow_archived_source: true,
        })?;
        let tx = self.db.unchecked_transaction().map_err(storage_error)?;
        let job = merge_job(&tx, &scope.to_string(), args.review.job_id)?;
        let (review, fields) = read_target(&tx, workspace, &job, &args.review, limits)?;
        if review["review_digest"] != args.expected_review_digest {
            return Err(stale());
        }
        let field = &fields[&args.field];
        let text = field
            .as_str()
            .map(str::to_owned)
            .map(Ok)
            .unwrap_or_else(|| serde_json::to_string(field).map_err(storage_error))?;
        if text.len() as u64 != args.fingerprint.bytes
            || review["fields"][&args.field]["sha256"] != args.fingerprint.sha256
        {
            return Err(stale());
        }
        let start = args.offset as usize;
        if !text.is_char_boundary(start) {
            return Err(invalid(
                KbScope::Workspace,
                "offset",
                "kb_merge_candidate_content_offset_invalid",
                "offset must be a UTF-8 boundary within the field",
            ));
        }
        let mut end = start.saturating_add(args.limit as usize).min(text.len());
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        let value = json!({"version":1,"review":args.review,"review_digest":args.expected_review_digest,
            "field":args.field,"fingerprint":args.fingerprint,"format":if field.is_string(){"text"}else{"json"},
            "offset":start,"limit":args.limit,"next_offset":end,"eof":end==text.len(),"text":&text[start..end],
            "read_only":true,"requires_review":true});
        merge_candidates::check_response(&value)?;
        tx.commit().map_err(storage_error)?;
        Ok(value)
    }
}
