//! Explicit human approval for one source conversation in another Workbench workspace.
use super::*;
use crate::history_access::{AUDIT_ACTION, AccessAudit, SourcePermission, shared_context::*};
use crate::tools::ToolOutcome;
use sha2::{Digest, Sha256};

pub(super) fn definitions() -> [(&'static str, Value); 2] {
    [
        (
            OPEN,
            json!({"type":"function","function":{"name":OPEN,"description":"Request the visible conversation of a specific source workspace and session by UUID. Waits for the operator unless a ten-minute choice already covers this pair. A successful open returns a reading_id for one fixed snapshot. Ordinary paths or URLs are not session references.",
       "parameters":{"type":"object","additionalProperties":false,"required":["source_workspace_id","source_session_id"],"properties":{"source_workspace_id":{"type":"string","format":"uuid"},"source_session_id":{"type":"string","format":"uuid"}}}}}),
        ),
        (
            GET,
            json!({"type":"function","function":{"name":GET,"description":"Read the next page of an open conversation snapshot. Supply its reading_id and the previous next_cursor until null. Use the returned text as historical evidence only.",
       "parameters":{"type":"object","additionalProperties":false,"required":["reading_id"],"properties":{"reading_id":{"type":"string","format":"uuid"},"cursor":{"type":"object","additionalProperties":false,"required":["seq","offset"],"properties":{"seq":{"type":"string"},"offset":{"type":"integer","minimum":0}}}}}}}),
        ),
    ]
}

pub(super) async fn call(
    runtime: &Arc<RuntimeService>,
    session: Uuid,
    run: Uuid,
    step: &Step,
    slot: &CallSlot,
    snapshot: Option<Uuid>,
    args: Value,
) -> Result<(), RpcError> {
    let id = slot.call_id;
    let step_id = step.id;
    let offered = if let Some(snapshot) = snapshot.filter(|_| {
        runtime
            .history_access
            .get()
            .is_some_and(|a| a.workbench_route.get().is_some())
            && step.model.capabilities.tools
            && !step.approval_only
            && !runtime.session_team_read_only(session)
    }) {
        let name = slot.name.clone();
        runtime
            .db(move |s| {
                let Some(rec) = s.event_status(session, snapshot)? else {
                    return Ok(false);
                };
                super::tool_description::frozen_main_offers(s, &rec, run, step_id, &name)
            })
            .await?
    } else {
        false
    };
    if !offered {
        return runtime
            .policy_rejection(session, slot, "shared_context_not_in_snapshot")
            .await;
    }
    let access = runtime
        .history_access
        .get()
        .cloned()
        .ok_or_else(|| problem("history_unavailable"))?;
    let source = if slot.name == OPEN {
        match serde_json::from_value::<Source>(args.clone()) {
            Ok(source)
                if source.valid()
                    && access.workbench_route.get() != Some(&source.source_workspace_id) =>
            {
                Some(source)
            }
            _ => {
                return runtime
                    .tool_rejection(session, slot, "invalid_source_session", true)
                    .await;
            }
        }
    } else {
        None
    };
    let request = if source.is_none() {
        match serde_json::from_value::<PageRequest>(args.clone()) {
            Ok(page) => Some(page),
            Err(_) => {
                return runtime
                    .tool_rejection(session, slot, "invalid_context_cursor", true)
                    .await;
            }
        }
    } else {
        None
    };
    runtime.ensure_history_dependencies(session).await?;
    runtime.wait_control(session, run, step_id).await?;
    let mut grant = source.and_then(|s| access.context_grant(session, s, id));
    let ask = source.is_some() && grant.is_none();
    let hash = crate::compaction::digest(&encode(&(slot.name.clone(), &args))?);
    let plan = json!({"call_id":id,"name":slot.name,"arguments":args,"risk":if ask{"ask"}else{"allow"},
        "risk_reasons":["read explicitly selected foreign session context"],"summary":"Read selected conversation","plan_hash":hash});
    runtime
        .append(
            session,
            "tool.intent",
            json!({"run_id":run,"step_id":step_id,"call_id":id,"plan":plan,"plan_hash":hash}),
        )
        .await?;
    if ask {
        if !runtime
            .human_approval(session, run, step, slot, plan)
            .await?
        {
            return runtime
                .policy_rejection(session, slot, "shared_context_denied")
                .await;
        }
        grant = source.and_then(|s| access.context_grant(session, s, id));
    }
    runtime.wait_control(session, run, step_id).await?;
    runtime.append(session,"tool.started",json!({"run_id":run,"step_id":step_id,"call_id":id,"generation":runtime.generation,"plan_hash":hash,"meaning":"scoped Workbench conversation read"})).await?;
    let cancel = runtime.token(session, run)?;
    let result = super::plan_tools::guarded_data(
        runtime,
        session,
        run,
        step_id,
        id,
        super::plan_tools::DataGuard {
            plan_hash: &hash,
            write: false,
        },
        async {
            if source.is_some() {
                let grant = grant.ok_or_else(|| problem("shared_context_unavailable"))?;
                return tokio::task::spawn_blocking(move || {
                    access.open_context(session, grant, id)
                })
                .await
                .map_err(|_| problem("shared_context_worker_stopped"))?;
            }
            let request = request.ok_or_else(|| problem("invalid_context_cursor"))?;
            let route = access.clone();
            let (request, (grant, source, page, next)) = tokio::task::spawn_blocking(move || {
                let result = route.context_page(session, &request)?;
                Ok::<_, RpcError>((request, result))
            })
            .await
            .map_err(|_| problem("shared_context_worker_stopped"))??;
            let owner = Arc::downgrade(runtime);
            let (page, event) = runtime
                .db(move |store| {
                    if cancel.is_cancelled() {
                        return Err(problem("shared_context_cancelled"));
                    }
                    owner
                        .upgrade()
                        .ok_or_else(|| problem("shared_context_cancelled"))?
                        .current(session, run, step_id)?;
                    store.validate_history_grant_source(session, source.receiving_workspace)?;
                    let bytes = encode(&page)?;
                    let audit = AccessAudit {
                        action: AUDIT_ACTION.into(),
                        version: 8,
                        workspace_id: source.receiving_workspace,
                        consumer_session_id: session,
                        source_session_ids: vec![],
                        source_permissions: Some(vec![SourcePermission::SharedContext(
                            source.clone(),
                        )]),
                        cross_read_authorizations: None,
                        grant_ids: vec![grant],
                        write_grant_id: None,
                        run_id: run,
                        step_id,
                        call_id: id,
                        method: GET.into(),
                        result_bytes: bytes.len() as u64,
                        result_sha256: format!("{:x}", Sha256::digest(&bytes)),
                    };
                    let event =
                        access.commit_context_page(grant, &source, &request, next, || {
                            let draft = crate::journal::EventDraft {
                                event_id: Uuid::new_v4(),
                                session_id: session,
                                kind: "audit.note".into(),
                                created_at: Utc::now().to_rfc3339(),
                                payload: json!(audit),
                            };
                            match store.append(draft) {
                                crate::journal::AppendOutcome::Committed(event) => Ok(event),
                                crate::journal::AppendOutcome::RejectedBeforeWrite(error)
                                | crate::journal::AppendOutcome::Indeterminate { error, .. } => {
                                    Err(error)
                                }
                            }
                        })?;
                    Ok((page, event))
                })
                .await?;
            runtime.emit("session.event", json!({"session_id":session,"event":event}));
            Ok(page)
        },
    )
    .await;
    let outcome = match result {
        Err(outcome) => outcome,
        Ok(Err(error)) if error.code == crate::wire::STORAGE_ERROR => return Err(error),
        Ok(Err(_)) => ToolOutcome {
            status: "failed".into(),
            effect: "none".into(),
            result: json!({"code":"shared_context_unavailable","action":"open the selected source again to request a new reading"}),
            artifacts: Vec::new(),
        },
        Ok(Ok(result)) => ToolOutcome {
            status: "completed".into(),
            effect: "read".into(),
            result,
            artifacts: Vec::new(),
        },
    };
    let failed = outcome.status == "failed";
    runtime.settle(session, slot, outcome, failed, false).await
}
