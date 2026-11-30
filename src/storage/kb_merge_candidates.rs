//! Read-only candidate inventory and snapshots, independent of active merge jobs.
use super::*;
use crate::kb::{
    MergeCandidateKind, MergeCandidateListArgs, MergeCandidatePreviewArgs, MergeCandidateRef,
    normalize_candidate_refs,
};

const SNAPSHOT_LIMIT: usize = 1024 * 1024;

pub(super) fn source_policy(
    conn: &Connection,
    workspace: Uuid,
    scope: Uuid,
    allow_archived: bool,
) -> KbResult<Value> {
    let (revision,lifecycle,archived):(u64,String,bool)=conn.query_row(
        "SELECT w.revision,w.lifecycle,k.archived FROM workspaces w JOIN kb_scopes k ON k.workspace_id=w.id
         WHERE w.id=?1 AND k.scope_id=?2 AND k.kind='workspace'",params![workspace.to_string(),scope.to_string()],
        |r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).map_err(storage_error)?;
    if !matches!(lifecycle.as_str(), "active" | "archived")
        || revision == 0
        || revision > i64::MAX as u64
    {
        return Err(conflict(
            KbScope::Workspace,
            "source_policy",
            "kb_merge_source_policy_invalid",
            "source state is invalid",
        ));
    }
    if !allow_archived && (archived || lifecycle == "archived") {
        return Err(conflict(
            KbScope::Workspace,
            "source_policy",
            "kb_scope_archived",
            "explicit archived-source selection is required",
        ));
    }
    Ok(
        json!({"version":2,"workspace_id":workspace,"scope_id":scope,"workspace_revision":revision,
        "workspace_lifecycle":lifecycle,"kb_archived":archived,"allow_archived_source":allow_archived}),
    )
}

fn stale(entry: &MergeCandidateRef) -> RpcError {
    let mut error = conflict(
        KbScope::Workspace,
        "candidates",
        "kb_merge_candidate_stale",
        "candidate status, revision or digest changed; select it again",
    );
    if let Some(data) = error.data.as_mut() {
        data["kind"] = json!(entry.kind);
        data["id"] = json!(entry.id);
    }
    error
}

pub(super) fn check_response(value: &Value) -> KbResult<()> {
    if serde_json::to_vec(value).map_err(storage_error)?.len() > 512 * 1024 {
        return Err(capacity(
            KbScope::Workspace,
            "candidates",
            "kb_merge_candidate_response_limit",
            "candidate response exceeds 512 KiB; select fewer candidates",
        ));
    }
    Ok(())
}

pub(super) fn field_summaries(value: &Value) -> KbResult<Value> {
    let fields = value.as_object().ok_or_else(internal)?;
    fields
        .iter()
        .map(|(name, value)| {
            let encoded;
            let text = if let Some(text) = value.as_str() {
                text
            } else {
                encoded = serde_json::to_string(value).map_err(storage_error)?;
                &encoded
            };
            Ok((name.clone(), merge_mapping::field_summary(text)))
        })
        .collect::<KbResult<serde_json::Map<_, _>>>()
        .map(Value::Object)
}

pub(super) fn snapshot_limit() -> RpcError {
    capacity(
        KbScope::Workspace,
        "candidates",
        "kb_merge_candidate_snapshot_limit",
        "candidate snapshot exceeds 1 MiB; select fewer candidates",
    )
}

pub(super) fn check_draft_collections(conn: &Connection, scope: &str, item: Uuid) -> KbResult<()> {
    // A cheap lower bound caps allocation before materializing complete rows.
    // The final canonical payload is measured again, including JSON escaping.
    let bytes:u64=conn.query_row(
        "SELECT COALESCE((SELECT SUM(64+length(CAST(locator AS BLOB))+length(CAST(excerpt AS BLOB)))
            FROM kb_evidence WHERE scope_id=?1 AND item_id=?2),0)
         + COALESCE((SELECT SUM(64+length(CAST(process_note AS BLOB))+length(CAST(structure_note AS BLOB)))
            FROM kb_relations WHERE scope_id=?1 AND (from_item_id=?2 OR to_item_id=?2)),0)
         + 36*(SELECT COUNT(*) FROM kb_relation_evidence e JOIN kb_relations r ON r.id=e.relation_id
            WHERE r.scope_id=?1 AND (r.from_item_id=?2 OR r.to_item_id=?2))",
        params![scope,item.to_string()],|r|r.get(0)).map_err(storage_error)?;
    if bytes > SNAPSHOT_LIMIT as u64 {
        return Err(snapshot_limit());
    }
    Ok(())
}

