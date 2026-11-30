//! Runtime controls responsibilities.
use super::state::ControlRollback;
use super::*;
use crate::{
    document_uploads::{self, DocumentUploadSource},
    image_uploads::{self, ClaimResult},
    images::{self, InputImageSource, LoadedImage},
    journal::InputRecord,
    storage::AttachmentPersistError,
};

fn apply_background_stop_projection(state: &mut Value, drained: bool) {
    state["background_jobs_drained"] = json!(drained);
    state["background_jobs_stop_timed_out"] = json!(!drained);
}

#[derive(Clone, Copy)]
enum ResumeSource {
    Operator,
    TeamMessage(Uuid),
    ContextInput(Uuid),
}

pub(super) fn context_gate_reason(reason: &str) -> bool {
    matches!(
        reason,
        "context_window_exceeded" | "context_input_budget_exceeded" | "l2_summary_insufficient"
    )
}

/// An automatic message wake must not admit new work while Stop can still
/// sweep and cancel jobs. Manual resume and question operations are unchanged.
struct StopJobDrain<'a> {
    runtime: &'a RuntimeService,
    session: Uuid,
}

impl Drop for StopJobDrain<'_> {
    fn drop(&mut self) {
        if let Some(s) = self.runtime.lock().sessions.get_mut(&self.session) {
            s.stop_drains -= 1;
        }
        self.runtime.changed.notify_waiters();
    }
}

impl RuntimeService {
    pub async fn submit(
        self: &Arc<Self>,
        session: Uuid,
        operation: Uuid,
        text: String,
    ) -> Result<Value, RpcError> {
        self.submit_with_images(session, operation, text, Vec::new())
            .await
    }

    pub(crate) async fn submit_with_images(
        self: &Arc<Self>,
        session: Uuid,
        operation: Uuid,
        text: String,
        images: Vec<images::ImageSource>,
    ) -> Result<Value, RpcError> {
        self.submit_image_sources(
            session,
            operation,
            text,
            images.into_iter().map(InputImageSource::from).collect(),
            None,
        )
        .await
    }

    async fn existing_submitted_input(
        &self,
        session: Uuid,
        operation: Uuid,
        text: &str,
        sources: &[InputImageSource],
        documents: &[DocumentUploadSource],
    ) -> Result<Option<(InputRecord, bool)>, RpcError> {
        let text = text.to_owned();
        let sources = sources.to_vec();
        let documents = documents.to_vec();
        self.db(move |store| {
            let Some(record) =
                store.existing_attachment_input(session, operation, &text, &sources, &documents)?
            else {
                return Ok(None);
            };
            let active = store.session_metadata(session)?.lifecycle == SessionLifecycle::Active;
            Ok(Some((record, active)))
        })
        .await
    }

    async fn submitted_input_reply(
        self: &Arc<Self>,
        session: Uuid,
        record: InputRecord,
        active: bool,
    ) -> Result<Value, RpcError> {
        let queued = record.consumed_by.is_none();
        if active
            && queued
            && self.workspace_gate.is_active()
            && !self.closing.load(Ordering::SeqCst)
            && !self.is_poisoned()
        {
            self.cancel_unsettled_wakes(session, "pending_user_input")
                .await?;
            if record.origin == crate::journal::InputOrigin::User {
                self.wake_context_blocked_by_input(session, record.id)
                    .await?;
            }
            self.kick(session);
        }
        Ok(json!({"session_id":session,"input":record,"queued":queued}))
    }

    pub(crate) async fn submit_image_sources(
        self: &Arc<Self>,
        session: Uuid,
        operation: Uuid,
        text: String,
        sources: Vec<InputImageSource>,
        owner: Option<image_uploads::Owner>,
    ) -> Result<Value, RpcError> {
        self.submit_attachment_sources(session, operation, text, sources, Vec::new(), owner)
            .await
    }

    pub(crate) fn document_upload_limit(&self) -> Option<usize> {
        self.tools
            .document_upload_limit()
            .map(|limit| limit.min(document_uploads::MAX_BYTES))
            .filter(|limit| *limit > 0)
    }

