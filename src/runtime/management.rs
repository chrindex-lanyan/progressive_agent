//! Operator management never supplies a tool permit or rewrites model history.
use super::*;
use crate::journal::{SessionAction, VerificationRecord, VerificationResolution};

enum EffectReview {
    Verification(VerificationResolution, String),
    Acknowledge { primary_event_id: Uuid },
}

pub(super) struct ManagementGuard {
    runtime: Arc<RuntimeService>,
    session: Uuid,
    operation: Uuid,
    live_settings: bool,
    _workspace: crate::workspace_gate::WorkspaceLease,
}
impl Drop for ManagementGuard {
    fn drop(&mut self) {
        let mut coordinator = self.runtime.lock();
        if let Some(session) = coordinator.sessions.get_mut(&self.session) {
            let writer = if self.live_settings {
                &mut session.live_settings_write
            } else {
                &mut session.management
            };
            if *writer == Some(self.operation) {
                *writer = None;
            }
        }
        drop(coordinator);
        self.runtime.changed.notify_waiters();
    }
}
struct UnknownCall {
    slot: CallSlot,
    primary: JournalEvent,
    verification: Option<VerificationRecord>,
}
fn same<T: Serialize>(left: &T, right: &T) -> Result<bool, RpcError> {
    Ok(encode(left)? == encode(right)?)
}
fn preview(text: &str, limit: usize) -> String {
    let mut end = text.len().min(limit);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_owned()
}

impl RuntimeService {
    pub(crate) fn management_pending(&self, session: Uuid) -> bool {
        self.lock()
            .sessions
            .get(&session)
            .is_some_and(|state| state.management.is_some())
    }

    pub(super) async fn begin_management(
        self: &Arc<Self>,
        session: Uuid,
        operation: Uuid,
    ) -> Result<ManagementGuard, RpcError> {
        self.begin_session_write(session, operation, false).await
    }

    pub(super) async fn begin_live_settings(
        self: &Arc<Self>,
        session: Uuid,
        operation: Uuid,
    ) -> Result<ManagementGuard, RpcError> {
        self.begin_session_write(session, operation, true).await
    }

