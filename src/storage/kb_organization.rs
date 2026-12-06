//! Durable one-shot organization records. A completed request only saves a plan.
use super::*;
use crate::kb::{
    ORGANIZATION_KIND, OrganizationArgs, OrganizationListArgs, OrganizationRecord, OrganizationRef,
};

fn failure(code: &'static str, message: &'static str) -> RpcError {
    conflict(KbScope::Workspace, "organization", code, message)
}
fn pending(record: &OrganizationRecord) -> bool {
    matches!(record.state.as_str(), "prepared" | "requesting" | "ready")
}

fn derived_operation(id: Uuid) -> Uuid {
    let hash =
        <sha2::Sha256 as sha2::Digest>::digest(format!("kb.organization.plan.v1:{id}").as_bytes());
    let mut bytes = [0; 16];
    bytes.copy_from_slice(&hash[..16]);
    Uuid::from_bytes(bytes)
}

fn load(conn: &Connection, scope: Uuid, operation: Uuid) -> KbResult<OrganizationRecord> {
    let raw: Option<String> = conn
        .query_row(
            "SELECT result_json FROM kb_ops WHERE scope_id=?1 AND operation_id=?2 AND kind=?3",
            params![scope.to_string(), operation.to_string(), ORGANIZATION_KIND],
            |row| row.get(0),
        )
        .optional()
        .map_err(storage_error)?;
    let mut record: OrganizationRecord = serde_json::from_str(&raw.ok_or_else(|| {
        failure(
            "kb_organization_not_found",
            "organization request not found in this source",
        )
    })?)
    .map_err(storage_error)?;
    if record.version != 1
        || record.source_scope_id != scope
        || record.args.operation_id != operation
    {
        return Err(internal());
    }
    if record.candidate_operation_id != derived_operation(operation) {
        return Err(internal());
    }
    record.candidate_plan_args.operation_id = Some(record.candidate_operation_id);
    Ok(record)
}

fn save(tx: &Transaction<'_>, record: &OrganizationRecord) -> KbResult<()> {
    let count = tx
        .execute(
            "UPDATE main.kb_ops SET result_json=?3 WHERE operation_id=?1 AND scope_id=?2 AND kind=?4",
            params![
                record.args.operation_id.to_string(),
                record.source_scope_id.to_string(),
                serde_json::to_string(record).map_err(storage_error)?,
                ORGANIZATION_KIND
            ],
        )
        .map_err(storage_error)?;
    if count != 1 {
        return Err(internal());
    }
    Ok(())
}