    pub(crate) fn document_upload_validator(
        &self,
    ) -> Result<(Arc<ToolHost>, crate::workspace_gate::WorkspaceLease), RpcError> {
        if self.document_upload_limit().is_none() {
            return Err(document_uploads::unavailable());
        }
        Ok((self.tools.clone(), self.workspace_gate.execute()?))
    }

    pub(crate) async fn submit_attachment_sources(
        self: &Arc<Self>,
        session: Uuid,
        operation: Uuid,
        text: String,
        sources: Vec<InputImageSource>,
        documents: Vec<DocumentUploadSource>,
        owner: Option<image_uploads::Owner>,
    ) -> Result<Value, RpcError> {
        let has_documents = !documents.is_empty();
        let has_uploads = has_documents
            || sources
                .iter()
                .any(|source| matches!(source, InputImageSource::Upload(_)));
        let invalid = move |error: RpcError| {
            if has_uploads && error.code == -32602 {
                image_uploads::submit_rejected(error)
            } else {
                error
            }
        };
        images::validate_input_sources(&sources)
            .map_err(RpcError::invalid_params)
            .map_err(invalid)?;
        document_uploads::validate_sources(&documents).map_err(RpcError::invalid_params)?;

        // A known storage failure is a readiness rejection at submission.
        // Reserve db()'s runtime poison transition for a new storage failure.
        if self.is_poisoned() {
            return Err(RpcError::new(
                NOT_READY,
                "runtime is closing or requires recovery",
            ));
        }

        // Accepted operations are independent of the ephemeral grant and the
        // current model or lifecycle. Check before touching either.
        if let Some((record, active)) = self
            .existing_submitted_input(session, operation, &text, &sources, &documents)
            .await
            .map_err(invalid)?
        {
            return self.submitted_input_reply(session, record, active).await;
        }
        let submit_lease = if has_uploads {
            let owner = owner.as_ref().ok_or_else(|| {
                if has_documents {
                    document_uploads::unavailable()
                } else {
                    image_uploads::unavailable()
                }
            })?;
            let lease = owner.reserve_submit(session, operation)?;
            // An earlier owner may have committed after the first lookup.
            if let Some((record, active)) = self
                .existing_submitted_input(session, operation, &text, &sources, &documents)
                .await
                .map_err(invalid)?
            {
                return self.submitted_input_reply(session, record, active).await;
            }
            Some(lease)
        } else {
            None
        };

        let workspace = self.workspace_gate.execute()?;
        self.live_settings().validate()?;
        self.live_prompts().validate()?;
        if self.closing.load(Ordering::SeqCst) || self.is_poisoned() {
            return Err(RpcError::new(
                NOT_READY,
                "runtime is closing or requires recovery",
            ));
        }
        self.hydrate(session).await?;
        let model = self.bind_session_model(session).await?;
        if sources.is_empty() && !has_documents {
            let record = self
                .db(move |store| {
                    let _workspace = workspace;
                    store.enqueue_input(session, operation, &text)
                })
                .await?;
            return self.submitted_input_reply(session, record, true).await;
        }
        if !sources.is_empty() && !model.config.vision_enabled {
            return Err(invalid(RpcError::invalid_params(
                "selected model has not activated image input",
            )));
        }
        let tools = self.tools.clone();
        let path_sources = sources.clone();
        let (workspace, submit_lease, paths) = tokio::task::spawn_blocking(move || {
            // Both leases belong to the blocking read even if its waiter is dropped.
            let leases = (workspace, submit_lease);
            #[cfg(test)]
            image_submit_worker_pause::wait(session, image_submit_worker_pause::Stage::Paths);
            let paths = path_sources
                .into_iter()
                .map(|source| {
                    let InputImageSource::Workspace(path) = &source else {
                        return Ok(None);
                    };
                    let bytes = tools.read_image_source(path).map_err(|error| {
                        let rejected = RpcError::invalid_params(error.code);
                        if matches!(
                            error.code,
                            "filesystem_error" | "handle_location_unavailable" | "conflict"
                        ) {
                            rejected
                        } else {
                            invalid(rejected)
                        }
                    })?;
                    let info = images::inspect(&bytes)
                        .map_err(RpcError::invalid_params)
                        .map_err(invalid)?;
                    Ok(Some(LoadedImage {
                        source,
                        bytes: Arc::new(bytes),
                        info,
                    }))
                })
                .collect::<Result<Vec<_>, RpcError>>()?;
            Ok::<_, RpcError>((leases.0, leases.1, paths))
        })
        .await
        .map_err(|_| problem("image input worker failed"))??;

        if self.closing.load(Ordering::SeqCst) || self.is_poisoned() {
            return Err(RpcError::new(
                NOT_READY,
                "runtime is closing or requires recovery",
            ));
        }
        let selected = model.selection;
        if !sources.is_empty() && !self.registry().resolve(&selected)?.config.vision_enabled {
            return Err(invalid(RpcError::invalid_params(
                "selected model has not activated image input",
            )));
        }
        let (record, active) = self
            .db(move |store| {
                // Both leases remain with the worker through SQLite settlement.
                let _workspace = workspace;
                let _submit_lease = submit_lease;
                #[cfg(test)]
                image_submit_worker_pause::wait(session, image_submit_worker_pause::Stage::Commit);
                if let Some(record) = store
                    .existing_attachment_input(session, operation, &text, &sources, &documents)
                    .map_err(invalid)?
                {
                    let active =
                        store.session_metadata(session)?.lifecycle == SessionLifecycle::Active;
                    return Ok((record, active));
                }
                if store.session_metadata(session)?.selection.as_ref() != Some(&selected) {
                    let error =
                        RpcError::invalid_params("selected model changed before attachment input");
                    return Err(if has_documents {
                        document_uploads::submit_rejected(error)
                    } else {
                        invalid(error)
                    });
                }
                if has_documents {
                    store.check_first_document_contract(session)?;
                }

                let prepare =
                    |images: &[LoadedImage], documents: &[document_uploads::LoadedDocument]| {
                        store
                            .prepare_loaded_attachment_input(
                                session, operation, &text, images, documents,
                            )
                            .map_err(invalid)
                    };
                let record = if let Some(owner) = owner {
                    let (prepared, images, documents, mut claim) = owner
                        .prepare_claim(session, operation, sources, paths, documents, prepare)
                        .map_err(|error| {
                            if has_documents
                                && error.data.as_ref().is_some_and(|data| {
                                    data["code"] == "document_upload_unavailable"
                                })
                            {
                                // Store and this operation's reservation exclude
                                // a concurrent acceptance of this submission.
                                document_uploads::submit_rejected(error)
                            } else {
                                error
                            }
                        })?;
                    match store.persist_loaded_attachment_input(prepared, &images, &documents) {
                        Ok(record) => {
                            claim.settle(ClaimResult::Committed);
                            record
                        }
                        Err(AttachmentPersistError::DefiniteRejected(error)) => {
                            claim.settle(ClaimResult::DefiniteRejected);
                            return Err(error);
                        }
                        Err(AttachmentPersistError::Indeterminate(error)) => return Err(error),
                    }
                } else {
                    let images = paths.into_iter().flatten().collect::<Vec<_>>();
                    let prepared = prepare(&images, &[])?;
                    store
                        .persist_loaded_attachment_input(prepared, &images, &[])
                        .map_err(AttachmentPersistError::into_rpc)?
                };
                Ok((record, true))
            })
            .await?;
        self.submitted_input_reply(session, record, active).await
    }