pub(super) fn complete_relations(
    conn: &Connection,
    scope: &str,
    item: Uuid,
) -> KbResult<Vec<KbRelation>> {
    // The ordinary detail/graph helper has a 200-edge display limit. A source
    // fingerprint must include every incident relation, or reject its budget.
    let mut q = conn
        .prepare(
            "SELECT id,from_item_id,to_item_id,relation_type,direction,process_note,
        structure_note,confidence,created_at,updated_at FROM kb_relations
        WHERE scope_id=?1 AND (from_item_id=?2 OR to_item_id=?2) ORDER BY created_at,id",
        )
        .map_err(storage_error)?;
    let mut rows = q
        .query_map(params![scope, item.to_string()], relation_row)
        .map_err(storage_error)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(storage_error)?;
    for relation in &mut rows {
        relation.evidence_ids = relation_evidence(conn, relation.id)?;
    }
    Ok(rows)
}

pub(super) fn item_snapshot(
    conn: &Connection,
    scope: &str,
    entry: &MergeCandidateRef,
) -> KbResult<(Value, Value)> {
    let status = entry.kind.item_status().ok_or_else(|| stale(entry))?;
    let row = get_item_row(conn, scope, entry.id)?
        .filter(|row| row.status == status && row.revision as u64 == entry.expected_revision)
        .ok_or_else(|| stale(entry))?;
    let categories = merge_category_map(conn, scope)?;
    let category_path = merge_category_path(&categories, row.category_id, &mut HashMap::new())?;
    check_draft_collections(conn, scope, row.id)?;
    let fields = json!({"title":row.title,"body":row.body,"process":row.process,"structure":row.structure,
        "relation_summary":row.relation_summary,"confidence":row.confidence,"status":status,
        "category_path":category_path,"tags":load_tags(conn,&row.id.to_string()).map_err(storage_error)?,
        "related_labels":load_labels(conn,&row.id.to_string()).map_err(storage_error)?,
        "evidence":evidence_for_item(conn,scope,row.id)?,"relations":complete_relations(conn,scope,row.id)?});
    let snapshot =
        json!({"kind":entry.kind,"id":entry.id,"revision":entry.expected_revision,"fields":fields});
    let preview = json!({"kind":entry.kind,"id":entry.id,"revision":entry.expected_revision,"status":status,
        "representation":if entry.kind==MergeCandidateKind::Active{"active_snapshot"}else{"draft_snapshot"},"candidate_digest":null,"base":null,"reason":null,
        "fields":field_summaries(&fields)?,"review_issues":[],"requires_review":true});
    Ok((snapshot, preview))
}

pub(super) fn proposal_snapshot(
    conn: &Connection,
    scope: &str,
    entry: &MergeCandidateRef,
) -> KbResult<(Value, Value)> {
    let candidate_bytes: Option<u64> = conn
        .query_row(
            "SELECT length(CAST(candidate_json AS BLOB)) FROM kb_change_proposals WHERE scope_id=?1 AND id=?2",
            params![scope, entry.id.to_string()],
            |r| r.get(0),
        )
        .optional()
        .map_err(storage_error)?;
    let Some(candidate_bytes) = candidate_bytes else {
        return Err(stale(entry));
    };
    if candidate_bytes > SNAPSHOT_LIMIT as u64 {
        return Err(snapshot_limit());
    }
    let proposal = get_proposal_row(conn, scope, entry.id, KbScope::Workspace)?;
    if proposal.archived
        || proposal.status != KbProposalStatus::PendingReview
        || proposal.revision != entry.expected_revision
        || entry.expected_candidate_digest.as_deref() != Some(&proposal.candidate_digest)
    {
        return Err(stale(entry));
    }
    let candidate = serde_json::to_value(&proposal.candidate).map_err(storage_error)?;
    if canonical_digest(&candidate)? != proposal.candidate_digest {
        return Err(stale(entry));
    }
    let target = get_item_row(conn, scope, proposal.target_item_id)?;
    let current_revision = target.as_ref().map(|row| row.revision as u64);
    let consistent = proposal.base_revision == current_revision;
    let base = json!({"item_id":proposal.target_item_id,"expected_revision":proposal.base_revision,
        "current_revision":current_revision,"status":target.as_ref().map(|row|row.status.as_str()),"consistent":consistent});
    let issues = if consistent {
        vec![]
    } else {
        vec!["kb_proposal_base_mismatch"]
    };
    let snapshot = json!({"kind":"proposal","id":entry.id,"revision":entry.expected_revision,"candidate":candidate,
        "candidate_digest":proposal.candidate_digest,"base":base,"reason":proposal.reason});
    let preview = json!({"kind":"proposal","id":entry.id,"revision":entry.expected_revision,"status":"pending_review",
        "representation":"proposal_patch","candidate_digest":proposal.candidate_digest,"base":base,
        "reason":merge_mapping::field_summary(&proposal.reason),"fields":field_summaries(&candidate)?,
        "review_issues":issues,"requires_review":true});
    Ok((snapshot, preview))
}