    async fn begin_session_write(
        self: &Arc<Self>,
        session: Uuid,
        operation: Uuid,
        live_settings: bool,
    ) -> Result<ManagementGuard, RpcError> {
        let workspace = self.workspace_gate.execute()?;
        if !self.recovered.load(Ordering::SeqCst)
            || self.closing.load(Ordering::SeqCst)
            || self.is_poisoned()
        {
            return Err(RpcError::new(
                NOT_READY,
                "session management requires healthy recovered storage",
            ));
        }
        self.hydrate(session).await?;
        let mut coordinator = self.lock();
        let state = coordinator
            .sessions
            .get_mut(&session)
            .ok_or_else(|| problem("session is not loaded"))?;
        if self.is_poisoned() {
            return Err(RpcError::new(
                NOT_READY,
                "storage requires restart and recovery",
            ));
        }
        if state.management.is_some()
            || state.live_settings_write.is_some()
            || state.control_pending
            || (!live_settings && state.owner.is_some())
        {
            return Err(RpcError::new(
                BUSY,
                if live_settings {
                    "another session settings, management, or control write is pending"
                } else {
                    "stop and drain the current run/control operation before session management"
                },
            ));
        }
        if live_settings {
            state.live_settings_write = Some(operation);
        } else {
            state.management = Some(operation);
        }
        drop(coordinator);
        Ok(ManagementGuard {
            runtime: self.clone(),
            session,
            operation,
            live_settings,
            _workspace: workspace,
        })
    }
    pub(super) async fn publish_management_event(
        &self,
        session: Uuid,
        event_id: Uuid,
    ) -> Result<(), RpcError> {
        let event = self
            .db(move |store| store.event_status(session, event_id))
            .await?
            .ok_or_else(|| problem("completed management operation lacks committed audit event"))?;
        self.emit("session.event", json!({"session_id":session,"event":event}));
        Ok(())
    }
    /// Management restore enables inspection, not automatic execution.
    pub async fn lifecycle(
        self: &Arc<Self>,
        session: Uuid,
        operation: Uuid,
        action: SessionAction,
    ) -> Result<Value, RpcError> {
        if !matches!(
            action,
            SessionAction::Archive | SessionAction::Delete | SessionAction::Restore
        ) {
            return Err(RpcError::invalid_params("not a lifecycle action"));
        }
        if self
            .db(move |store| store.session_action_status(operation))
            .await?
            .is_some()
        {
            let record = self
                .db(move |store| store.apply_session_action(session, operation, action))
                .await?;
            let metadata = self
                .db(move |store| store.session_metadata(session))
                .await?;
            self.adopt_metadata(metadata.clone());
            return Ok(
                json!({"session_id":session,"operation":record,"metadata":metadata,"already_recorded":true}),
            );
        }
        let guard = self.begin_management(session, operation).await?;
        // Management already excludes a foreground owner. Archiving or deleting
        // can still fence background work, but must not manufacture a user stop
        // for an already completed session. Restore has nothing to stop.
        if !matches!(&action, SessionAction::Restore) {
            self.stop_for_lifecycle(session, StopMode::Immediate)
                .await?;
        }
        let fence = self
            .history_access
            .get()
            .map(|access| access.fence(session))
            .transpose()?;
        let record = self
            .db(move |store| {
                // The worker owns this fence, so cancelling the async caller
                // cannot reopen admission while SQLite is still changing state.
                let mut fence = fence;
                let record = store.apply_session_action(session, operation, action)?;
                if let Some(fence) = &mut fence {
                    fence.commit()?;
                }
                Ok(record)
            })
            .await?;
        let metadata = self
            .db(move |store| store.session_metadata(session))
            .await?;
        self.adopt_metadata(metadata.clone());
        if metadata.lifecycle != crate::journal::SessionLifecycle::Active {
            let scratch = self
                .lock()
                .sessions
                .get_mut(&session)
                .map(|state| std::mem::take(&mut state.scratch));
            // Directory cleanup may touch many files. A running job still owns its lease.
            if let Some(dirs) = scratch.filter(|dirs| !dirs.is_empty()) {
                tokio::task::spawn_blocking(move || drop(dirs));
            }
            if let Some(supervisor) = self.tool_supervisor() {
                // Retire the page after committing the lifecycle so a new
                // navigation cannot be admitted while close is in progress.
                let _ = supervisor.close_browser_session(session, None).await;
            }
        }
        self.publish_management_event(session, record.event_id)
            .await?;
        drop(guard);
        let state = self.state_window(session).await?;
        let requires_resume = state["controls"]["user_stopped"].as_bool().unwrap_or(false);
        self.emit("session.state", state.clone());
        Ok(
            json!({"session_id":session,"operation":record,"metadata":metadata,"state":state,"requires_resume":requires_resume}),
        )
    }
    async fn unknown_calls(
        &self,
        session: Uuid,
    ) -> Result<(Vec<UnknownCall>, Vec<VerificationRecord>), RpcError> {
        self.db(move |store| {
            let records = store.list_verifications(session)?;
            let mut calls = Vec::new();
            let candidates = store.review_candidates(session, |response| {
                durable_slots(store, response).map(|_| ())
            })?;
            for (response, primaries) in candidates {
                let mut primaries: HashMap<_, _> =
                    primaries.into_iter().map(|p| (p.event_id, p)).collect();
                for slot in durable_slots(store, &response)? {
                    if let Some(primary) = primaries.remove(&slot.primary_result_event_id) {
                        let verification = records
                            .iter()
                            .find(|r| {
                                r.call_id == slot.call_id && r.primary_event_id == primary.event_id
                            })
                            .cloned();
                        calls.push(UnknownCall {
                            slot,
                            primary,
                            verification,
                        });
                    }
                }
                if !primaries.is_empty() {
                    return Err(problem("unknown primary no longer matches its manifest"));
                }
            }
            Ok((calls, records))
        })
        .await
    }
    pub async fn verification_state(&self, session: Uuid) -> Result<Value, RpcError> {
        let (calls, records) = self.unknown_calls(session).await?;
        let unresolved: Vec<_> = calls
            .iter()
            .filter(|call| call.verification.is_none())
            .collect();
        let shown:Vec<_>=unresolved.iter().take(64).map(|call|json!({"call_id":call.slot.call_id,"primary_event_id":call.primary.event_id,
            "primary_seq":call.primary.seq,"tool":call.slot.name,"provider_tool_call_id":call.slot.provider_tool_id,"arguments_preview":preview(&call.slot.raw_arguments,4096),
            "arguments_truncated":call.slot.raw_arguments.len()>4096,"effect":"unknown","status":call.primary.payload["status"]})).collect();
        let reviewed:Vec<_>=records.iter().rev().take(64).map(|record|json!({"operation_id":record.operation_id,"call_id":record.call_id,
            "primary_event_id":record.primary_event_id,"resolution":record.resolution,"evidence":preview(&record.evidence,2048),
            "evidence_truncated":record.evidence.len()>2048,"created_at":record.created_at,"input_id":record.input_id,"event_id":record.event_id})).collect();
        Ok(
            json!({"session_id":session,"unresolved":shown,"unresolved_total":unresolved.len(),"verifications":reviewed,
            "verifications_total":records.len(),"requires_explicit_resume":true}),
        )
    }
    /// Only explicit operator RPC reaches this method; it is not a model tool.
    pub async fn verify_effect(
        self: &Arc<Self>,
        session: Uuid,
        operation: Uuid,
        call_id: Uuid,
        resolution: VerificationResolution,
        evidence: String,
    ) -> Result<Value, RpcError> {
        if resolution == VerificationResolution::AcknowledgedUnknown {
            return Err(RpcError::invalid_params(
                "use tool.verification.acknowledge to retain an unknown outcome",
            ));
        }
        self.record_effect_review(
            session,
            operation,
            call_id,
            EffectReview::Verification(resolution, evidence),
        )
        .await
    }