    pub async fn stop(self: &Arc<Self>, session: Uuid, mode: StopMode) -> Result<Value, RpcError> {
        let _workspace = self.workspace_gate.observe()?;
        let question_gate = self.question_gate(session).await?;
        let _question_guard = question_gate.lock().await;
        let (snapshot, mode, step, source, previous) = {
            let mut c = self.lock();
            let s = c.sessions.entry(session).or_default();
            let previous = s.control_state();
            s.controls.user_stopped = true;
            s.goal_armed = None;
            let mode = if s.stop == Some(StopMode::Immediate) {
                StopMode::Immediate
            } else {
                mode
            };
            s.stop = Some(mode);
            s.stop_after = s.owner.as_ref().and_then(|o| o.step);
            if mode == StopMode::Immediate
                && let Some(o) = &s.owner
            {
                o.cancel.cancel();
            }
            let source = if s.management.is_some() {
                "session.management"
            } else {
                "session.stop"
            };
            match s.control_snapshot() {
                Ok(snapshot) => (snapshot, mode, s.stop_after, source, previous),
                Err(error) => {
                    // Nothing was durable yet; undo the fence without dropping a
                    // locking guard while the coordinator lock is still held.
                    s.restore_control_state(previous);
                    return Err(error);
                }
            }
        };
        let revision = snapshot.revision;
        // The guard is created only once the coordinator lock is released: its
        // Drop re-acquires the lock and must never run re-entrantly.
        let mut rollback = ControlRollback::new(self, session, previous, revision);
        self.changed.notify_waiters();
        // Journal evidence first. A rejected append leaves both durable stores
        // at the previous revision, so the rollback guard can undo the entire
        // reservation instead of leaking a permanent control_pending fence.
        self.append(
            session,
            "control.stop",
            json!({"mode":mode,"stop_after_step_id":step,"revision":revision,"source":source,
            "operation_id":Uuid::new_v4(),"generation":self.generation}),
        )
        .await?;
        // The append is durable; a later failure is an indeterminate poison that
        // requires restart/recovery, so the reservation must not be undone.
        rollback.disarm();
        self.persist_controls(session, snapshot).await?;
        let jobs = self.jobs();
        let job_drain = jobs.as_ref().map(|jobs| {
            jobs.begin_session_stop(session, mode == StopMode::Immediate);
            self.lock().sessions.entry(session).or_default().stop_drains += 1;
            StopJobDrain {
                runtime: self,
                session,
            }
        });
        {
            let mut c = self.lock();
            let s = c.sessions.get_mut(&session).unwrap();
            if s.revision == revision {
                s.control_pending = false;
            }
        }
        self.changed.notify_waiters();
        // Durable stop first, then wake cancellation: the historical reason stays
        // `user_stopped` so a wake claimed at this exact boundary is audited as a
        // stop rather than a generic cancellation.
        self.cancel_unsettled_wakes(session, "user_stopped").await?;
        // Destructive side effects run only once the stop is durable: a rejected
        // control write must not cancel background jobs or KB organization work.
        self.cancel_kb_organizations(Some(session));
        // Answer/cancel only needs the stopped control snapshot, not the
        // potentially 30-second background-job drain below.
        drop(_question_guard);
        let background_jobs_drained = match jobs {
            Some(jobs) => {
                jobs.cancel_session(session, mode == StopMode::Immediate)
                    .await?
            }
            None => true,
        };
        drop(job_drain);
        let mut state = self.state_window(session).await?;
        apply_background_stop_projection(&mut state, background_jobs_drained);
        self.emit("session.state", state.clone());
        Ok(state)
    }

