//! Private supervisor calls for a human-approved download between two fixed-workspace workers.
use super::*;
use crate::history_access::managed_text::{ManagedTextRoute, ManagedTextSource};
use crate::history_access::shared_context::{Cursor, Lifetime, ReceiptSource, Source};
use crate::storage::{AssetParticipant, WorkbenchAsset, WorkbenchSource};
use base64::Engine;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    client_ref: Uuid,
    session_id: Uuid,
    prior: Option<AssetParticipant>,
    action: Action,
}
#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum Action {
    Check,
    Source {
        source: WorkbenchSource,
        expected_sha256: String,
        #[serde(default)]
        model_text: bool,
    },
    ContextApproval {
        approval_id: Uuid,
    },
    ContextBind {
        approval_id: Uuid,
        source_workspace_id: Uuid,
        source_session_id: Uuid,
        route: ManagedTextRoute,
        lifetime: Lifetime,
        expires_at: Option<chrono::DateTime<chrono::Utc>>,
        #[serde(default)]
        reason: String,
    },
    ContextRevoke {
        grant_id: Uuid,
    },
    ContextOpen,
    ContextPage {
        through_seq: String,
        cursor: Cursor,
    },
    ModelBind {
        source: ManagedTextSource,
        route: ManagedTextRoute,
    },
    ModelRevoke {
        grant_id: Uuid,
    },
    CheckSource {
        asset: WorkbenchAsset,
        evidence_id: Uuid,
    },
    Page {
        asset: WorkbenchAsset,
        evidence_id: Uuid,
        offset: u64,
        limit: usize,
    },
    Audit {
        grant_id: Uuid,
        download_id: Uuid,
        source_workspace_id: Uuid,
        source_session_id: Uuid,
        asset: WorkbenchAsset,
    },
}
fn context_unavailable() -> RpcError {
    RpcError::new(wire::CONFLICT, "context approval is no longer pending")
}
fn context_approval(
    store: &Storage,
    session: Uuid,
    id: Uuid,
) -> Result<crate::journal::ApprovalRecord, RpcError> {
    store
        .approval_in_session(session, id)?
        .filter(|r| r.status == "pending" && Source::from_plan(&r.request["plan"]).is_some())
        .ok_or_else(context_unavailable)
}
fn current_source(
    store: &Storage,
    session: Uuid,
    asset: &WorkbenchAsset,
    evidence: Uuid,
) -> Result<(), RpcError> {
    let (current, receipt) =
        store.current_workbench_asset(session, &asset.source, &asset.reference.sha256)?;
    if current != *asset || receipt != evidence {
        return Err(RpcError::new(wire::NOT_FOUND, "asset unavailable"));
    }
    Ok(())
}
impl Core {
    pub(crate) async fn workbench_asset_download(
        &self,
        instance: Uuid,
        params: Value,
    ) -> Result<Value, RpcError> {
        let req: Request = object(params)?;
        let storage = self.storage.clone();
        let clients = self.clients.clone();
        let history = self.history_access.clone();
        let stopping = self.stopping.clone();
        let generation = history.prepare_generation()?;
        let binding = if let Action::ContextBind {
            approval_id,
            reason,
            ..
        } = &req.action
        {
            Some((
                self.runtime()?.clone(),
                req.client_ref,
                req.session_id,
                *approval_id,
                reason.clone(),
            ))
        } else {
            None
        };
        let execute = move || -> Result<Value, RpcError> {
            let check = || {
                if stopping.load(Ordering::Acquire)
                    || clients
                        .lock()
                        .map_err(|_| internal())?
                        .owner_of(req.client_ref)
                        != Some(instance)
                {
                    return Err(RpcError::new(
                        wire::CLIENT_CLOSED,
                        "operator connection closed",
                    ));
                }
                history.check_document_grant_generation(generation, &[req.session_id])
            };
            check()?;
            let mut store = storage.lock().map_err(|_| internal())?;
            let participant = store.asset_participant(req.session_id, req.prior.as_ref())?;
            match req.action {
                Action::Check => Ok(json!({"participant":participant})),
                Action::ContextApproval { approval_id } => {
                    let record = context_approval(&store, req.session_id, approval_id)?;
                    let source = Source::from_plan(&record.request["plan"])
                        .ok_or_else(context_unavailable)?;
                    Ok(
                        json!({"participant":participant,"source_workspace_id":source.source_workspace_id,"source_session_id":source.source_session_id}),
                    )
                }
                Action::ContextBind {
                    approval_id,
                    source_workspace_id,
                    source_session_id,
                    route,
                    lifetime,
                    expires_at,
                    ..
                } => {
                    let record = context_approval(&store, req.session_id, approval_id)?;
                    let source = Source {
                        source_workspace_id,
                        source_session_id,
                    };
                    if Source::from_plan(&record.request["plan"]) != Some(source) {
                        return Err(context_unavailable());
                    }
                    let source = ReceiptSource {
                        receiving_workspace: store.get_session(req.session_id)?.workspace_id,
                        receiving_session: req.session_id,
                        source,
                    };
                    check()?;
                    history.bind_context(
                        req.client_ref,
                        approval_id,
                        record.call_id,
                        source,
                        route,
                        lifetime,
                        expires_at,
                    )?;
                    Ok(json!({"participant":participant}))
                }
                Action::ContextRevoke { grant_id } => {
                    history.revoke_context(req.client_ref, grant_id);
                    Ok(json!({"participant":participant}))
                }
                Action::ContextOpen => {
                    let (_, through_seq) = store.event_tail(req.session_id, 1)?;
                    check()?;
                    Ok(json!({"participant":participant,"through_seq":through_seq}))
                }
                Action::ContextPage {
                    through_seq,
                    cursor,
                } => {
                    store.ensure_history_access_dependencies(&history, req.session_id)?;
                    let originals_only = history.has_dependencies(req.session_id);
                    let page = store.shared_context_page(
                        req.session_id,
                        &through_seq,
                        &cursor,
                        originals_only,
                        &check,
                    )?;
                    check()?;
                    Ok(json!({"participant":participant,"page":page}))
                }
                Action::Source {
                    source,
                    expected_sha256,
                    model_text,
                } => {
                    let (asset, evidence) = store.verified_workbench_asset(
                        req.session_id,
                        &source,
                        &expected_sha256,
                        &check,
                    )?;
                    check()?;
                    let mut result =
                        json!({"participant":participant,"asset":asset,"evidence_id":evidence});
                    if model_text {
                        let WorkbenchSource::Asset(key) = &asset.source else {
                            return Err(RpcError::invalid_params("select a file.read text result"));
                        };
                        if key.kind != crate::storage::AssetSourceKind::ToolArtifact
                            || asset.media_type != "text/plain; charset=utf-8"
                            || !store.history_dependencies(req.session_id)?.is_empty()
                        {
                            return Err(RpcError::invalid_params(
                                "a direct file.read result without imported context is required",
                            ));
                        }
                        let page = store.session_artifact_get(
                            crate::storage::ReadSessionArtifact {
                                session_id: req.session_id,
                                event_id: key.source_id,
                                artifact_index: usize::from(key.ordinal),
                                expected_sha256,
                                offset: None,
                                max_bytes: Some(4096),
                            },
                            &check,
                        )?;
                        if page["tool"] != "file.read" {
                            return Err(RpcError::invalid_params("select a file.read text result"));
                        }
                        result["file_read_seq"] = page["seq"].clone();
                        check()?;
                    }
                    Ok(result)
                }
                Action::ModelBind { source, route } => {
                    let info = store.get_session(req.session_id)?;
                    if source.receiving_session != req.session_id
                        || source.receiving_workspace != info.workspace_id
                    {
                        return Err(RpcError::invalid_params("wrong receiving session"));
                    }
                    history.bind_managed_text(req.client_ref, source, route)?;
                    check()?;
                    Ok(json!({"participant":participant}))
                }
                Action::ModelRevoke { grant_id } => {
                    history.revoke_managed_text(req.client_ref, grant_id);
                    Ok(json!({"participant":participant}))
                }
                Action::CheckSource { asset, evidence_id } => {
                    current_source(&store, req.session_id, &asset, evidence_id)?;
                    check()?;
                    Ok(json!({"participant":participant}))
                }
                Action::Page {
                    asset,
                    evidence_id,
                    offset,
                    limit,
                } => {
                    if !(1..=49_152).contains(&limit) {
                        return Err(RpcError::invalid_params("invalid asset page"));
                    }
                    current_source(&store, req.session_id, &asset, evidence_id)?;
                    let files = store.workspace_assets();
                    drop(store);
                    let (bytes, size) =
                        files.committed_document_page(&asset.reference, offset, limit, &check)?;
                    let store = storage.lock().map_err(|_| internal())?;
                    let participant =
                        store.asset_participant(req.session_id, Some(&participant))?;
                    current_source(&store, req.session_id, &asset, evidence_id)?;
                    check()?;
                    let end = offset + bytes.len() as u64;
                    Ok(
                        json!({"participant":participant,"data_base64":base64::engine::general_purpose::STANDARD.encode(bytes),"bytes":size,"next_offset":end,"eof":end==size}),
                    )
                }
                Action::Audit {
                    grant_id,
                    download_id,
                    source_workspace_id,
                    source_session_id,
                    asset,
                } => {
                    check()?;
                    let payload = json!({"version":1,"grant_id":grant_id,"source_workspace_id":source_workspace_id,"source_session_id":source_session_id,"source":asset.source,"sha256":asset.reference.sha256,"bytes":asset.reference.bytes,"lifetime":"login_once"});
                    if let Some(event) =
                        store.checked_committed_event_in(req.session_id, download_id)?
                    {
                        if event.kind != "session.asset_grant.access" || event.payload != payload {
                            return Err(RpcError::new(wire::CONFLICT, "download receipt differs"));
                        }
                    } else {
                        match store.append(crate::journal::EventDraft {
                            event_id: download_id,
                            session_id: req.session_id,
                            kind: "session.asset_grant.access".into(),
                            created_at: chrono::Utc::now().to_rfc3339(),
                            payload,
                        }) {
                            crate::journal::AppendOutcome::Committed(_) => {}
                            crate::journal::AppendOutcome::RejectedBeforeWrite(error)
                            | crate::journal::AppendOutcome::Indeterminate { error, .. } => {
                                return Err(error);
                            }
                        }
                    }
                    check()?;
                    Ok(json!({"participant":participant}))
                }
            }
        };
        let reply = tokio::task::spawn_blocking(execute)
            .await
            .map_err(|_| internal())??;
        if let Some((runtime, client, session, approval, reason)) = binding {
            let decision = runtime.approve_context(session, approval, reason).await;
            if !decision
                .as_ref()
                .is_ok_and(|reply| reply["effective"] == true)
            {
                self.history_access.revoke_context(client, approval);
                return Err(context_unavailable());
            }
            return decision;
        }
        Ok(reply)
    }
}
