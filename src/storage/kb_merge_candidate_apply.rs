//! Bounded candidate plans apply atomically after separate, explicit review.
use super::*;
use crate::kb::MergeCandidateApplyArgs;

fn invalid_confirmation() -> RpcError {
    conflict(
        KbScope::Workspace,
        "target_reviews",
        "kb_merge_candidate_confirmation_stale",
        "confirm every target of the unchanged saved plan and job revision",
    )
}

/// Compare the committed representation with the content the user reviewed.
/// This uses actual target rows, not the plan's projection or source status.
fn actual_fields(tx: &Transaction<'_>, scope: &str, target: Uuid) -> KbResult<Value> {
    let mut item = merge_candidate_plan::base_item(tx, scope, target)?.ok_or_else(internal)?;
    let row = get_item_row(tx, scope, target)?.ok_or_else(internal)?;
    item.tags.sort_by_key(|tag| tag.id);
    item.evidence.sort_by_key(|entry| entry.id);
    let mut relations = merge_candidates::complete_relations(tx, scope, target)?;
    relations.sort_by_key(|r| r.id);
    let relations: Vec<_> = relations.into_iter().map(|mut r| {
        r.evidence_ids.sort();
        json!({"id":r.id,"from_item_id":r.from_item_id,"to_item_id":r.to_item_id,
            "relation_type":r.relation_type,"direction":r.direction,"process_note":r.process_note,
            "structure_note":r.structure_note,"confidence":r.confidence,"evidence_ids":r.evidence_ids})
    }).collect();
    Ok(
        json!({"title":item.title,"body":item.body,"process":item.process,"structure":item.structure,
        "relation_summary":item.relation_summary,"confidence":item.confidence,"status":row.status,
        "category_path":item.category_path,
        "tags":item.tags.iter().map(|tag|json!({"id":tag.id,"name":tag.name})).collect::<Vec<_>>(),
        "related_labels":item.labels,
        "evidence":item.evidence.iter().map(|e|json!({"id":e.id,"kind":e.kind,"locator":e.locator,"excerpt":e.excerpt,"captured_at":e.captured_at})).collect::<Vec<_>>(),
        "relations":relations}),
    )
}