    /// Does this resume have no user boundary for the next Anthropic thinking
    /// request? A stop followed by resume without queued input leaves the last
    /// effective message an assistant reply; Anthropic thinking forbids an
    /// assistant prefill, so building that request fails with
    /// `continuation_requires_user_boundary` and the run would report the
    /// misleading continuation-incompatible outcome. Reject only when the next
    /// request provably has no boundary: any queued input, plan occurrence,
    /// goal round, progress selection, due periodic notice, pending help
    /// reminder or unreadable/incompatible state keeps the existing resume behavior.
    async fn resume_requires_new_user_input(&self, session: Uuid) -> bool {
        if self
            .lock()
            .sessions
            .get(&session)
            .is_some_and(|state| state.goal_armed.is_some())
        {
            return false;
        }
        let Ok(metadata) = self.db(move |store| store.session_metadata(session)).await else {
            return false;
        };
        let Some(selection) = metadata.selection.as_ref() else {
            return false;
        };
        let Ok(model) = self
            .registry()
            .catalog()
            .resolve_with_thinking(selection, metadata.thinking_level.as_deref())
        else {
            return false;
        };
        if model.config.profile != crate::providers::chat::Profile::AnthropicMessages
            || model.config.anthropic_thinking.is_none()
        {
            return false;
        }
        // One second of slack so a clock notice staged moments after this check
        // still counts as a boundary instead of a rejected resume.
        let sampled_at = (chrono::Utc::now() + chrono::Duration::seconds(1)).to_rfc3339();
        let settings = self
            .live_settings()
            .with_reminders(self.sample_workbench_settings().await.reminders);
        let checkpoint_boundary = (model.capabilities.tools
            && !self.session_team_read_only(session))
        .then_some(crate::progress::CheckpointBoundary::NextRound);
        let Ok((pending_empty, injectable)) = self
            .db(move |store| {
                if !store.pending_inputs(session)?.is_empty() {
                    return Ok((false, false));
                }
                let plan = store.plan(session)?;
                let actionable_plan = crate::team::plan_actionable(&plan.items);
                // Continuation freezes the progress selection at every main
                // boundary; an existing selection injects a user message even
                // when it is disabled. A due clock or progress notice also
                // supplies a user boundary, including the run resume will start.
                let boundary = store.main_boundary_progress_and_clock(
                    session,
                    sampled_at.clone(),
                    true,
                    &sampled_at,
                    &settings,
                    checkpoint_boundary,
                )?;
                Ok((
                    true,
                    actionable_plan
                        || boundary.progress.is_some()
                        || boundary.clock_due
                        || boundary.checkpoint.is_some(),
                ))
            })
            .await
        else {
            return false;
        };
        if !pending_empty || injectable {
            return false;
        }
        let (failures, reminded) = self.lock().sessions.get(&session).map_or((0, 0), |state| {
            (state.failures, state.help_reminded_failures)
        });
        if crate::failure_reminder::eligible(
            failures,
            reminded,
            self.live_settings().tool_failure_help_threshold,
        ) {
            return false;
        }
        let Ok((_, messages, _)) = self.main_view(session, None).await else {
            return false;
        };
        messages.last().is_some_and(|last| {
            last["role"] == "assistant"
                && last
                    .get("tool_calls")
                    .and_then(Value::as_array)
                    .is_none_or(|calls| calls.is_empty())
        })
    }