/// Recover a saved candidate by its separate operation, including a crash after
/// plan commit but before the final organization metadata update. Never resend.
fn reconcile(conn: &Connection, record: &mut OrganizationRecord) -> KbResult<()> {
    let id = record
        .candidate_plan_args
        .operation_id
        .ok_or_else(internal)?;
    let row: Option<(String, String, String)> = conn
        .query_row(
            "SELECT kind,digest,result_json FROM kb_ops WHERE operation_id=?1 AND scope_id=?2",
            params![id.to_string(), record.source_scope_id.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .map_err(storage_error)?;
    if let Some((kind, digest, result)) = row {
        let expected =
            crate::kb::organization_plan_operation(&record.candidate_plan_args, &record.args)?;
        if kind != expected.kind || digest != expected.digest {
            return Err(internal());
        }
        let value: Value = serde_json::from_str(&result).map_err(storage_error)?;
        let job: Uuid =
            serde_json::from_value(value["job"]["id"].clone()).map_err(storage_error)?;
        if record.response_asset.is_none() || record.request_asset.is_none() {
            return Err(internal());
        }
        record.state = "completed".into();
        record.candidate_job_id = Some(job);
        record.failure_code = None;
    } else if record.state == "completed" {
        return Err(internal());
    }
    Ok(())
}

fn capture(
    tx: &Transaction<'_>,
    workspace: Uuid,
    job: &MergeJobRow,
    args: &OrganizationArgs,
    limits: &KbLimits,
) -> KbResult<(Value, crate::kb::MergeCandidatePlanArgs)> {
    if job.status != "planned"
        || job.cancel_requested != 0
        || job.revision != args.expected_revision
        || job.plan_digest != args.plan_digest
    {
        return Err(failure(
            "kb_organization_parent_stale",
            "open the unchanged pending candidate plan before organizing",
        ));
    }
    let plan = merge_candidate_review::checked_plan(tx, workspace, job, limits)?;
    if merge_snapshot_busy(&plan.source.busy) {
        return Err(merge_source_busy_error(&plan.source.busy));
    }
    if !plan.conflicts.is_empty() {
        return Err(failure(
            "kb_organization_parent_conflict",
            "resolve the saved candidate conflicts before organizing",
        ));
    }
    if scope_archived_tx(tx, &job.target_scope_id.to_string())? {
        return Err(failure(
            "kb_organization_target_archived",
            "global knowledge base is archived",
        ));
    }
    let (source, _) = merge_candidate_plan::saved_source(tx, workspace, job, limits)?;
    let mut targets = Vec::new();
    for target in plan
        .units
        .iter()
        .filter(|unit| unit.kind == "item")
        .map(|unit| unit.target_id)
        .collect::<BTreeSet<_>>()
    {
        let (review, fields) =
            merge_candidate_review::target_review(tx, workspace, job, &plan, target)?;
        targets.push(json!({"target_item_id":target,"primary_source_item_id":review["primary_source_item_id"],
            "source_item_ids":review["source_item_ids"],"fields":fields}));
    }
    let input = json!({"version":1,"parent_job_id":job.id,"parent_plan_digest":job.plan_digest,
        "source_workspace_id":workspace,"source_scope_id":job.source_scope_id,"target_scope_id":job.target_scope_id,
        "source_policy":plan.source.selection["source_policy"],"origins":source.review["origins"],
        "original_sources":source.original_fields,"targets":targets});
    if serde_json::to_vec(&input).map_err(storage_error)?.len() > 2 * 1024 * 1024 {
        return Err(merge_candidates::snapshot_limit());
    }
    let (mut plan_args, _) = merge_candidate_plan::saved_args(workspace, job)?;
    plan_args.source_workspace_id = args.source_workspace_id;
    let preview = merge_candidates::preview(
        tx,
        workspace,
        job.source_scope_id,
        &crate::kb::MergeCandidatePreviewArgs {
            source_workspace_id: args.source_workspace_id,
            allow_archived_source: plan_args.allow_archived_source,
            expected_source_scope_id: job.source_scope_id,
            candidates: plan_args.candidates.clone(),
        },
    )?;
    plan_args.expected_preview_digest = preview["preview_digest"]
        .as_str()
        .ok_or_else(internal)?
        .to_owned();
    plan_args.operation_id = Some(derived_operation(args.operation_id));
    Ok((input, plan_args))
}

impl Storage {
    pub(crate) fn kb_organization_list(
        &mut self,
        args: &OrganizationListArgs,
        generation: Uuid,
        running: &BTreeSet<Uuid>,
    ) -> KbResult<Value> {
        self.check_healthy()?;
        args.validate()?;
        let (workspace, scope) = self.kb_resolve_merge_source(MergeSourceOptions {
            scope: KbScope::Workspace,
            source_workspace_id: args.source_workspace_id,
            allow_archived_source: true,
        })?;
        self.kb_write_immediate(|tx| {
            let total: u64 = tx.query_row("SELECT COUNT(*) FROM kb_ops WHERE scope_id=?1 AND kind=?2",
                params![scope.to_string(), ORGANIZATION_KIND], |row| row.get(0)).map_err(storage_error)?;
            let ids: Vec<String> = {
                let mut statement = tx.prepare("SELECT operation_id FROM kb_ops WHERE scope_id=?1 AND kind=?2 AND operation_id>?3 ORDER BY operation_id LIMIT ?4").map_err(storage_error)?;
                statement.query_map(params![scope.to_string(), ORGANIZATION_KIND, args.after.map(|id| id.to_string()).unwrap_or_default(), args.limit + 1], |row| row.get(0))
                    .map_err(storage_error)?.collect::<Result<_,_>>().map_err(storage_error)?
            };
            let mut operations = Vec::new();
            // Only one private record (which can contain large source text) is
            // decoded at a time; the page contains bounded metadata only.
            for id in ids.iter().take(args.limit as usize) {
                let id = Uuid::parse_str(id).map_err(storage_error)?;
                let mut record = load(tx, scope, id)?;
                if record.source_workspace_id != workspace { return Err(internal()); }
                let previous = record.state.clone();
                reconcile(tx, &mut record)?;
                if record.generation == generation && pending(&record) && !running.contains(&id) {
                    record.state = "interrupted".into();
                    record.failure_code = Some("kb_organization_interrupted".into());
                    record.updated_at = now_timestamp();
                }
                if previous != record.state { save(tx, &record)?; }
                operations.push(record.public(generation));
            }
            let next = (ids.len() > args.limit as usize).then(|| ids[args.limit as usize - 1].clone());
            Ok(json!({"version":1,"source_workspace_id":workspace,"source_scope_id":scope,"read_only":true,
                "after":args.after,"limit":args.limit,"total":total,"next_after":next,"operations":operations}))
        })
    }
    fn organization_scope(&self, reference: &OrganizationRef) -> KbResult<(Uuid, Uuid)> {
        self.kb_resolve_merge_source(MergeSourceOptions {
            scope: KbScope::Workspace,
            source_workspace_id: reference.source_workspace_id,
            allow_archived_source: true,
        })
    }
    pub(crate) fn kb_organization_get(
        &mut self,
        reference: &OrganizationRef,
    ) -> KbResult<OrganizationRecord> {
        self.check_healthy()?;
        let (_, scope) = self.organization_scope(reference)?;
        self.kb_write_immediate(|tx| {
            let mut record = load(tx, scope, reference.operation_id)?;
            let previous = record.state.clone();
            reconcile(tx, &mut record)?;
            if record.state != previous {
                save(tx, &record)?;
            }
            Ok(record)
        })
    }
    pub(crate) fn kb_organization_prepare(
        &mut self,
        args: &OrganizationArgs,
        generation: Uuid,
        operation: &KbOperation,
        limits: &KbLimits,
    ) -> KbResult<(OrganizationRecord, Option<Value>)> {
        self.check_healthy()?;
        args.validate()?;
        let (workspace, scope) = self.organization_scope(&args.reference())?;
        let gate = (workspace == self.workspace_id).then(|| self.workspace_gate());
        let metadata = self.session_metadata(args.session_id)?;
        let controls = self.controls(args.session_id)?;
        if metadata.lifecycle != crate::journal::SessionLifecycle::Active
            || controls.user_stopped
            || controls.needs_review
            || controls.budget_exhausted
            || !self.workspace_gate().is_active()
        {
            return Err(failure(
                "kb_organization_session_unavailable",
                "organization requires an active, unstopped accounting session",
            ));
        }
        let tx = quota::begin(&mut self.db)?;
        if operation_check(&tx, KbScope::Workspace, &scope.to_string(), Some(operation))?.is_some()
        {
            let mut record = load(&tx, scope, args.operation_id)?;
            reconcile(&tx, &mut record)?;
            save(&tx, &record)?;
            tx.commit()?;
            return Ok((record, None));
        }
        let _maintenance = merge_begin_source_maintenance(gate.as_ref(), &tx, workspace)?;
        if merge_other_job_busy(&tx, &scope.to_string(), Some(args.job_id))? {
            return Err(merge_history_busy());
        }
        let total: i64 = tx
            .query_row(
                "SELECT COUNT(*) FROM kb_ops WHERE scope_id=?1 AND kind=?2",
                params![scope.to_string(), ORGANIZATION_KIND],
                |r| r.get(0),
            )
            .map_err(storage_error)?;
        if total >= 128 {
            return Err(failure(
                "kb_organization_quota",
                "organization request history quota is full",
            ));
        }
        let busy:i64=tx.query_row("SELECT COUNT(*) FROM kb_ops WHERE scope_id=?1 AND kind=?2 AND json_extract(result_json,'$.generation')=?3 AND json_extract(result_json,'$.state') IN ('prepared','requesting','ready')",
            params![scope.to_string(),ORGANIZATION_KIND,generation.to_string()],|r|r.get(0)).map_err(storage_error)?;
        if busy != 0 {
            return Err(failure(
                "kb_organization_busy",
                "this source already has an unfinished organization request",
            ));
        }
        let job = merge_job(&tx, &scope.to_string(), args.job_id)?;
        let (input, candidate_plan_args) = capture(&tx, workspace, &job, args, limits)?;
        let now = now_timestamp();
        let record = OrganizationRecord {
            version: 1,
            args: args.clone(),
            source_workspace_id: workspace,
            source_scope_id: scope,
            generation,
            state: "prepared".into(),
            created_at: now.clone(),
            updated_at: now,
            input_digest: canonical_digest(&input)?,
            request_asset: None,
            response_asset: None,
            candidate_plan_args,
            candidate_operation_id: derived_operation(args.operation_id),
            candidate_job_id: None,
            failure_code: None,
        };
        record_operation(&tx, Some(operation), &scope.to_string(), &json!(record))?;
        tx.commit()?;
        Ok((record, Some(input)))
    }
    pub(crate) fn kb_organization_request(
        &mut self,
        reference: &OrganizationRef,
        generation: Uuid,
        asset: AssetRef,
    ) -> KbResult<()> {
        let (_, scope) = self.organization_scope(reference)?;
        self.kb_write_immediate(|tx| {
            let mut record = load(tx, scope, reference.operation_id)?;
            if record.generation != generation || record.state != "prepared" {
                return Err(failure(
                    "kb_organization_cancelled",
                    "organization is no longer ready to send",
                ));
            }
            record.state = "requesting".into();
            record.request_asset = Some(asset.clone());
            record.updated_at = now_timestamp();
            save(tx, &record)
        })
    }
    pub(crate) fn kb_organization_response(
        &mut self,
        reference: &OrganizationRef,
        generation: Uuid,
        asset: AssetRef,
    ) -> KbResult<()> {
        let (_, scope) = self.organization_scope(reference)?;
        self.kb_write_immediate(|tx| {
            let mut record = load(tx, scope, reference.operation_id)?;
            if record.generation != generation
                || record.request_asset.is_none()
                || record.response_asset.is_some()
            {
                return Err(internal());
            }
            // Preserve received output even when a concurrent stop prevents saving a plan.
            record.response_asset = Some(asset.clone());
            record.updated_at = now_timestamp();
            save(tx, &record)
        })
    }
    pub(crate) fn kb_organization_cancel(
        &mut self,
        reference: &OrganizationRef,
    ) -> KbResult<OrganizationRecord> {
        let (_, scope) = self.organization_scope(reference)?;
        self.kb_write_immediate(|tx| {
            let mut record = load(tx, scope, reference.operation_id)?;
            reconcile(tx, &mut record)?;
            if pending(&record) {
                record.state = "cancelled".into();
                record.updated_at = now_timestamp();
            }
            save(tx, &record)?;
            Ok(record)
        })
    }
    pub(crate) fn kb_organization_failure(
        &mut self,
        reference: &OrganizationRef,
        generation: Uuid,
        code: &str,
    ) -> KbResult<()> {
        let (_, scope) = self.organization_scope(reference)?;
        self.kb_write_immediate(|tx| {
            let mut record = load(tx, scope, reference.operation_id)?;
            reconcile(tx, &mut record)?;
            if record.generation == generation && pending(&record) {
                record.state = if code == "kb_organization_cancelled" {
                    "cancelled"
                } else if code == "kb_organization_interrupted" {
                    "interrupted"
                } else {
                    "failed"
                }
                .into();
                record.failure_code = Some(code.chars().take(100).collect());
                record.updated_at = now_timestamp();
            }
            save(tx, &record)?;
            Ok(())
        })
    }
    pub(crate) fn kb_organization_finish(
        &mut self,
        reference: &OrganizationRef,
        generation: Uuid,
        edits: Vec<crate::kb::MergeCandidateContentEdit>,
        response: AssetRef,
        actor: &str,
        limits: &KbLimits,
    ) -> KbResult<OrganizationRecord> {
        let (workspace, scope) = self.organization_scope(reference)?;
        let gate = (workspace == self.workspace_id).then(|| self.workspace_gate());
        let mut record = load(&self.db, scope, reference.operation_id)?;
        reconcile(&self.db, &mut record)?;
        if record.state == "completed" {
            return Ok(record);
        }
        if record.generation != generation || record.state != "requesting" {
            return Err(failure(
                "kb_organization_cancelled",
                "organization was cancelled or interrupted",
            ));
        }
        let controls = self.controls(record.args.session_id)?;
        if self.session_metadata(record.args.session_id)?.lifecycle
            != crate::journal::SessionLifecycle::Active
            || controls.user_stopped
            || controls.needs_review
            || controls.budget_exhausted
            || !self.workspace_gate().is_active()
        {
            return Err(failure(
                "kb_organization_session_unavailable",
                "session controls changed before candidate save",
            ));
        }
        let tx = quota::begin(&mut self.db)?;
        let _maintenance = merge_begin_source_maintenance(gate.as_ref(), &tx, workspace)?;
        let job = merge_job(&tx, &scope.to_string(), record.args.job_id)?;
        let (input, mut args) = capture(&tx, workspace, &job, &record.args, limits)?;
        if canonical_digest(&input)? != record.input_digest {
            return Err(failure(
                "kb_organization_input_stale",
                "source or target changed during organization; create a new request",
            ));
        }
        args.content_edits = Some(edits);
        args.validate()?;
        record.candidate_plan_args = args;
        record.response_asset = Some(response);
        record.state = "ready".into();
        record.updated_at = now_timestamp();
        save(&tx, &record)?;
        tx.commit()?;
        drop(_maintenance);
        let args = &record.candidate_plan_args;
        let update = args.organization_update()?;
        let operation = crate::kb::organization_plan_operation(args, &record.args)?;
        // Storage remains exclusively owned across the two short transactions.
        // The deterministic operation permits read-only crash reconciliation.
        let plan =
            self.kb_merge_organization_plan(args, &record.args, update, actor, limits, &operation)?;
        record.state = "completed".into();
        record.candidate_job_id =
            Some(serde_json::from_value(plan["job"]["id"].clone()).map_err(storage_error)?);
        record.updated_at = now_timestamp();
        self.kb_write_immediate(|tx| save(tx, &record))?;
        Ok(record)
    }
}