impl Storage {
    /// Caller retains the foreign-source read Grant, if needed, through commit.
    pub(crate) fn kb_merge_candidate_list(&self, args: &MergeCandidateListArgs) -> KbResult<Value> {
        self.check_healthy()?;
        if !(1..=20).contains(&args.limit) || args.offset > 1_000_000 {
            return Err(RpcError::invalid_params(
                "candidate list limit must be 1..20 and offset at most 1000000",
            ));
        }
        let (workspace, scope) = self.kb_resolve_merge_source(MergeSourceOptions {
            scope: KbScope::Workspace,
            source_workspace_id: args.source_workspace_id,
            allow_archived_source: args.allow_archived_source,
        })?;
        let tx = self.db.unchecked_transaction().map_err(storage_error)?;
        let policy = source_policy(&tx, workspace, scope, args.allow_archived_source)?;
        let scope_key = scope.to_string();
        let (count_sql,select_sql)=match args.kind {
            MergeCandidateKind::Draft=>("SELECT COUNT(*) FROM kb_items WHERE scope_id=?1 AND status='draft' AND archived=0",
                "SELECT id,revision,title,NULL,NULL,NULL FROM kb_items WHERE scope_id=?1 AND status='draft' AND archived=0 ORDER BY id LIMIT ?2 OFFSET ?3"),
            MergeCandidateKind::Active=>("SELECT COUNT(*) FROM kb_items WHERE scope_id=?1 AND status='active' AND archived=0",
                "SELECT id,revision,title,NULL,NULL,NULL FROM kb_items WHERE scope_id=?1 AND status='active' AND archived=0 ORDER BY id LIMIT ?2 OFFSET ?3"),
            MergeCandidateKind::Proposal=>("SELECT COUNT(*) FROM kb_change_proposals WHERE scope_id=?1 AND status='pending_review' AND archived=0",
                "SELECT p.id,p.revision,COALESCE(json_extract(p.candidate_json,'$.title'),i.title,''),p.target_item_id,p.base_revision,p.candidate_digest
                 FROM kb_change_proposals p LEFT JOIN kb_items i ON i.scope_id=p.scope_id AND i.id=p.target_item_id
                 WHERE p.scope_id=?1 AND p.status='pending_review' AND p.archived=0 ORDER BY p.id LIMIT ?2 OFFSET ?3"),
        };
        let total: u64 = tx
            .query_row(count_sql, [&scope_key], |r| r.get(0))
            .map_err(storage_error)?;
        let candidates = {
            let mut q = tx.prepare(select_sql).map_err(storage_error)?;
            q.query_map(params![scope_key,args.limit,args.offset],|r| {
                let id=uuid_column(r,0)?;let revision:u64=r.get(1)?;let title:String=r.get(2)?;
                let target:Option<String>=r.get(3)?;let base:Option<u64>=r.get(4)?;let digest:Option<String>=r.get(5)?;
                Ok(json!({"kind":args.kind,"id":id,"revision":revision,"title":merge_mapping::field_summary(&title),
                    "status":args.kind.item_status().unwrap_or("pending_review"),
                    "target_item_id":target,"base_revision":base,"candidate_digest":digest}))
            }).map_err(storage_error)?.collect::<rusqlite::Result<Vec<_>>>().map_err(storage_error)?
        };
        let next = args.offset + candidates.len() as u64;
        let value = json!({"version":1,"source_workspace_id":workspace,"source_scope_id":scope,"source_policy":policy,
            "kind":args.kind,"offset":args.offset,"limit":args.limit,"total":total,"next_offset":if next<total{Some(next)}else{None},
            "candidates":candidates,"read_only":true});
        check_response(&value)?;
        tx.commit().map_err(storage_error)?;
        Ok(value)
    }

    pub(crate) fn kb_merge_candidate_preview(
        &self,
        args: &MergeCandidatePreviewArgs,
    ) -> KbResult<Value> {
        self.check_healthy()?;
        normalize_candidate_refs(args.candidates.clone())?;
        let (workspace, scope) = self.kb_resolve_merge_source(MergeSourceOptions {
            scope: KbScope::Workspace,
            source_workspace_id: args.source_workspace_id,
            allow_archived_source: args.allow_archived_source,
        })?;
        if args.expected_source_scope_id.is_nil() || args.expected_source_scope_id != scope {
            return Err(conflict(
                KbScope::Workspace,
                "expected_source_scope_id",
                "kb_merge_candidate_source_mismatch",
                "selected source identity changed",
            ));
        }
        let tx = self.db.unchecked_transaction().map_err(storage_error)?;
        let value = preview(&tx, workspace, scope, args)?;
        tx.commit().map_err(storage_error)?;
        Ok(value)
    }
}

impl Storage {
    /// Each page rechecks the whole selected source, its policy and the field.
    /// The caller holds the same foreign-source Grant through the read commit.
    pub(crate) fn kb_merge_candidate_content(
        &self,
        args: &crate::kb::MergeCandidateContentArgs,
    ) -> KbResult<Value> {
        self.check_healthy()?;
        args.validate()?;
        let (workspace, scope) = self.kb_resolve_merge_source(MergeSourceOptions {
            scope: KbScope::Workspace,
            source_workspace_id: args.source_workspace_id,
            allow_archived_source: args.allow_archived_source,
        })?;
        if args.expected_source_scope_id != scope {
            return Err(conflict(
                KbScope::Workspace,
                "expected_source_scope_id",
                "kb_merge_candidate_source_mismatch",
                "selected source identity changed",
            ));
        }
        let tx = self.db.unchecked_transaction().map_err(storage_error)?;
        let policy = source_policy(&tx, workspace, scope, args.allow_archived_source)?;
        if policy != args.expected_source_policy {
            return Err(conflict(
                KbScope::Workspace,
                "expected_source_policy",
                "kb_merge_candidate_policy_stale",
                "source policy changed; read a new candidate preview",
            ));
        }
        let scope_key = scope.to_string();
        let (snapshot, _) = match args.candidate.kind {
            MergeCandidateKind::Draft | MergeCandidateKind::Active => {
                item_snapshot(&tx, &scope_key, &args.candidate)?
            }
            MergeCandidateKind::Proposal => proposal_snapshot(&tx, &scope_key, &args.candidate)?,
        };
        if serde_json::to_vec(&snapshot).map_err(storage_error)?.len() > SNAPSHOT_LIMIT {
            return Err(snapshot_limit());
        }
        let source_digest = canonical_digest(&snapshot)?;
        if source_digest != args.expected_source_digest {
            return Err(conflict(
                KbScope::Workspace,
                "expected_source_digest",
                "kb_merge_candidate_content_stale",
                "source content changed; read a new candidate preview",
            ));
        }
        let value =
            if args.field == "reason" && args.candidate.kind == MergeCandidateKind::Proposal {
                snapshot.get("reason")
            } else {
                let key = if args.candidate.kind.item_status().is_some() {
                    "fields"
                } else {
                    "candidate"
                };
                snapshot[key].get(&args.field)
            }
            .ok_or_else(|| {
                invalid(
                    KbScope::Workspace,
                    "field",
                    "kb_merge_candidate_field_missing",
                    "the selected source does not explicitly contain this field",
                )
            })?;
        let format = if value.is_string() { "text" } else { "json" };
        let text = value
            .as_str()
            .map(str::to_owned)
            .map(Ok)
            .unwrap_or_else(|| serde_json::to_string(value).map_err(storage_error))?;
        let summary = merge_mapping::field_summary(&text);
        if args.fingerprint.bytes != text.len() as u64
            || summary["sha256"] != args.fingerprint.sha256
        {
            return Err(conflict(
                KbScope::Workspace,
                "fingerprint",
                "kb_merge_candidate_content_stale",
                "candidate field fingerprint changed",
            ));
        }
        if args.offset > text.len() as u64 || !text.is_char_boundary(args.offset as usize) {
            return Err(invalid(
                KbScope::Workspace,
                "offset",
                "kb_merge_candidate_content_offset_invalid",
                "fragment offset must be a UTF-8 boundary within the field",
            ));
        }
        let offset = args.offset as usize;
        let mut end = offset.saturating_add(args.limit as usize).min(text.len());
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        let value = json!({"version":1,"source_workspace_id":workspace,"source_scope_id":scope,"source_policy":policy,
            "candidate":args.candidate,"source_digest":source_digest,"field":args.field,"format":format,
            "fingerprint":args.fingerprint,"offset":offset,"limit":args.limit,"next_offset":end,"eof":end==text.len(),
            "text":&text[offset..end],"read_only":true,"requires_review":true});
        check_response(&value)?;
        tx.commit().map_err(storage_error)?;
        Ok(value)
    }
}

pub(super) fn preview(
    conn: &Connection,
    workspace: Uuid,
    scope: Uuid,
    args: &MergeCandidatePreviewArgs,
) -> KbResult<Value> {
    let refs = normalize_candidate_refs(args.candidates.clone())?;
    let policy = source_policy(conn, workspace, scope, args.allow_archived_source)?;
    let scope_key = scope.to_string();
    let mut candidates = Vec::new();
    let mut snapshot_bytes = 0usize;
    for entry in &refs {
        let (snapshot, mut preview) = match entry.kind {
            MergeCandidateKind::Draft | MergeCandidateKind::Active => {
                item_snapshot(conn, &scope_key, entry)?
            }
            MergeCandidateKind::Proposal => proposal_snapshot(conn, &scope_key, entry)?,
        };
        snapshot_bytes = snapshot_bytes
            .saturating_add(serde_json::to_vec(&snapshot).map_err(storage_error)?.len());
        if snapshot_bytes > SNAPSHOT_LIMIT {
            return Err(snapshot_limit());
        }
        preview["source_digest"] = json!(canonical_digest(&snapshot)?);
        candidates.push(preview);
    }
    let (active,draft,all):(u64,u64,u64)=conn.query_row(
            "SELECT COUNT(CASE WHEN status='active' THEN 1 END),COUNT(CASE WHEN status='draft' THEN 1 END),COUNT(*) FROM kb_items WHERE scope_id=?1",
            [&scope_key],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).map_err(storage_error)?;
    let (pending,proposals):(u64,u64)=conn.query_row(
            "SELECT COUNT(CASE WHEN status='pending_review' THEN 1 END),COUNT(*) FROM kb_change_proposals WHERE scope_id=?1",
            [&scope_key],|r|Ok((r.get(0)?,r.get(1)?))).map_err(storage_error)?;
    let selected_drafts = refs
        .iter()
        .filter(|r| r.kind == MergeCandidateKind::Draft)
        .count() as u64;
    let selected_active = refs
        .iter()
        .filter(|r| r.kind == MergeCandidateKind::Active)
        .count() as u64;
    let selected_proposals = refs.len() as u64 - selected_drafts - selected_active;
    let mut value = json!({"version":1,"source_workspace_id":workspace,"source_scope_id":scope,"source_policy":policy,
            "selection":refs,"candidates":candidates,"snapshot_bytes":snapshot_bytes,"read_only":true,"requires_review":true,
            "excluded":{"active_items":active-selected_active,"draft_items":draft-selected_drafts,"pending_proposals":pending-selected_proposals,
                "other_items":all-active-draft,"reviewed_proposals":proposals-pending}});
    value["preview_digest"] = json!(canonical_digest(
        &json!({"contract":"kb.merge.candidates.v1","preview":value})
    )?);
    check_response(&value)?;
    Ok(value)
}