    fn eligible_context_retry(s: &state::Session, from_input: bool) -> bool {
        s.hydrated
            && s.is_active()
            && s.controls.budget_exhausted
            && !s.controls.needs_review
            && s.owner.is_none()
            && s.management.is_none()
            && !s.control_pending
            && (!from_input || (!s.controls.user_stopped && s.stop_drains == 0))
    }

    async fn context_retry_revision(
        &self,
        session: Uuid,
        fresh_input: Option<Uuid>,
    ) -> Result<Option<u64>, RpcError> {
        let revision = self
            .lock()
            .sessions
            .get(&session)
            .filter(|s| Self::eligible_context_retry(s, fresh_input.is_some()))
            .map(|s| s.revision);
        let Some(revision) = revision else {
            return Ok(None);
        };
        let settings = self.live_settings().compaction;
        if !self.available() || !settings.enabled || !(settings.l1_enabled || settings.l2_enabled) {
            return Ok(None);
        }
        let reason = self
            .db(move |store| store.context_retry_run_reason(session, fresh_input))
            .await?;
        Ok(reason
            .as_deref()
            .is_some_and(context_gate_reason)
            .then_some(revision))
    }

    /// A direct input is permission to try a new context plan, not to bypass
    /// an explicit Stop, an unknown tool result or a non-context budget stop.
    pub(super) async fn wake_context_blocked_by_input(
        self: &Arc<Self>,
        session: Uuid,
        input: Uuid,
    ) -> Result<(), RpcError> {
        let Some(revision) = self.context_retry_revision(session, Some(input)).await? else {
            return Ok(());
        };
        let Ok(_workspace) = self.workspace_gate.execute() else {
            return Ok(());
        };
        let gate = self.question_gate(session).await?;
        let _guard = gate.lock().await;
        let (snapshot, previous) = {
            let mut c = self.lock();
            let Some(s) = c
                .sessions
                .get_mut(&session)
                .filter(|s| s.revision == revision && Self::eligible_context_retry(s, true))
            else {
                return Ok(());
            };
            let previous = s.control_state();
            s.controls.budget_exhausted = false;
            match s.control_snapshot() {
                Ok(snapshot) => (snapshot, previous),
                Err(error) => {
                    s.restore_control_state(previous);
                    return Err(error);
                }
            }
        };
        self.commit_resume(
            session,
            snapshot,
            previous,
            true,
            ResumeSource::ContextInput(input),
        )
        .await
    }

