//! Main-session global access; client Grants cannot authorize these entry points.
use super::*;
use crate::history_access::{AUDIT_ACTION, AccessAudit, GlobalKbSource, HistoryAccess};
use crate::journal::{AppendOutcome, EventDraft, JournalEvent};

pub(crate) struct ReadRequest {
    pub(crate) consumer: Uuid,
    pub(crate) run: Uuid,
    pub(crate) step: Uuid,
    pub(crate) call: Uuid,
    pub(crate) method: String,
    pub(crate) arguments: Value,
}

impl KbService {
    /// Read and append provenance on the actual blocking worker. Cancellation
    /// checks must not acquire runtime/authority locks while the grant is held.
    pub(crate) fn model_global_read(
        &self,
        request: ReadRequest,
        access: &HistoryAccess,
        check: &dyn Fn() -> Result<(), RpcError>,
    ) -> Result<(Value, JournalEvent), RpcError> {
        check()?;
        let mut store = self.store()?;
        check()?;
        store.require_workspace_active()?;
        let workspace = store.get_session(request.consumer)?.workspace_id;
        store.validate_history_grant_source(request.consumer, workspace)?;
        if !access.dependencies_loaded(request.consumer) {
            let sources = store.history_dependencies(request.consumer)?;
            access.load_dependencies(workspace, request.consumer, sources)?;
        }
        let source = GlobalKbSource {
            global_scope_id: store.kb_scope_id(KbScope::Global)?,
        };
        access.with_model_global_kb_read(workspace, request.consumer, source, |grant| {
            check()?;
            let result = match request.method.as_str() {
                "kb.global.search" => {
                    model_read::search(&store, KbScope::Global, request.arguments)?
                }
                "kb.global.item.get" => {
                    model_read::item(&store, KbScope::Global, request.arguments)?
                }
                "kb.global.category.list" => {
                    model_read::category(&store, KbScope::Global, request.arguments)?
                }
                _ => return Err(RpcError::invalid_params("unknown global KB read")),
            };
            check()?;
            let bytes = serde_json::to_vec(&result).map_err(|_| internal())?;
            if bytes.len() > 32 * 1024 {
                return Err(invalid(
                    KbScope::Global,
                    "result",
                    "kb_model_result_too_large",
                    "global KB result exceeds read bound",
                ));
            }
            let audit = AccessAudit {
                action: AUDIT_ACTION.into(),
                version: 5,
                workspace_id: workspace,
                consumer_session_id: request.consumer,
                source_session_ids: Vec::new(),
                source_permissions: Some(vec![grant.source.clone()]),
                cross_read_authorizations: Some(Vec::new()),
                grant_ids: vec![grant.grant_id],
                write_grant_id: None,
                run_id: request.run,
                step_id: request.step,
                call_id: request.call,
                method: request.method,
                result_bytes: bytes.len() as u64,
                result_sha256: format!("{:x}", Sha256::digest(&bytes)),
            };
            let event = match store.append(EventDraft {
                event_id: Uuid::new_v4(),
                session_id: request.consumer,
                kind: "audit.note".into(),
                created_at: now(),
                payload: serde_json::to_value(audit).map_err(|_| internal())?,
            }) {
                AppendOutcome::Committed(event) => event,
                AppendOutcome::RejectedBeforeWrite(error)
                | AppendOutcome::Indeterminate { error, .. } => return Err(error),
            };
            check()?;
            Ok((result, event))
        })
    }
}

pub(crate) struct WriteRequest {
    pub(crate) consumer: Uuid,
    pub(crate) run: Uuid,
    pub(crate) step: Uuid,
    pub(crate) call: Uuid,
    pub(crate) method: String,
    pub(crate) arguments: Value,
}

impl KbService {
    /// Model writes require a current write grant and can only stage proposals for owner review.
    /// A post-commit audit failure is uncertain, never a claim of no effect.
    pub(crate) fn model_global_write(
        &self,
        request: WriteRequest,
        access: &HistoryAccess,
        check: &dyn Fn() -> Result<(), RpcError>,
    ) -> Result<(Value, JournalEvent), RpcError> {
        check()?;
        let mut store = self.store()?;
        check()?;
        store.require_workspace_active()?;
        let workspace = store.get_session(request.consumer)?.workspace_id;
        store.validate_history_grant_source(request.consumer, workspace)?;
        if !access.dependencies_loaded(request.consumer) {
            access.load_dependencies(
                workspace,
                request.consumer,
                store.history_dependencies(request.consumer)?,
            )?;
        }
        let source = GlobalKbSource {
            global_scope_id: store.kb_scope_id(KbScope::Global)?,
        };
        access.with_model_global_kb_write(workspace, request.consumer, source, |reader, writer| {
            check()?;
            let result = match request.method.as_str() {
                "kb.global.proposal.create" | "kb.global.proposal.create_new" => {
                    let prepared = if request.method == "kb.global.proposal.create" {
                        model_proposal::existing_main(
                            KbScope::Global,
                            request.consumer,
                            request.call,
                            request.arguments,
                            &self.limits,
                        )?
                    } else {
                        model_proposal::new_item(
                            KbScope::Global,
                            request.consumer,
                            request.call,
                            request.arguments,
                        )?
                    };
                    check()?;
                    model_proposal::save(
                        &mut store,
                        KbScope::Global,
                        request.consumer,
                        &self.limits,
                        prepared,
                    )?
                }
                _ => return Err(RpcError::invalid_params("unknown global KB write")),
            };
            // From this point a KB write may already be committed. Ignore
            // late cancellation, persist provenance, and return the actual outcome.
            let uncertain = || {
                RpcError::new(
                    wire::STORAGE_ERROR,
                    "global KB write may be committed but provenance could not be confirmed",
                )
            };
            let bytes = serde_json::to_vec(&result).map_err(|_| uncertain())?;
            if bytes.len() > 32 * 1024 {
                return Err(uncertain());
            }
            let audit = AccessAudit {
                action: AUDIT_ACTION.into(),
                version: 6,
                workspace_id: workspace,
                consumer_session_id: request.consumer,
                source_session_ids: Vec::new(),
                source_permissions: Some(vec![reader.source.clone()]),
                cross_read_authorizations: Some(Vec::new()),
                grant_ids: vec![reader.grant_id],
                write_grant_id: Some(writer),
                run_id: request.run,
                step_id: request.step,
                call_id: request.call,
                method: request.method,
                result_bytes: bytes.len() as u64,
                result_sha256: format!("{:x}", Sha256::digest(&bytes)),
            };
            let event = match store.append(EventDraft {
                event_id: Uuid::new_v4(),
                session_id: request.consumer,
                kind: "audit.note".into(),
                created_at: now(),
                payload: serde_json::to_value(audit).map_err(|_| uncertain())?,
            }) {
                AppendOutcome::Committed(event) => event,
                AppendOutcome::RejectedBeforeWrite(_) | AppendOutcome::Indeterminate { .. } => {
                    return Err(uncertain());
                }
            };
            Ok((result, event))
        })
    }
}