impl Storage {
    pub(crate) fn kb_merge_candidate_apply(
        &mut self,
        args: &MergeCandidateApplyArgs,
        actor: &str,
        limits: &KbLimits,
        operation: Option<&KbOperation>,
    ) -> KbResult<Value> {
        self.check_healthy()?;
        args.validate()?;
        if operation
            .is_none_or(|op| op.id != args.operation_id || op.kind != "kb.merge.candidate.apply")
        {
            return Err(invalid_confirmation());
        }
        let (workspace, source) = self.kb_resolve_merge_source(MergeSourceOptions {
            scope: KbScope::Workspace,
            source_workspace_id: args.source_workspace_id,
            // The persisted policy is checked below; callers cannot opt in now.
            allow_archived_source: true,
        })?;
        let source = source.to_string();
        let gate = (workspace == self.workspace_id).then(|| self.workspace_gate());
        let tx = quota::begin(&mut self.db)?;
        if let Some(value) = operation_check(&tx, KbScope::Workspace, &source, operation)? {
            tx.commit()?;
            return Ok(value);
        }
        let job = merge_job(&tx, &source, args.job_id)?;
        if job.status != "planned"
            || job.cancel_requested != 0
            || job.revision != args.expected_revision
            || job.plan_digest != args.plan_digest
        {
            return Err(invalid_confirmation());
        }
        let _maintenance = merge_begin_source_maintenance(gate.as_ref(), &tx, workspace)?;
        if merge_other_job_busy(&tx, &source, Some(job.id))? {
            return Err(merge_history_busy());
        }
        let target = job.target_scope_id.to_string();
        if scope_archived_tx(&tx, &target)? {
            return Err(conflict(
                KbScope::Global,
                "scope",
                "kb_scope_archived",
                "archived knowledge base is read-only",
            ));
        }
        let plan = merge_candidate_review::checked_plan(&tx, workspace, &job, limits)?;
        if merge_snapshot_busy(&plan.source.busy) {
            return Err(merge_source_busy_error(&plan.source.busy));
        }
        if !plan.conflicts.is_empty() {
            return Err(conflict(
                KbScope::Workspace,
                "job_id",
                "kb_merge_candidate_conflict",
                "resolve saved candidate conflicts and create a new plan before applying",
            ));
        }
        let units = merge_units_for_job(&tx, job.id)?;
        let mappings = merge_mappings_for_job(&tx, job.id)?;
        let targets: BTreeSet<_> = units
            .iter()
            .filter(|u| u.kind == "item")
            .map(|u| u.target_id)
            .collect();
        if targets
            != args
                .target_reviews
                .iter()
                .map(|r| r.target_item_id)
                .collect()
            || units
                .iter()
                .any(|u| u.status != "pending" || u.applied_revision.is_some())
        {
            return Err(invalid_confirmation());
        }
        let mut fields = BTreeMap::new();
        for approved in &args.target_reviews {
            let (review, contents) = merge_candidate_review::target_review(
                &tx,
                workspace,
                &job,
                &plan,
                approved.target_item_id,
            )?;
            if review["review_digest"] != approved.review_digest {
                return Err(invalid_confirmation());
            }
            fields.insert(approved.target_item_id, contents);
        }
        merge_validate_target_for_job(&tx, &job, &units, &mappings, Some(&plan.source))?;
        let before = usage_bytes(&tx, &target).map_err(storage_error)?;
        // All units and their provenance share this transaction. No durable
        // applying/partial state exists for this protocol, including on crash.
        for _ in 0..units.len() {
            let next = tx.query_row(
                &format!("{MERGE_UNIT_SELECT} WHERE job_id=?1 AND status='pending' ORDER BY ordinal LIMIT 1"),
                [job.id.to_string()], merge_unit_row).optional().map_err(storage_error)?;
            let Some(unit) = next else {
                break;
            };
            match unit.kind.as_str() {
                "item" => {
                    if let Some(group) = merge_groups::saved_group(&job, unit.source_ref)? {
                        merge_groups::apply_group(
                            &tx,
                            &job,
                            &plan.source,
                            &group,
                            &target,
                            actor,
                            limits,
                        )?;
                    } else {
                        merge_apply_item(
                            &tx,
                            &job,
                            &unit,
                            &source,
                            workspace,
                            &target,
                            Some(&plan.source),
                            actor,
                            limits,
                        )?;
                    }
                }
                "relation" => merge_apply_relation(
                    &tx,
                    &job,
                    &unit,
                    &source,
                    &target,
                    workspace,
                    Some(&plan.source),
                    actor,
                    limits,
                )?,
                _ => return Err(internal()),
            }
        }
        if merge_finalize_status(&tx, &job)?.0 != "completed" {
            return Err(internal());
        }
        for (id, expected) in &fields {
            enforce_item_size(&tx, &target, &id.to_string(), limits, KbScope::Global)?;
            if actual_fields(&tx, &target, *id)? != *expected {
                return Err(conflict(
                    KbScope::Global,
                    "target",
                    "kb_merge_candidate_projection_mismatch",
                    "applied target differs from reviewed content; the entire application was rolled back",
                ));
            }
        }
        let after = usage_bytes(&tx, &target).map_err(storage_error)?;
        enforce_total_growth(before, after, limits, KbScope::Global)?;
        let revision = job
            .revision
            .checked_add(1)
            .filter(|r| *r <= i64::MAX as u64)
            .ok_or_else(internal)?;
        let now = now_timestamp();
        let receipt = json!({"version":1,"operation_id":args.operation_id,"plan_digest":job.plan_digest,
            "source_digest":job.source_digest,"target_digest":job.target_digest,"expected_revision":job.revision,
            "job_revision":revision,"target_reviews":args.target_reviews,"confirmed_at":now,
            "atomic":true,"source_unchanged":true});
        let mut summary: Value = serde_json::from_str(&job.summary_json).map_err(storage_error)?;
        summary["candidate_application"] = receipt.clone();
        tx.execute("UPDATE kb_merge_jobs SET status='completed',summary_json=?1,confirmed_at=?2,completed_at=?2,
            updated_at=?2,revision=?3,error_json=NULL WHERE id=?4 AND revision=?5",
            params![serde_json::to_string(&summary).map_err(storage_error)?,now,revision as i64,job.id.to_string(),job.revision as i64])
            .map_err(storage_error)?;
        audit(
            &tx,
            KbScope::Global,
            operation,
            &target,
            None,
            "merge.candidate.apply",
            actor,
            &json!({"job_id":job.id,"confirmation":receipt}),
        )?;
        let job = merge_job(&tx, &source, job.id)?;
        let mut response = merge_apply_response(&tx, &job)?;
        response["version"] = json!(1);
        response["applied"] = json!(true);
        response["atomic"] = json!(true);
        response["operation_id"] = json!(args.operation_id);
        merge_candidates::check_response(&response)?;
        record_operation(&tx, operation, &source, &response)?;
        tx.commit()?;
        Ok(response)
    }
}