    pub async fn resume(
        self: &Arc<Self>,
        session: Uuid,
        reset_budget: bool,
    ) -> Result<Value, RpcError> {
        let _workspace = self.workspace_gate.execute()?;
        self.hydrate(session).await?;
        self.finish_recorded_verifications(session).await?;
        // The canonical resume preconditions keep their own errors; only run
        // the Anthropic-thinking boundary probe when the resume block below
        // would otherwise proceed.
        let resumable = {
            let c = self.lock();
            c.sessions.get(&session).is_some_and(|s| {
                s.is_active()
                    && s.management.is_none()
                    && !s.controls.needs_review
                    && s.owner.is_none()
                    && !s.control_pending
            })
        };
        if resumable && self.resume_requires_new_user_input(session).await {
            // Accurate, user-visible cause for the stop→resume-without-input
            // case. No fake user message, no request and no billing happen.
            return Err(
                problem("Anthropic 思考续接要求新的用户消息；请先发送一条输入再恢复").with_data(
                    json!({
                        "reason":"provider_continuation_requires_user_message",
                        "provider_code":"continuation_requires_user_boundary",
                        "provider_kind":"unsupported",
                        "phase":"request_build"
                    }),
                ),
            );
        }
        let context_retry = if resumable && !reset_budget {
            self.context_retry_revision(session, None).await?
        } else {
            None
        };
        let (snapshot, previous, reset_budget) = {
            let mut c = self.lock();
            let s = c.sessions.get_mut(&session).unwrap();
            if !s.is_active() {
                return Err(problem("restore this session before resuming"));
            }
            if s.management.is_some() {
                return Err(RpcError::new(BUSY, "session management is in progress"));
            }
            if s.controls.needs_review {
                return Err(problem(
                    "unknown effects require verification; resume cannot clear needs_review",
                ));
            }
            if s.owner.is_some() || s.control_pending {
                return Err(RpcError::new(
                    BUSY,
                    "wait for the current turn/control operation to finish",
                ));
            }
            let previous = s.control_state();
            let reset_budget = reset_budget || context_retry == Some(s.revision);
            s.controls.user_stopped = false;
            if reset_budget {
                s.controls.budget_exhausted = false;
            }
            match s.control_snapshot() {
                Ok(snapshot) => (snapshot, previous, reset_budget),
                Err(error) => {
                    s.restore_control_state(previous);
                    return Err(error);
                }
            }
        };
        self.commit_resume(
            session,
            snapshot,
            previous,
            reset_budget,
            ResumeSource::Operator,
        )
        .await?;
        self.state_window(session).await
    }

    /// Complete the same journal-first control operation for operator resume
    /// and message-authorized wake. Only the operator can request a bare continuation.
    async fn commit_resume(
        self: &Arc<Self>,
        session: Uuid,
        snapshot: VersionedControls,
        previous: state::ControlState,
        reset_budget: bool,
        source: ResumeSource,
    ) -> Result<(), RpcError> {
        let revision = snapshot.revision;
        // Same contract as stop: never create the locking guard under the lock.
        let mut rollback = ControlRollback::new(self, session, previous, revision);
        // Journal evidence first, exactly like stop: a rejected append must not
        // leave the SQL revision or the process-local reservation published.
        let mut evidence =
            json!({"reset_budget":reset_budget,"revision":revision,"operation_id":Uuid::new_v4()});
        match source {
            ResumeSource::Operator => {}
            ResumeSource::TeamMessage(message_id) => {
                evidence["team_message_id"] = json!(message_id)
            }
            ResumeSource::ContextInput(input) => evidence["context_retry_input_id"] = json!(input),
        }
        self.append(session, "control.resume", evidence).await?;
        rollback.disarm();
        self.persist_controls(session, snapshot).await?;
        {
            let mut c = self.lock();
            if let Some(s) = c.sessions.get_mut(&session)
                && s.revision == revision
            {
                s.stop = None;
                s.stop_after = None;
                s.control_pending = false;
                s.continue_requested = matches!(source, ResumeSource::Operator);
            }
        }
        match source {
            ResumeSource::Operator => self.cancel_unsettled_wakes(session, "user_resume").await?,
            // This resume did not come through the Core RPC that normally
            // rechecks members after the session stop gate clears.
            ResumeSource::TeamMessage(_) => self.notify_member_inbox(session),
            // A direct input already cancelled pending wakes. This retry does
            // not change the session's explicit stop or job policy.
            ResumeSource::ContextInput(_) => {}
        }
        if !matches!(source, ResumeSource::ContextInput(_))
            && let Some(jobs) = self.jobs()
        {
            jobs.resume_session(session);
        }
        self.changed.notify_waiters();
        if !matches!(source, ResumeSource::ContextInput(_)) {
            self.kick(session);
        }
        Ok(())
    }

