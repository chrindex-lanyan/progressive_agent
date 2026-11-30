//! Parameter preparation shared by workspace and explicitly granted global proposals.
use super::*;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NewCandidate {
    title: String,
    body: String,
    process: String,
    structure: String,
    relation_summary: String,
    #[serde(default)]
    confidence: Option<f64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NewProposalArgs {
    category_id: Uuid,
    candidate: NewCandidate,
    reason: String,
}

pub(super) struct Prepared {
    target: Option<Uuid>,
    base: Option<u64>,
    candidate: Value,
    candidate_digest: String,
    reason: String,
    operation: KbOperation,
    collections: Option<ModelCollectionPatch>,
}

pub(super) fn existing(
    scope: KbScope,
    session: Uuid,
    operation_id: Uuid,
    params: Value,
) -> Result<Prepared, RpcError> {
    reject_model_overrides(&params)?;
    let args: ModelProposalCreateArgs = parse(params)?;
    if args.target_item_id.is_nil() {
        return Err(invalid(
            scope,
            "target_item_id",
            "kb_item_id_invalid",
            "target item id must be a non-nil UUID",
        ));
    }
    let candidate = model_proposal_candidate(scope, args.candidate)?;
    let value = serde_json::to_value(&candidate).map_err(|_| internal())?;
    let reason = normalize_proposal_reason(&args.reason, scope)?;
    // Preserve the existing workspace operation kind and digest byte semantics.
    let mut operation = model_proposal_operation(
        operation_id,
        args.target_item_id,
        args.base_revision,
        &candidate,
        &reason,
    )?;
    if scope == KbScope::Global {
        operation = KbOperation {
            id: operation_id,
            kind: "kb.global.proposal.create",
            digest: canonical_digest(
                &json!({"method":"kb.global.proposal.create","scope":"global","subject":model_subject(session),
                "args":{"target_item_id":args.target_item_id,"base_revision":args.base_revision,"candidate":candidate,"reason":reason}}),
            )?,
        };
    }
    Ok(Prepared {
        target: Some(args.target_item_id),
        base: Some(args.base_revision),
        candidate_digest: canonical_digest(&value)?,
        candidate: value,
        reason,
        operation,
        collections: None,
    })
}

/// Main requests can describe explicit collection changes; members retain existing().
pub(super) fn existing_main(
    scope: KbScope,
    session: Uuid,
    operation_id: Uuid,
    mut params: Value,
    limits: &KbLimits,
) -> Result<Prepared, RpcError> {
    let has_patch = params
        .get("candidate")
        .and_then(Value::as_object)
        .is_some_and(|object| object.contains_key("collection_patch"));
    if !has_patch {
        return existing(scope, session, operation_id, params);
    }
    reject_model_overrides(&params)?;
    if serde_json::to_vec(&params).map_err(|_| internal())?.len()
        > model_collections::MAX_COLLECTION_ARGUMENT_BYTES
    {
        return Err(invalid(
            scope,
            "collection_patch",
            "kb_arguments_too_large",
            "model collection arguments exceed 48 KiB",
        ));
    }
    let candidate = params
        .get_mut("candidate")
        .and_then(Value::as_object_mut)
        .ok_or_else(internal)?;
    let patch = candidate.remove("collection_patch").ok_or_else(internal)?;
    let scalar_empty = candidate.is_empty();
    let args: ModelProposalCreateArgs = parse(params)?;
    if args.target_item_id.is_nil() || operation_id.is_nil() {
        return Err(invalid(
            scope,
            "target_item_id",
            "kb_operation_invalid",
            "target and operation ids must be non-nil UUIDs",
        ));
    }
    let collections = model_collections::normalize(scope, patch, limits)?;
    let candidate = if scalar_empty {
        KbProposalCandidate::default()
    } else {
        model_proposal_candidate(scope, args.candidate)?
    };
    let reason = normalize_proposal_reason(&args.reason, scope)?;
    let method = if scope == KbScope::Global {
        "kb.global.proposal.create.collections.v1"
    } else {
        "kb.proposal.create.collections.v1"
    };
    let operation = KbOperation {
        id: operation_id,
        kind: method,
        digest: canonical_digest(&json!({
        "method":method,"scope":scope.as_str(),"subject":model_subject(session),
        "args":{"target_item_id":args.target_item_id,"base_revision":args.base_revision,
            "candidate":candidate,"collection_patch":collections,"reason":reason}}))?,
    };
    let candidate = serde_json::to_value(candidate).map_err(|_| internal())?;
    Ok(Prepared {
        target: Some(args.target_item_id),
        base: Some(args.base_revision),
        candidate_digest: canonical_digest(&candidate)?,
        candidate,
        reason,
        operation,
        collections: Some(collections),
    })
}

pub(super) fn new_item(
    scope: KbScope,
    session: Uuid,
    operation_id: Uuid,
    params: Value,
) -> Result<Prepared, RpcError> {
    reject_model_overrides(&params)?;
    let args: NewProposalArgs = parse(params)?;
    if args.category_id.is_nil() {
        return Err(invalid(
            scope,
            "category_id",
            "kb_category_id_invalid",
            "category must be a non-nil UUID",
        ));
    }
    if operation_id.is_nil() {
        return Err(invalid(
            scope,
            "operation_id",
            "kb_operation_invalid",
            "operation id must be a non-nil UUID",
        ));
    }
    let mut candidate = model_proposal_candidate(
        scope,
        ModelProposalCandidate {
            title: Some(args.candidate.title),
            body: Some(args.candidate.body),
            process: Some(args.candidate.process),
            structure: Some(args.candidate.structure),
            relation_summary: Some(args.candidate.relation_summary),
            confidence: args.candidate.confidence,
        },
    )?;
    check_active_elements(
        scope,
        candidate.process.as_deref().unwrap_or_default(),
        candidate.structure.as_deref().unwrap_or_default(),
        candidate.relation_summary.as_deref().unwrap_or_default(),
    )?;
    candidate.category_id = Some(args.category_id);
    let reason = normalize_proposal_reason(&args.reason, scope)?;
    let value = serde_json::to_value(&candidate).map_err(|_| internal())?;
    let method = if scope == KbScope::Global {
        "kb.global.proposal.create_new"
    } else {
        "kb.proposal.create_new"
    };
    let mut semantics = json!({"method":method,"args":{"category_id":args.category_id,"candidate":candidate,"reason":reason}});
    if scope == KbScope::Global {
        semantics["scope"] = json!("global");
        semantics["subject"] = json!(model_subject(session));
    }
    let operation = KbOperation {
        id: operation_id,
        kind: method,
        digest: canonical_digest(&semantics)?,
    };
    Ok(Prepared {
        target: None,
        base: None,
        candidate_digest: canonical_digest(&value)?,
        candidate: value,
        reason,
        operation,
        collections: None,
    })
}

/// Caller owns Storage and, for global operations, the independent model grants.
/// This function never acquires a second Storage or authority lock.
pub(super) fn save(
    store: &mut Storage,
    scope: KbScope,
    session: Uuid,
    limits: &KbLimits,
    prepared: Prepared,
) -> Result<Value, RpcError> {
    let result = if let Some(collections) = prepared.collections.as_ref() {
        store.kb_create_model_collection_proposal(
            scope,
            prepared.target.ok_or_else(internal)?,
            prepared.base.ok_or_else(internal)?,
            &prepared.candidate,
            &prepared.candidate_digest,
            &prepared.reason,
            &model_subject(session),
            limits,
            Some(&prepared.operation),
            collections,
        )
    } else {
        store.kb_create_model_proposal(
            scope,
            prepared.target,
            prepared.base,
            &prepared.candidate,
            &prepared.candidate_digest,
            &prepared.reason,
            &model_subject(session),
            limits,
            Some(&prepared.operation),
        )
    };
    let response = match result {
        Ok(response) => response,
        Err(error)
            if error
                .data
                .as_ref()
                .and_then(|d| d.get("code"))
                .and_then(Value::as_str)
                == Some("kb_operation_receipt_truncated") =>
        {
            let proposal_id = error
                .data
                .as_ref()
                .and_then(|d| d.get("proposal_id"))
                .and_then(Value::as_str)
                .and_then(|id| Uuid::parse_str(id).ok())
                .ok_or(error)?;
            let proposal = store.kb_get_proposal(scope, proposal_id, true)?;
            let (applied, requires_review) = proposal_outcome_flags(proposal.status);
            return Ok(json!({
                "proposal_id": proposal.id,
                "status": proposal.status,
                "revision": proposal.revision,
                "target": proposal.target_item_id,
                "base": proposal.base_revision,
                "candidate_digest": proposal.candidate_digest,
                "applied": applied,
                "requires_review": requires_review,
            }));
        }
        Err(error) => return Err(error),
    };
    let proposal = response.get("proposal").ok_or_else(internal)?;
    Ok(
        json!({"proposal_id":proposal["id"],"status":proposal["status"],"revision":proposal["revision"],
        "target":proposal["target_item_id"],"base":proposal["base_revision"],"candidate_digest":proposal["candidate_digest"],
        "applied":false,"requires_review":true}),
    )
}

fn proposal_outcome_flags(status: KbProposalStatus) -> (bool, bool) {
    match status {
        KbProposalStatus::Approved => (true, false),
        KbProposalStatus::PendingReview => (false, true),
        KbProposalStatus::Rejected => (false, false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn proposal_outcome_flags_reflect_actual_status() {
        assert_eq!(
            proposal_outcome_flags(KbProposalStatus::PendingReview),
            (false, true)
        );
        assert_eq!(
            proposal_outcome_flags(KbProposalStatus::Approved),
            (true, false)
        );
        assert_eq!(
            proposal_outcome_flags(KbProposalStatus::Rejected),
            (false, false)
        );
    }

    #[test]
    fn truncated_receipt_reload_reports_applied_and_requires_review_from_proposal_status() {
        let root = tempfile::tempdir().unwrap();
        let data = root.path().join("data");
        let workspace = root.path().join("workspace");
        fs::create_dir(&data).unwrap();
        fs::create_dir(&workspace).unwrap();
        for path in [&data, &workspace] {
            fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let limits = KbLimits::default();
        let mut store = Storage::open(&data, &workspace).unwrap();
        store.kb_ensure_schema().unwrap();
        store.kb_ensure_scope(KbScope::Workspace).unwrap();
        store.kb_refresh_index(KbScope::Workspace).unwrap();
        let category: Uuid = store
            .kb_create_category(KbScope::Workspace, None, "Root", "actor", &limits, None)
            .unwrap()["category"]["id"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();
        let session = Uuid::new_v4();
        // Each text field stays within MODEL_PROPOSAL_TEXT_MAX_BYTES (8 KiB),
        // while JSON escaping of `"` doubles all four fields past the 64 KiB
        // kb_ops ledger cap so the stored receipt is genuinely truncated.
        let escaped_8k = "\"".repeat(MODEL_PROPOSAL_TEXT_MAX_BYTES);

        let make_prepared = |op_id: Uuid, title: &str| {
            new_item(
                KbScope::Workspace,
                session,
                op_id,
                json!({
                    "category_id": category,
                    "candidate": {
                        "title": title,
                        "body": escaped_8k,
                        "process": escaped_8k,
                        "structure": escaped_8k,
                        "relation_summary": escaped_8k,
                    },
                    "reason": "large proposal receipt truncation test",
                }),
            )
            .unwrap()
        };

        // 1. Oversized proposal: initial create succeeds; retry hits
        //    kb_operation_receipt_truncated and reloads status=pending_review.
        let op1 = Uuid::new_v4();
        let first = save(
            &mut store,
            KbScope::Workspace,
            session,
            &limits,
            make_prepared(op1, "large-approved"),
        )
        .unwrap();
        let proposal1_id: Uuid = first["proposal_id"].as_str().unwrap().parse().unwrap();
        let pending_retry = save(
            &mut store,
            KbScope::Workspace,
            session,
            &limits,
            make_prepared(op1, "large-approved"),
        )
        .unwrap();
        assert_eq!(pending_retry["proposal_id"], json!(proposal1_id));
        assert_eq!(pending_retry["status"], "pending_review");
        assert_eq!(pending_retry["applied"], false);
        assert_eq!(pending_retry["requires_review"], true);

        // 2. After operator approves proposal1, retry reload must report
        //    applied=true, requires_review=false.
        let revision = pending_retry["revision"].as_u64().unwrap();
        store
            .kb_approve_proposal(KbScope::Workspace, proposal1_id, revision, "op", &limits)
            .unwrap();
        let approved_retry = save(
            &mut store,
            KbScope::Workspace,
            session,
            &limits,
            make_prepared(op1, "large-approved"),
        )
        .unwrap();
        assert_eq!(approved_retry["status"], "approved");
        assert_eq!(approved_retry["applied"], true);
        assert_eq!(approved_retry["requires_review"], false);

        // 3. After operator rejects proposal2, retry reload must report
        //    applied=false, requires_review=false.
        let op2 = Uuid::new_v4();
        let second = save(
            &mut store,
            KbScope::Workspace,
            session,
            &limits,
            make_prepared(op2, "large-rejected"),
        )
        .unwrap();
        let proposal2_id: Uuid = second["proposal_id"].as_str().unwrap().parse().unwrap();
        let revision2 = second["revision"].as_u64().unwrap();
        store
            .kb_reject_proposal(
                KbScope::Workspace,
                proposal2_id,
                revision2,
                "not needed",
                "op",
                &limits,
            )
            .unwrap();
        let rejected_retry = save(
            &mut store,
            KbScope::Workspace,
            session,
            &limits,
            make_prepared(op2, "large-rejected"),
        )
        .unwrap();
        assert_eq!(rejected_retry["status"], "rejected");
        assert_eq!(rejected_retry["applied"], false);
        assert_eq!(rejected_retry["requires_review"], false);
    }
}
