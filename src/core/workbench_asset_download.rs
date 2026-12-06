//! Private supervisor calls for a human-approved download between two fixed-workspace workers.
use super::*;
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
                Action::Source {
                    source,
                    expected_sha256,
                } => {
                    let (asset, evidence) = store.verified_workbench_asset(
                        req.session_id,
                        &source,
                        &expected_sha256,
                        &check,
                    )?;
                    check()?;
                    Ok(json!({"participant":participant,"asset":asset,"evidence_id":evidence}))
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
                    let matches = |s: &Storage| {
                        let (current, receipt) = s.current_workbench_asset(
                            req.session_id,
                            &asset.source,
                            &asset.reference.sha256,
                        )?;
                        if current != asset || receipt != evidence_id {
                            return Err(RpcError::new(wire::NOT_FOUND, "asset unavailable"));
                        }
                        Ok(())
                    };
                    matches(&store)?;
                    let files = store.workspace_assets();
                    drop(store);
                    let (bytes, size) =
                        files.committed_document_page(&asset.reference, offset, limit, &check)?;
                    let store = storage.lock().map_err(|_| internal())?;
                    let participant =
                        store.asset_participant(req.session_id, Some(&participant))?;
                    matches(&store)?;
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
        tokio::task::spawn_blocking(execute)
            .await
            .map_err(|_| internal())?
    }
}