    fn eligible_for_team_message_wake(s: &state::Session) -> bool {
        s.hydrated
            && s.is_active()
            && s.management.is_none()
            && s.controls.user_stopped
            && !s.controls.budget_exhausted
            && !s.controls.needs_review
    }

    fn team_message_wake_idle(s: &state::Session) -> bool {
        s.owner.is_none() && !s.control_pending && s.stop_drains == 0
    }

    pub(super) async fn wake_stopped_team_leader(
        self: &Arc<Self>,
        session: Uuid,
    ) -> Result<(), RpcError> {
        if !self.available() {
            return Ok(());
        }
        let Some((revision, busy)) = self
            .lock()
            .sessions
            .get(&session)
            .filter(|s| Self::eligible_for_team_message_wake(s))
            .map(|s| (s.revision, !Self::team_message_wake_idle(s)))
        else {
            return Ok(());
        };
        if busy {
            // Only retain a waiter for a durable authorization. Pin it to that
            // revision: a later Stop must be woken by its own notification.
            if self
                .db(move |store| store.stopped_team_leader_wake(session, revision))
                .await?
                .is_some()
            {
                let runtime = self.clone();
                // Track the deferred boundary like activation work so drain
                // cannot return between old-owner cleanup and the new kick.
                self.leaders.fetch_add(1, Ordering::SeqCst);
                let tracked = ActivationSweep(self.clone());
                tokio::spawn(async move {
                    let _tracked = tracked;
                    if let Err(error) = runtime.finish_team_message_wake(session, revision).await {
                        log::warn!("deferred team message wake failed for {session}: {error}");
                    }
                });
            }
            return Ok(());
        }
        self.finish_team_message_wake(session, revision).await
    }

    async fn finish_team_message_wake(
        self: &Arc<Self>,
        session: Uuid,
        stop_revision: u64,
    ) -> Result<(), RpcError> {
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if !self.available() {
                return Ok(());
            }
            let ready = {
                let c = self.lock();
                let Some(s) = c.sessions.get(&session).filter(|s| {
                    Self::eligible_for_team_message_wake(s) && s.revision == stop_revision
                }) else {
                    return Ok(());
                };
                Self::team_message_wake_idle(s)
            };
            if ready {
                break;
            }
            changed.await;
        }