    pub(crate) async fn acknowledge_unknown_effect(
        self: &Arc<Self>,
        session: Uuid,
        operation: Uuid,
        call_id: Uuid,
        primary_event_id: Uuid,
    ) -> Result<Value, RpcError> {
        self.record_effect_review(
            session,
            operation,
            call_id,
            EffectReview::Acknowledge { primary_event_id },
        )
        .await
    }

    async fn acknowledgement_receipt(
        &self,
        operation: Uuid,
        record: &VerificationRecord,
        already_recorded: bool,
    ) -> Result<Value, RpcError> {
        let session = record.session_id;
        let controls = self.db(move |store| store.controls(session)).await?;
        // An alias can reconcile to a different canonical operation ID.
        // Acknowledgement has fixed evidence; return the record, not history.
        Ok(json!({
            "session_id": session,
            "operation_id": operation,
            "verification": record,
            "already_recorded": already_recorded,
            "controls": controls,
        }))
    }

    async fn record_effect_review(
        self: &Arc<Self>,
        session: Uuid,
        operation: Uuid,
        call_id: Uuid,
        review: EffectReview,
    ) -> Result<Value, RpcError> {
        let (resolution, evidence, expected_primary) = match review {
            EffectReview::Verification(resolution, evidence) => (resolution, evidence, None),
            EffectReview::Acknowledge { primary_event_id } => (
                VerificationResolution::AcknowledgedUnknown,
                "The operator elected to leave this outcome unknown and continue without replay."
                    .into(),
                Some(primary_event_id),
            ),
        };
        if operation.is_nil() || call_id.is_nil() || expected_primary.is_some_and(|id| id.is_nil())
        {
            return Err(RpcError::invalid_params(
                "effect review requires nonnil IDs",
            ));
        }
        if evidence.trim().is_empty() || evidence.len() > 16384 {
            return Err(RpcError::invalid_params(
                "verification requires nonblank evidence up to 16 KiB",
            ));
        }
        self.hydrate(session).await?;
        if let Some(existing) = self
            .db(move |store| store.verification_status(session, operation))
            .await?
            && (existing.call_id != call_id
                || !same(&existing.resolution, &resolution)?
                || existing.evidence != evidence)
        {
            return Err(problem(
                "verification operation conflicts with its recorded request",
            ));
        }
        let (calls, records) = self.unknown_calls(session).await?;
        let candidate = calls
            .iter()
            .find(|candidate| candidate.slot.call_id == call_id)
            .ok_or_else(|| {
                problem("call has no committed unknown primary result in this session")
            })?;
        let primary_id = candidate.primary.event_id;
        if expected_primary.is_some_and(|expected| expected != primary_id) {
            return Err(problem(
                "effect review primary result has changed or does not match",
            ));
        }
        if let Some(existing) = records
            .iter()
            .find(|record| record.operation_id == operation || record.call_id == call_id)
        {
            if existing.call_id != call_id
                || existing.primary_event_id != primary_id
                || !same(&existing.resolution, &resolution)?
                || existing.evidence != evidence
            {
                return Err(problem(
                    "verification conflicts with an immutable operator conclusion",
                ));
            }
            let existing = self
                .db(move |store| {
                    store.record_verification(
                        session, operation, call_id, primary_id, resolution, &evidence,
                    )
                })
                .await?;
            self.finish_recorded_verifications(session).await?;
            if expected_primary.is_some() {
                return self
                    .acknowledgement_receipt(operation, &existing, true)
                    .await;
            }
            return Ok(
                json!({"verification":existing,"already_recorded":true,"state":self.state_window(session).await?}),
            );
        }
        let guard = self.begin_management(session, operation).await?;
        {
            let c = self.lock();
            let state = c
                .sessions
                .get(&session)
                .filter(|state| state.is_active())
                .ok_or_else(|| problem("restore this session before recording verification"))?;
            // A stale concurrent acknowledgement must not pause an already
            // resolved session after another client has resumed it.
            if expected_primary.is_some() && !state.controls.needs_review {
                return Err(problem("no unknown result still needs acknowledgement"));
            }
        }
        if expected_primary.is_some() {
            // Management already excludes a foreground owner. Persist the pause
            // needed by the verification fence without draining independent jobs.
            self.flag(session, ControlFlag::UserStopped).await?;
        } else {
            self.stop(session, StopMode::Immediate).await?;
        }
        let (record, already_recorded) = self
            .db(move |store| {
                // Another confirmation may have committed after the history
                // read above. Classify replay/alias with the same storage lock
                // as the write, not from the earlier observation.
                let replay = expected_primary.is_some()
                    && store.verification_status(session, operation)?.is_some();
                let record = store.record_verification(
                    session, operation, call_id, primary_id, resolution, &evidence,
                )?;
                let alias = expected_primary.is_some() && record.operation_id != operation;
                Ok((record, replay || alias))
            })
            .await?;
        if !already_recorded {
            self.publish_management_event(session, record.event_id)
                .await?;
        }
        self.clear_verified_review(session).await?;
        drop(guard);
        if expected_primary.is_some() {
            // Also invalidate after releasing the fence: the audit event may
            // have reached another tab while management was still pending.
            self.emit("session.state", json!({"session_id":session}));
            return self
                .acknowledgement_receipt(operation, &record, already_recorded)
                .await;
        }
        let state = self.state_window(session).await?;
        self.emit("session.state", state.clone());
        Ok(json!({"verification":record,"state":state,"requires_resume":true}))
    }
    pub(super) async fn finish_recorded_verifications(
        self: &Arc<Self>,
        session: Uuid,
    ) -> Result<(), RpcError> {
        let eligible = {
            let c = self.lock();
            c.sessions.get(&session).is_some_and(|state| {
                state.controls.needs_review
                    && state.controls.user_stopped
                    && state.owner.is_none()
                    && state.management.is_none()
                    && !state.control_pending
                    && state.is_active()
            })
        };
        if !eligible {
            return Ok(());
        }
        let (calls, records) = self.unknown_calls(session).await?;
        if records.is_empty()
            || calls.is_empty()
            || calls.iter().any(|call| call.verification.is_none())
        {
            return Ok(());
        }
        let guard = self.begin_management(session, Uuid::new_v4()).await?;
        self.clear_verified_review(session).await?;
        drop(guard);
        Ok(())
    }
    async fn clear_verified_review(&self, session: Uuid) -> Result<(), RpcError> {
        if self.is_poisoned() {
            return Err(RpcError::new(
                NOT_READY,
                "storage requires restart and recovery",
            ));
        }
        let (calls, records) = self.unknown_calls(session).await?;
        if records.is_empty()
            || calls.is_empty()
            || calls.iter().any(|call| call.verification.is_none())
        {
            return Ok(());
        }
        let snapshot = {
            let mut c = self.lock();
            let state = c
                .sessions
                .get_mut(&session)
                .ok_or_else(|| problem("session not loaded"))?;
            if self.is_poisoned()
                || state.owner.is_some()
                || state.management.is_none()
                || !state.controls.user_stopped
                || !state.is_active()
            {
                return Err(problem("verification closing fence was revoked"));
            }
            if !state.controls.needs_review {
                return Ok(());
            }
            state.controls.needs_review = false;
            state.control_snapshot()?
        };
        let revision = snapshot.revision;
        self.persist_controls(session, snapshot).await?;
        self.append(session,"audit.note",json!({"type":"operator_verification_controls_closed","revision":revision,
            "call_ids":calls.iter().map(|call|call.slot.call_id).collect::<Vec<_>>(),"requires_resume":true})).await?;
        let mut c = self.lock();
        if let Some(state) = c.sessions.get_mut(&session)
            && state.revision == revision
        {
            state.control_pending = false;
        }
        drop(c);
        self.changed.notify_waiters();
        Ok(())
    }
}