        // Stop and flag share this gate. Do not hold it while waiting on the
        // old owner: owner cleanup itself can raise a control flag.
        let _workspace = self.workspace_gate.execute()?;
        let gate = self.question_gate(session).await?;
        let _guard = gate.lock().await;
        let Some(message_id) = self
            .db(move |store| {
                let proof = store.stopped_team_leader_wake(session, stop_revision)?;
                if proof.is_none() {
                    return Ok(None);
                }
                // Other pauses also use user_stopped (for example operator
                // verification or an automation flag). Only explicit Stop at
                // this exact SQL revision authorizes message-driven resume.
                let explicit_stop = all_events(store, session)?.iter().rev().any(|event| {
                    event.kind == "control.stop"
                        && event.payload["revision"].as_u64() == Some(stop_revision)
                        && event.payload["source"] == "session.stop"
                });
                Ok(proof.filter(|_| explicit_stop))
            })
            .await?
        else {
            return Ok(());
        };
        if !self.available() {
            return Ok(());
        }
        let (snapshot, previous) = {
            let mut c = self.lock();
            let Some(s) = c.sessions.get_mut(&session).filter(|s| {
                Self::eligible_for_team_message_wake(s)
                    && s.revision == stop_revision
                    && Self::team_message_wake_idle(s)
            }) else {
                return Ok(());
            };
            let previous = s.control_state();
            s.controls.user_stopped = false;
            match s.control_snapshot() {
                Ok(snapshot) => (snapshot, previous),
                Err(error) => {
                    s.restore_control_state(previous);
                    return Err(error);
                }
            }
        };
        self.commit_resume(
            session,
            snapshot,
            previous,
            false,
            ResumeSource::TeamMessage(message_id),
        )
        .await
    }

    pub(super) async fn flag(&self, session: Uuid, flag: ControlFlag) -> Result<(), RpcError> {
        let question_gate = self.question_gate(session).await?;
        let _question_guard = question_gate.lock().await;
        let snapshot = {
            let mut c = self.lock();
            let s = c.sessions.entry(session).or_default();
            let previous = s.control_state();
            match flag {
                ControlFlag::UserStopped => s.controls.user_stopped = true,
                ControlFlag::BudgetExhausted => s.controls.budget_exhausted = true,
                ControlFlag::NeedsReview => s.controls.needs_review = true,
            }
            s.goal_armed = None;
            if let Some(o) = &s.owner {
                o.cancel.cancel();
            }
            match s.control_snapshot() {
                Ok(snapshot) => snapshot,
                Err(error) => {
                    // control_snapshot sets control_pending before it can fail
                    // (revision exhaustion); never leak that fence.
                    s.restore_control_state(previous);
                    return Err(error);
                }
            }
        };
        let revision = snapshot.revision;
        self.changed.notify_waiters();
        // Flags have no journal evidence; the SQL snapshot is their only durable
        // record. A failure here already poisons the runtime, so the reservation
        // keeps its fail-closed control_pending fence instead of guessing.
        self.persist_controls(session, snapshot).await?;
        {
            let mut c = self.lock();
            let s = c.sessions.get_mut(&session).unwrap();
            if s.revision == revision {
                s.control_pending = false;
            }
        }
        self.changed.notify_waiters();
        Ok(())
    }
}

#[cfg(test)]
mod background_stop_projection_tests {
    use super::*;

    #[test]
    fn background_stop_timeout_projection_is_explicit() {
        let mut state = json!({"marker":1});
        apply_background_stop_projection(&mut state, false);
        assert_eq!(
            state,
            json!({"marker":1,"background_jobs_drained":false,
            "background_jobs_stop_timed_out":true})
        );
        apply_background_stop_projection(&mut state, true);
        assert_eq!(
            state,
            json!({"marker":1,"background_jobs_drained":true,
            "background_jobs_stop_timed_out":false})
        );
    }
}

#[cfg(test)]
pub(super) mod image_submit_worker_pause {
    use std::{
        collections::BTreeMap,
        sync::{Mutex, mpsc},
    };
    use tokio::sync::oneshot;
    use uuid::Uuid;

    #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
    pub(crate) enum Stage {
        Paths,
        Commit,
    }

    struct Gate {
        entered: oneshot::Sender<()>,
        release: mpsc::Receiver<()>,
    }

    static GATES: Mutex<BTreeMap<(Uuid, Stage), Gate>> = Mutex::new(BTreeMap::new());

    pub(crate) fn install(
        session: Uuid,
        stage: Stage,
    ) -> (oneshot::Receiver<()>, mpsc::Sender<()>) {
        let (entered, reached) = oneshot::channel();
        let (allow, release) = mpsc::channel();
        assert!(
            GATES
                .lock()
                .unwrap()
                .insert((session, stage), Gate { entered, release })
                .is_none()
        );
        (reached, allow)
    }

    pub(super) fn wait(session: Uuid, stage: Stage) {
        let gate = GATES.lock().unwrap().remove(&(session, stage));
        if let Some(gate) = gate {
            let _ = gate.entered.send(());
            let _ = gate.release.recv_timeout(std::time::Duration::from_secs(5));
        }
    }
}
