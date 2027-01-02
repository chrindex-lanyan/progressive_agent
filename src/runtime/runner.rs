//! One admitted run owns the model/tool loop; journal facts never grant execution.
use super::*;

impl RuntimeService {
    pub(super) fn available(&self) -> bool {
        self.workspace_gate.is_active() && self.service_available()
    }

    pub(super) fn service_available(&self) -> bool {
        self.ready.load(Ordering::SeqCst)
            && !self.closing.load(Ordering::SeqCst)
            && !self.is_poisoned()
            && self.live_prompts().validate().is_ok()
    }

    pub(super) fn kick(self: &Arc<Self>, session: Uuid) {
        let _ = self.kick_with_auto_continue(session, false);
    }

    pub(super) fn kick_with_auto_continue(
        self: &Arc<Self>,
        session: Uuid,
        auto_continue: bool,
    ) -> bool {
        self.start_owner(session, auto_continue, false)
    }

    pub(super) fn start_manual_compaction(self: &Arc<Self>, session: Uuid) -> bool {
        self.start_owner(session, false, true)
    }

    fn start_owner(
        self: &Arc<Self>,
        session: Uuid,
        auto_continue: bool,
        compact_only: bool,
    ) -> bool {
        if !self.available() {
            return false;
        }
        let Ok(workspace_lease) = self.workspace_gate.execute() else {
            return false;
        };
        let run = Uuid::new_v4();
        {
            let mut c = self.lock();
            let s = c.sessions.entry(session).or_default();
            if compact_only && s.manual_compact != ManualCompact::Queued {
                return false;
            }
            if let ManualCompact::Standalone { wake, .. } = &mut s.manual_compact {
                // A submit racing the summary must still get its own turn.
                if !s.controls.user_stopped {
                    *wake = true;
                }
                return false;
            }
            if !s.hydrated
                || s.owner.is_some()
                || s.control_pending
                || s.management.is_some()
                || !s.is_active()
                || (s.controls.user_stopped && !compact_only)
                || (s.controls.budget_exhausted && !compact_only)
                || s.controls.needs_review
            {
                return false;
            }
            if auto_continue
                && (s.auto_continue.status != state::AutoContinueStatus::Active
                    || s.team_read_only
                    || s.noninteractive
                    || s.auto_continue.rounds_used >= s.auto_continue.max_rounds)
            {
                return false;
            }
            if compact_only {
                s.manual_compact = ManualCompact::Standalone {
                    wake: false,
                    retry_input: None,
                };
            } else {
                s.repeat_tool = None;
                s.pending_repeat_reminders.clear();
                s.auto_continue_yielded_to_team = false;
            }
            s.owner = Some(Owner {
                _workspace: workspace_lease,
                run,
                generation: self.generation,
                step: None,
                frozen_model: None,
                cancel: CancellationToken::new(),
                steps: 0,
                requests: 0,
                tools: 0,
                paused: false,
                permits: HashMap::new(),
                waiting: None,
                question_waiting: None,
                attempted_inputs: HashSet::new(),
                successful_work_tools: 0,
                auto_continue_started_in_run: false,
                auto_continue_candidate: auto_continue,
            });
        }
        self.spawn_runner(session, run, compact_only);
        true
    }

    fn spawn_runner(self: &Arc<Self>, session: Uuid, run: Uuid, compact_only: bool) {
        self.leaders.fetch_add(1, Ordering::SeqCst);
        let service = self.clone();
        tokio::spawn(async move {
            let mut guard = RunnerGuard {
                service: service.clone(),
                session,
                run,
                finished: false,
            };
            if compact_only {
                service.run_manual_compaction(session, run).await;
            } else {
                service.runner(session, run).await;
            }
            guard.finished = true;
        });
    }

    pub(super) fn current(&self, session: Uuid, run: Uuid, step: Uuid) -> Result<(), RpcError> {
        if !self.available() {
            return Err(problem("runtime unavailable"));
        }
        let c = self.lock();
        let s = c
            .sessions
            .get(&session)
            .ok_or_else(|| problem("missing owner"))?;
        let o = s.owner.as_ref().ok_or_else(|| problem("owner ended"))?;
        if self.is_poisoned()
            || o.run != run
            || o.generation != self.generation
            || o.step != Some(step)
            || o.cancel.is_cancelled()
            || s.control_pending
            || s.management.is_some()
            || !s.is_active()
            || (s.controls.budget_exhausted && !s.manual_compact.standalone())
            || s.controls.needs_review
            || (s.controls.user_stopped
                && !s.manual_compact.standalone()
                && !(s.stop == Some(StopMode::Boundary) && s.stop_after == Some(step)))
        {
            return Err(problem("step admission revoked"));
        }
        Ok(())
    }

    pub(super) async fn wait_control(
        &self,
        session: Uuid,
        run: Uuid,
        step: Uuid,
    ) -> Result<(), RpcError> {
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            // Register before checking control_pending so notify_waiters cannot
            // land between unlocking the coordinator and polling select!.
            changed.as_mut().enable();
            let pending = {
                let c = self.lock();
                c.sessions.get(&session).is_some_and(|s| s.control_pending)
            };
            if !pending {
                return self.current(session, run, step);
            }
            let cancel = self.token(session, run)?;
            #[cfg(all(test, target_os = "linux"))]
            super::tests::pause_notify_race(self, super::tests::NotifyRaceSite::WaitControl).await;
            tokio::select! { _=changed=>{}, _=cancel.cancelled()=>return Err(problem("step cancelled")),
            _=tokio::time::sleep(Duration::from_secs(30))=>return Err(problem("control persistence unresolved")) }
        }
    }

    pub(super) fn token(&self, session: Uuid, run: Uuid) -> Result<CancellationToken, RpcError> {
        self.lock()
            .sessions
            .get(&session)
            .and_then(|s| s.owner.as_ref())
            .filter(|o| o.run == run)
            .map(|o| o.cancel.clone())
            .ok_or_else(|| problem("owner ended"))
    }

    pub(super) async fn save_run(
        &self,
        session: Uuid,
        run: Uuid,
        status: &str,
        reason: Option<&str>,
    ) -> Result<(), RpcError> {
        let (steps, requests) = {
            let c = self.lock();
            let o = c
                .sessions
                .get(&session)
                .and_then(|s| s.owner.as_ref())
                .filter(|o| o.run == run)
                .ok_or_else(|| problem("owner ended"))?;
            (o.steps, o.requests)
        };
        let status = status.to_owned();
        let reason = reason.map(str::to_owned);
        self.db(move |s| s.update_run(run, &status, steps, requests, reason.as_deref()))
            .await?;
        Ok(())
    }

    pub(super) async fn runner(self: Arc<Self>, session: Uuid, run: Uuid) {
        let mut last_model = None;
        let result = self.turn_inner(session, run, &mut last_model).await;
        let continuation_failure = result
            .as_ref()
            .err()
            .and_then(|error| error.data.as_ref())
            .filter(|data| data["reason"] == "provider_continuation_incompatible");
        if let Some(data) = continuation_failure {
            let _ = self
                .append(
                    session,
                    "audit.note",
                    json!({"action":"provider_continuation_blocked",
                "run_id":run,"code":data["provider_code"]}),
                )
                .await;
        }
        let failure_reason = result
            .as_ref()
            .err()
            .and_then(|error| error.data.as_ref())
            .and_then(|data| data["reason"].as_str());
        let natural_outcome = result.as_ref().ok().copied();
        // Successful turns settle every committed slot inline. Only an error
        // can leave an unfinished call or an unvalidated manifest, so keep the
        // full journal reconciliation on that path instead of scanning every
        // successful text turn. Startup recovery still reconciles
        // unconditionally.
        let reconciliation = if result.is_err() {
            self.reconcile_calls(session).await
        } else {
            Ok(())
        };
        let reconciliation_ok = reconciliation.is_ok();
        if !reconciliation_ok {
            self.poison();
        }
        let (status, reason) = {
            let c = self.lock();
            let s = c.sessions.get(&session).unwrap();
            if s.controls.needs_review {
                ("needs_review", Some("unknown_effects"))
            } else if s.controls.user_stopped || self.closing.load(Ordering::SeqCst) {
                ("stopped", Some("stopped"))
            } else if s.controls.budget_exhausted {
                let reason = match failure_reason {
                    Some("empty_reply_limit") => "empty_reply_limit",
                    Some("context_window_exceeded") => "context_window_exceeded",
                    Some("context_input_budget_exceeded") => "context_input_budget_exceeded",
                    Some("l2_summary_insufficient") => "l2_summary_insufficient",
                    Some("active_time_budget") => "active_time_budget",
                    Some("turn_step_limit") => "turn_step_limit",
                    Some("turn_request_limit") => "turn_request_limit",
                    Some("turn_tool_call_limit") => "turn_tool_call_limit",
                    _ => "budget_exhausted",
                };
                ("failed", Some(reason))
            } else if continuation_failure.is_some() {
                ("failed", Some("provider_continuation_incompatible"))
            } else if result.is_err() {
                let reason = match failure_reason {
                    Some("image_request_limit") => "image_request_limit",
                    Some("invalid_model_request") => "invalid_model_request",
                    Some("transport_admission_refused") => "transport_admission_refused",
                    Some("tool_call_batch_limit") => "tool_call_batch_limit",
                    Some(skills::SELECTION_CHANGED) => skills::SELECTION_CHANGED,
                    _ => "runtime_step_failed",
                };
                ("failed", Some(reason))
            } else {
                ("completed", None)
            }
        };
        let requests = self
            .db(move |s| {
                Ok(s.run_in_session(session, run)?
                    .map(|record| record.requests))
            })
            .await
            .unwrap_or(None);
        let exists = requests.is_some();
        let mut finish_committed = false;
        if exists {
            let mut finished = json!({"run_id":run,"status":status,"reason":reason,"model_failure_attempt_id":null});
            if reason == Some("runtime_step_failed")
                && let Some(attempt) = result
                    .as_ref()
                    .err()
                    .and_then(|e| e.data.as_ref())
                    .and_then(|d| d["model_failure_attempt_id"].as_str())
                && let Ok(id) = Uuid::parse_str(attempt)
            {
                finished["model_failure_attempt_id"] = json!(id);
            }
            // A failed request build (or continuation check) still ends the run
            // with a stable user-level reason. Carry the provider's own static
            // code/kind and the failing phase as additive diagnostics so the
            // durable outcome names the real cause without provider text.
            if let Some(data) = result.as_ref().err().and_then(|error| error.data.as_ref())
                && let Some(object) = finished.as_object_mut()
            {
                for field in ["provider_code", "provider_kind", "phase"] {
                    if let Some(value) = data.get(field) {
                        object.insert(field.into(), value.clone());
                    }
                }
            }
            if reason.is_some_and(super::controls::context_gate_reason)
                && let Some(data) = result.as_ref().err().and_then(|error| error.data.as_ref())
            {
                copy_context_block(data, &mut finished);
            }
            let journal_ok = self.append(session, "run.finished", finished).await.is_ok();
            let run_ok = self.save_run(session, run, status, reason).await.is_ok();
            let status = status.to_owned();
            let session_ok = self
                .db(move |s| s.set_session_status(session, &status))
                .await
                .is_ok();
            finish_committed = journal_ok && run_ok && session_ok;
        }
        let completed_for_title = finish_committed
            && reconciliation_ok
            && self.available()
            && status == "completed"
            && matches!(
                natural_outcome,
                Some(TurnOutcome::NaturalCompleted | TurnOutcome::NonNaturalText)
            );
        let stopped_for_title =
            finish_committed && reconciliation_ok && self.available() && status == "stopped";
        if completed_for_title {
            super::title_tools::finish_automatic(&self, session, run, last_model).await;
        }
        let (attempted_inputs, work_tools, auto_started_here) = {
            let c = self.lock();
            c.sessions
                .get(&session)
                .and_then(|s| s.owner.as_ref())
                .filter(|owner| owner.run == run)
                .map(|owner| {
                    (
                        owner.attempted_inputs.clone(),
                        owner.successful_work_tools,
                        owner.auto_continue_started_in_run,
                    )
                })
                .unwrap_or_default()
        };
        {
            let mut c = self.lock();
            if let Some(s) = c.sessions.get_mut(&session)
                && s.owner.as_ref().is_some_and(|o| o.run == run)
            {
                s.owner = None;
                if matches!(status, "needs_review" | "failed" | "stopped")
                    && s.auto_continue.status == state::AutoContinueStatus::Active
                {
                    s.auto_continue.status = state::AutoContinueStatus::Paused;
                }
            }
        }
        self.changed.notify_waiters();
        if let Ok(state) = self.state_window(session).await {
            self.emit("session.state", state);
        }
        // A stopped run may still get a local title, but must never start a
        // provider call, even if the operator resumes before this task runs.
        if stopped_for_title && self.available() {
            let runtime = self.clone();
            tokio::spawn(async move {
                super::title_tools::finish_automatic(&runtime, session, run, None).await;
            });
        }
        // Read AFTER releasing leadership: submission racing turn completion
        // cannot lose its wakeup, and never shares a turn with an old leader.
        // User input always wins; otherwise at most one wake start decision.
        if !self.available() {
            return;
        }
        let pending_inputs = self
            .db(move |s| {
                Ok(s.pending_inputs(session)?
                    .into_iter()
                    .map(|input| (input.id, input.origin))
                    .collect::<Vec<_>>())
            })
            .await
            .unwrap_or_default();
        let new_pending_input = pending_inputs
            .iter()
            .any(|(id, _)| !attempted_inputs.contains(id));
        // Do not immediately retry the same failed batch when no request was
        // sent or a skill change stopped snapshot publication. New input still
        // earns a kick; don't cancel a wake unless that decision is made.
        let kick_pending = !pending_inputs.is_empty()
            && (result.is_ok()
                || (reason != Some(skills::SELECTION_CHANGED) && requests.unwrap_or(0) > 0)
                || new_pending_input);
        if kick_pending {
            // A human message can queue while the failed owner is unwinding;
            // it earns the same single recovery attempt as an idle submit.
            if finish_committed
                && reason.is_some_and(super::controls::context_gate_reason)
                && let Some(id) = pending_inputs.iter().find_map(|(id, origin)| {
                    (origin.is_user() && !attempted_inputs.contains(id)).then_some(*id)
                })
            {
                let _ = self.wake_context_blocked_by_input(session, id).await;
            }
            self.kick(session);
        } else if pending_inputs.is_empty()
            && finish_committed
            && reconciliation_ok
            && status == "completed"
            && natural_outcome == Some(TurnOutcome::NaturalCompleted)
        {
            // Yield while Team child agents are actively running so auto-continue
            // does not busy-loop and trip the no-progress breaker before they report back.
            let team_busy = self
                .db(move |s| Ok(!s.busy_member_ids(session)?.is_empty()))
                .await
                .unwrap_or(false);
            let (should_kick, state_changed) = {
                let mut c = self.lock();
                if let Some(s) = c.sessions.get_mut(&session)
                    && s.auto_continue.status == state::AutoContinueStatus::Active
                    && s.owner.is_none()
                    && s.is_active()
                    && !s.team_read_only
                    && !s.noninteractive
                    && !s.control_pending
                    && s.management.is_none()
                    && !s.controls.user_stopped
                    && !s.controls.budget_exhausted
                    && !s.controls.needs_review
                {
                    if team_busy {
                        // Owner release was published before the team check.
                        // Publish this wait without charging a round or a stall.
                        s.auto_continue_yielded_to_team = true;
                        (false, true)
                    } else {
                        if work_tools == 0 && !auto_started_here {
                            s.auto_continue.no_progress_streak =
                                s.auto_continue.no_progress_streak.saturating_add(1);
                        } else {
                            s.auto_continue.no_progress_streak = 0;
                        }
                        if s.auto_continue.no_progress_streak
                            >= auto_continue_tools::NO_PROGRESS_LIMIT
                        {
                            s.auto_continue.status = state::AutoContinueStatus::Blocked;
                            s.auto_continue.reason = Some(format!(
                                "连续 {} 轮无有效工具进展，已自动停止续跑",
                                auto_continue_tools::NO_PROGRESS_LIMIT
                            ));
                            (false, true)
                        } else if s.auto_continue.rounds_used >= s.auto_continue.max_rounds {
                            s.auto_continue.status = state::AutoContinueStatus::Exhausted;
                            s.auto_continue.reason = Some(format!(
                                "已达到自动续跑上限（{} 轮）",
                                s.auto_continue.max_rounds
                            ));
                            (false, true)
                        } else {
                            (true, false)
                        }
                    }
                } else {
                    (false, false)
                }
            };
            if state_changed && let Ok(state) = self.state_window(session).await {
                self.emit("session.state", state);
            }
            if should_kick {
                let _ = self.kick_with_auto_continue(session, true);
            }
        }
        // A command received during the final model response has no next step.
        self.start_manual_compaction(session);
    }

    /// Return an auto-continue round that was injected but preempted before the
    /// model request. The marker keeps the unused prompt out of later model
    /// history; the round budget is returned under the same state lock.
    pub(super) async fn preempt_auto_continue_round(
        &self,
        session: Uuid,
        run: Uuid,
        step: Uuid,
        round: u32,
    ) {
        // Reuse goal.changed as a replay-safe marker: the projection already
        // filters goal.round by preempted_step_id, including older journals.
        // Best-effort: never fail the user's turn on a history hint.
        let _ = self
            .append(
                session,
                "goal.changed",
                json!({
                    "run_id": run,
                    "step_id": step,
                    "preempted_step_id": step,
                    "auto_continue": true,
                    "round": round,
                }),
            )
            .await;
        let changed = {
            let mut c = self.lock();
            if let Some(s) = c.sessions.get_mut(&session)
                && s.auto_continue.rounds_used == round
            {
                s.auto_continue.rounds_used = round.saturating_sub(1);
                true
            } else {
                false
            }
        };
        if changed && let Ok(state) = self.state_window(session).await {
            self.emit("session.state", state);
        }
    }

    pub(super) async fn begin_step(
        self: &Arc<Self>,
        session: Uuid,
        run: Uuid,
    ) -> Result<Step, RpcError> {
        // One atomic configuration generation decides admission for this step
        // and is then frozen into Step/Owner. A concurrent harness save publishes
        // both scopes together and applies to the next step, never mixing this
        // step's old runtime with new prompts.
        let configuration = self.live_configuration();
        let settings = {
            let c = self.lock();
            let s = c
                .sessions
                .get(&session)
                .ok_or_else(|| problem("missing session"))?;
            let o = s.owner.as_ref().ok_or_else(|| problem("missing owner"))?;
            if o.run != run
                || (s.controls.user_stopped && !s.manual_compact.standalone())
                || s.control_pending
                || s.management.is_some()
                || !s.is_active()
                || s.controls.needs_review
                || (s.controls.budget_exhausted && !s.manual_compact.standalone())
                || o.cancel.is_cancelled()
            {
                return Err(problem("cannot start another step"));
            }
            configuration.settings.clone()
        };
        #[cfg(test)]
        {
            let gate = self
                .snapshot_gate
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .clone();
            if let Some(gate) = gate {
                gate.entered.notify_one();
                gate.release.notified().await;
            }
        }
        // The model freeze and live settings writes are ordered by Storage.
        // Client/ENV resolution is still outside both locks.
        let (model, prompt) = self
            .freeze_session_configuration(session, run, &configuration.prompts)
            .await?;
        // Freeze the instruction scopes and skill selection from the same
        // physically verified step-boundary history. Their files and assets
        // are still checked separately, and writes recheck current rules.
        let (scope_dirs, skill_events, blackboard_enabled) = self
            .db(move |store| {
                let mut scope_dirs = Vec::new();
                let skill_events = skills::step_evidence(store, session, Some(&mut scope_dirs))?;
                Ok((scope_dirs, skill_events, store.blackboard_mode(session)?))
            })
            .await?;
        let cancel = self.token(session, run)?;
        let (instructions, instruction_scope_dirs) = tokio::select! {
            _ = cancel.cancelled() => return Err(problem("step cancelled")),
            result = async {
                if !self.is_standalone_compaction(session, run)
                    && let Some(open) = self.backend.pending_open()
                {
                    open.await;
                }
                instructions::load_for_step(self, session, scope_dirs).await
            } => result?,
        };
        let skills = skills::load_for_step(self, skill_events, settings.skills.clone()).await?;
        let step_id = Uuid::new_v4();
        let mut c = self.lock();
        let s = c.sessions.get_mut(&session).unwrap();
        // Recheck after any prior lock release; stop linearizes in this domain.
        if (s.controls.user_stopped && !s.manual_compact.standalone())
            || s.control_pending
            || s.management.is_some()
            || !s.is_active()
            || s.owner
                .as_ref()
                .is_none_or(|owner| owner.run != run || owner.cancel.is_cancelled())
        {
            return Err(problem("cannot start stopped step"));
        }
        let instant = Instant::now();
        let elapsed = s
            .previous_step
            .map(|p| instant.duration_since(p).as_millis() as u64);
        let reason = if elapsed.is_some() {
            Value::Null
        } else {
            json!(if s.previous_process {
                "process_restart"
            } else {
                "first_step"
            })
        };
        let step = Step {
            versions: Default::default(),
            help_reminder: None,
            blackboard_enabled,
            instructions,
            instruction_scope_dirs,
            skills,
            model,
            prompt,
            settings,
            id: step_id,
            clock: json!({"utc":now(),"elapsed_since_previous_step_ms":elapsed,"elapsed_unavailable_reason":reason,"generation":self.generation}),
        };
        if !s.manual_compact.standalone() {
            s.previous_step = Some(instant);
        }
        let o = s.owner.as_mut().unwrap();
        o.step = Some(step.id);
        o.steps += 1;
        Ok(step)
    }

    #[cfg(test)]
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(super) async fn turn(
        self: &Arc<Self>,
        session: Uuid,
        run: Uuid,
    ) -> Result<TurnOutcome, RpcError> {
        let mut last_model = None;
        self.turn_inner(session, run, &mut last_model).await
    }

    async fn turn_inner(
        self: &Arc<Self>,
        session: Uuid,
        run: Uuid,
        last_model: &mut Option<ActiveModel>,
    ) -> Result<TurnOutcome, RpcError> {
        let pending = self.db(move |s| s.pending_inputs(session)).await?;
        {
            let mut c = self.lock();
            if let Some(owner) = c
                .sessions
                .get_mut(&session)
                .and_then(|s| s.owner.as_mut())
                .filter(|owner| owner.run == run)
            {
                owner
                    .attempted_inputs
                    .extend(pending.iter().map(|input| input.id));
            }
        }
        let (continuation, mut auto_candidate) = {
            let mut c = self.lock();
            let s = c.sessions.get_mut(&session).unwrap();
            let v = s.continue_requested;
            s.continue_requested = false;
            let candidate = s
                .owner
                .as_ref()
                .filter(|o| o.run == run)
                .is_some_and(|o| o.auto_continue_candidate);
            (v, candidate)
        };
        if pending.is_empty() && !continuation && !auto_candidate {
            return Ok(TurnOutcome::NoWork);
        }
        // Metadata migration must precede SQL active-run admission. The first
        // begin_step is the admission point: a stop before it creates no run,
        // while a stop after it is an admitted step and must have a run.
        self.bind_session_model(session).await?;
        let first_step = self.begin_step(session, run).await?;
        self.db(move |s| s.create_run(session, run)).await?;
        self.append(
            session,
            "run.started",
            json!({"run_id":run,"generation":self.generation}),
        )
        .await?;
        let mut empty = 0u32;
        let mut steps_in_run = 0u32;
        let mut first_step = Some(first_step);
        loop {
            let mut step = match first_step.take() {
                Some(step) => step,
                None => self.begin_step(session, run).await?,
            };
            steps_in_run = steps_in_run.saturating_add(1);
            *last_model = Some(step.model.clone());
            // With a finite budget, give the main steps first claim on it.
            // A pending title gets its chance when the turn finishes.
            if steps_in_run == super::title_tools::STEP_TITLE_TRIGGER
                && step.settings.cumulative.max_requests.is_none()
                && step.settings.cumulative.max_tokens.is_none()
            {
                super::title_tools::spawn_mid_run_inference(
                    self.clone(),
                    session,
                    run,
                    step.model.clone(),
                );
            }
            let inputs = self.db(move |s| s.pending_inputs(session)).await?;
            {
                let mut c = self.lock();
                if let Some(owner) = c
                    .sessions
                    .get_mut(&session)
                    .and_then(|s| s.owner.as_mut())
                    .filter(|owner| owner.run == run)
                {
                    owner
                        .attempted_inputs
                        .extend(inputs.iter().map(|input| input.id));
                }
            }
            #[cfg(test)]
            {
                let gate = self
                    .input_batch_gate
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .clone();
                if let Some(gate) = gate {
                    gate.entered.notify_one();
                    gate.release.notified().await;
                }
            }
            if !inputs.is_empty() {
                // The batch (not an Owner flag) decides the next boundary. Any
                // real user/operator input unlocks; a pure team batch locks.
                let unattended = inputs.iter().all(|input| !input.origin.is_direct());
                let has_team = inputs.iter().any(|input| input.origin.is_team());
                let mut c = self.lock();
                if let Some(s) = c.sessions.get_mut(&session) {
                    if !unattended {
                        // A direct batch grants authority for this and every
                        // later batch in the session. Team notices never clear it.
                        s.team_read_only = false;
                        s.ever_direct = true;
                        s.repeat_tool = None;
                        s.pending_repeat_reminders.clear();
                    } else if has_team {
                        s.team_read_only = !s.ever_direct;
                    }
                }
            }
            let has_direct_input = inputs.iter().any(|input| input.origin.is_direct());
            let mut deferred_input_ids = HashSet::new();
            let mut first_deferred_error = None;
            let mut input_ids = Vec::new();
            let mut input_iter = inputs.into_iter();
            while let Some(input) = input_iter.next() {
                self.wait_control(session, run, step.id).await?;
                let id = input.id;
                // Stable input UUID is also its user.message event identity.
                let exists = self.db(move |s| s.event_status(session, id)).await?;
                if exists.is_none() {
                    let injected_at = now();
                    match input.origin {
                        crate::journal::InputOrigin::TeamMessage
                            if input.id != input.operation_id =>
                        {
                            return Err(problem("team message input identity mismatch"));
                        }
                        crate::journal::InputOrigin::TeamCompletion
                            if input.id != input.operation_id =>
                        {
                            return Err(problem("team completion input identity mismatch"));
                        }
                        crate::journal::InputOrigin::TeamManualCompletion
                            if input.id != input.operation_id =>
                        {
                            return Err(problem("manual completion input identity mismatch"));
                        }
                        _ => {}
                    }
                    let injected = async {
                        match input.origin {
                            crate::journal::InputOrigin::TeamMessage => {
                                let source =
                                    self.db(move |s| s.team_message_source(session, id)).await?;
                                if source.id != input.id || source.created_at != input.created_at {
                                    return Err(problem("team message source identity mismatch"));
                                }
                                crate::context::render_team_injection(
                                    &source,
                                    &input.created_at,
                                    &injected_at,
                                    &input.content,
                                )
                            }
                            crate::journal::InputOrigin::TeamCompletion => {
                                let source = self
                                    .db(move |s| s.team_completion_source(session, id))
                                    .await?;
                                if source.completion_id != input.id
                                    || source.created_at != input.created_at
                                {
                                    return Err(problem(
                                        "team completion source identity mismatch",
                                    ));
                                }
                                crate::context::render_completion_injection(
                                    &source,
                                    &input.created_at,
                                    &injected_at,
                                    &input.content,
                                    crate::context::COMPLETION_RENDERING_VERSION,
                                )
                            }
                            crate::journal::InputOrigin::TeamManualCompletion => {
                                let source = self
                                    .db(move |s| s.team_manual_completion_source(session, id))
                                    .await?;
                                if source.completion_id != input.id
                                    || source.created_at != input.created_at
                                {
                                    return Err(problem(
                                        "manual completion source identity mismatch",
                                    ));
                                }
                                crate::context::render_manual_completion_injection(
                                    &source,
                                    &input.created_at,
                                    &injected_at,
                                    &input.content,
                                    crate::context::COMPLETION_RENDERING_VERSION,
                                )
                            }
                            crate::journal::InputOrigin::JobCompletion => {
                                let (finished_at, expected, delivery) = self
                                    .db(move |s| s.background_job_notice(session, id))
                                    .await?;
                                if input.id != input.operation_id
                                    || finished_at != input.created_at
                                    || !crate::context::job_notice_matches(
                                        &expected,
                                        &input.content,
                                    )
                                {
                                    return Err(problem("job completion input source mismatch"));
                                }
                                crate::context::render_injected(
                                    input.origin,
                                    &input.created_at,
                                    &injected_at,
                                    delivery
                                        .as_deref()
                                        .filter(|_| expected == input.content)
                                        .unwrap_or(&input.content),
                                )
                            }
                            crate::journal::InputOrigin::User
                            | crate::journal::InputOrigin::OperatorVerification => {
                                crate::context::render_injected_with_documents(
                                    input.origin,
                                    &input.created_at,
                                    &injected_at,
                                    &input.content,
                                )
                            }
                        }
                    }
                    .await;
                    let mut injected = match injected {
                        Ok(injected) => injected,
                        Err(error)
                            if !input.origin.is_direct()
                                && matches!(
                                    error.code,
                                    -32602 | CONFLICT | crate::wire::NOT_FOUND
                                ) =>
                        {
                            // Never consume or inject an invalid team input. Direct
                            // batches preserve T-33 and defer every later team input.
                            // Pure batches validate later inputs so valid notices can
                            // proceed read-only; an entirely invalid batch returns the
                            // first error below without snapshot or Provider work.
                            deferred_input_ids.insert(id);
                            if first_deferred_error.is_none() {
                                first_deferred_error = Some(error);
                            }
                            if has_direct_input {
                                deferred_input_ids.extend(input_iter.map(|input| input.id));
                                break;
                            }
                            continue;
                        }
                        Err(error) => return Err(error),
                    };
                    let mut payload = json!({"input_id":id,"operation_id":input.operation_id,"step_id":step.id,
                        "origin":injected.origin,"created_at":injected.created_at,"injected_at":injected.injected_at,
                        "timezone":injected.timezone,"rendering_version":injected.rendering_version});
                    if !input.images.is_empty() {
                        if input.origin != crate::journal::InputOrigin::User {
                            return Err(problem("images require direct user input"));
                        }
                        let images = input.images.clone();
                        let inline = self
                            .db(move |s| {
                                images
                                    .iter()
                                    .map(|image| {
                                        let bytes = s.read_asset(&image.asset)?;
                                        image
                                            .inline(&bytes)
                                            .map_err(|_| problem("input image integrity failure"))
                                    })
                                    .collect::<Result<Vec<_>, RpcError>>()
                            })
                            .await?;
                        injected.message[crate::images::MESSAGE_FIELD] = json!(inline);
                        payload["images"] = json!(input.images);
                    }
                    if let Some(metadata) = injected.team_message {
                        payload["team_message"] = metadata;
                    }
                    if let Some(metadata) = injected.team_completion {
                        payload["team_completion"] = metadata;
                    }
                    if let Some(metadata) = injected.team_manual_completion {
                        payload["team_manual_completion"] = metadata;
                    }
                    if encode(&injected.original_content)?.len() > 32768 {
                        payload["original_content_asset"] =
                            json!(self.asset(injected.original_content.into_bytes()).await?);
                    } else {
                        payload["original_content"] = json!(injected.original_content);
                    }
                    self.attach_message(&mut payload, injected.message).await?;
                    self.append_id(session, id, "user.message", payload).await?;
                }
                input_ids.push(id);
            }
            if input_ids.is_empty()
                && let Some(error) = first_deferred_error
            {
                return Err(error);
            }
            let mut admitted_auto_round = None;
            if auto_candidate {
                auto_candidate = false;
                if input_ids.is_empty() {
                    if !step.model.capabilities.tools {
                        // Without tools the model cannot call auto_continue stop.
                        // Pause instead of spending rounds on requests that cannot
                        // make progress; the user can resume after switching models.
                        let paused = {
                            let mut c = self.lock();
                            if let Some(s) = c.sessions.get_mut(&session)
                                && s.auto_continue.status == state::AutoContinueStatus::Active
                            {
                                s.auto_continue.status = state::AutoContinueStatus::Paused;
                                s.auto_continue.reason =
                                    Some("自动续跑需要支持工具调用的模型，已暂停".into());
                                true
                            } else {
                                false
                            }
                        };
                        if paused && let Ok(state) = self.state_window(session).await {
                            self.emit("session.state", state);
                        }
                        return Ok(TurnOutcome::NoWork);
                    }
                    let round_pair = {
                        let c = self.lock();
                        c.sessions.get(&session).and_then(|s| {
                            (s.auto_continue.status == state::AutoContinueStatus::Active
                                && s.auto_continue.rounds_used < s.auto_continue.max_rounds)
                                .then_some((
                                    s.auto_continue.rounds_used + 1,
                                    s.auto_continue.max_rounds,
                                ))
                        })
                    };
                    let Some((round, max_rounds)) = round_pair else {
                        return Ok(TurnOutcome::NoWork);
                    };
                    let text = auto_continue_tools::continuation_prompt(
                        round,
                        max_rounds,
                        step.blackboard_enabled,
                    );
                    let injected_at = now();
                    let message = crate::context::render_harness_message(
                        crate::context::HarnessOrigin::SystemReminder,
                        &injected_at,
                        &injected_at,
                        &text,
                    )?;
                    self.wait_control(session, run, step.id).await?;
                    self.append(
                        session,
                        "goal.round",
                        json!({
                            "run_id": run,
                            "step_id": step.id,
                            "round": round,
                            "max_rounds": max_rounds,
                            "injected_at": injected_at,
                            "message": message,
                        }),
                    )
                    .await?;
                    admitted_auto_round = Some(round);
                    {
                        let mut c = self.lock();
                        if let Some(s) = c.sessions.get_mut(&session)
                            && s.auto_continue.status == state::AutoContinueStatus::Active
                        {
                            s.auto_continue.rounds_used = s.auto_continue.rounds_used.max(round);
                        }
                    }
                    if let Ok(state) = self.state_window(session).await {
                        self.emit("session.state", state);
                    }
                }
            }
            let (auxiliary, reminder) = (None, None);
            let mut snapshot = match self
                .snapshot_main(session, run, &mut step, input_ids, auxiliary, reminder)
                .await
            {
                Ok(snapshot) => snapshot,
                Err(error) => {
                    if let Some(round) = admitted_auto_round {
                        self.preempt_auto_continue_round(session, run, step.id, round)
                            .await;
                    }
                    return Err(error);
                }
            };
            #[cfg(test)]
            {
                let gate = self
                    .pending_input_fence_gate
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .clone();
                if let Some(gate) = gate {
                    gate.entered.notify_one();
                    gate.release.notified().await;
                }
            }
            // A submit that lands after the snapshot must win over the next
            // model call. Deferred Team inputs and JOB notices do not preempt
            // an already-frozen request; JOB notices wait for the next boundary.
            let pending_input = self
                .db(move |s| {
                    Ok(s.pending_inputs(session)?.into_iter().any(|input| {
                        input.origin != crate::journal::InputOrigin::JobCompletion
                            && (input.origin.is_direct() || !deferred_input_ids.contains(&input.id))
                    }))
                })
                .await?;
            let (blocked, stop_or_close) = {
                let c = self.lock();
                let session_state = c.sessions.get(&session);
                let stop_blocks_step = session_state.is_some_and(|s| {
                    s.controls.user_stopped
                        && !(s.stop == Some(StopMode::Boundary) && s.stop_after == Some(step.id))
                });
                let closing = self.closing.load(Ordering::SeqCst);
                let pending = session_state.is_some_and(|s| s.control_pending);
                (
                    stop_blocks_step || pending || closing,
                    stop_blocks_step || closing,
                )
            };
            // A round is returned only when this turn will not send it: a
            // direct/team input preempts it, or stop/close makes the request
            // impossible. A StopMode::Boundary targeting this step still sends
            // this step and must not preempt its own round.
            if let Some(round) = admitted_auto_round
                && ((pending_input && !blocked) || stop_or_close)
            {
                self.preempt_auto_continue_round(session, run, step.id, round)
                    .await;
            }
            if stop_or_close {
                return Err(problem("step admission revoked"));
            }
            if pending_input && !blocked {
                return Ok(TurnOutcome::NoWork);
            }
            let completion = match self.model(session, run, &step, &snapshot).await {
                Ok(completion) => completion,
                Err(error)
                    if error
                        .data
                        .as_ref()
                        .and_then(|d| d["provider_code"].as_str())
                        == Some("context_window_exceeded") =>
                {
                    match self
                        .snapshot_main_for_overflow(session, run, &mut step, &snapshot)
                        .await?
                    {
                        Some(recovery) => {
                            snapshot = recovery;
                            self.model(session, run, &step, &snapshot).await?
                        }
                        None => return Err(error),
                    }
                }
                Err(error) => {
                    if let Some(round) = admitted_auto_round {
                        let step_id = step.id;
                        let snap_id = snapshot.0;
                        let sent = self
                            .db(move |store| {
                                let events = store.observed_journal(session)?;
                                let mut started_attempts = std::collections::HashSet::new();
                                let mut unsent_attempts = std::collections::HashSet::new();
                                for ev in events.iter().rev() {
                                    if ev.kind == "goal.round"
                                        && ev.payload["step_id"].as_str()
                                            == Some(&step_id.to_string())
                                    {
                                        break;
                                    }
                                    let step_str = step_id.to_string();
                                    let snap_str = snap_id.to_string();
                                    if (ev.kind == "model.response" || ev.kind == "model.failed")
                                        && ev.payload["step_id"].as_str() == Some(step_str.as_str())
                                    {
                                        return Ok(true);
                                    } else if ev.kind == "model.request.started"
                                        && ev.payload["step_id"].as_str() == Some(step_str.as_str())
                                        && let Some(aid) = ev.payload["attempt_id"].as_str()
                                    {
                                        started_attempts.insert(aid.to_string());
                                    } else if ev.kind == "audit.note"
                                        && ev.payload["action"] == "model_not_sent"
                                        && ev.payload["snapshot_event_id"].as_str()
                                            == Some(snap_str.as_str())
                                        && let Some(aid) = ev.payload["attempt_id"].as_str()
                                    {
                                        unsent_attempts.insert(aid.to_string());
                                    }
                                }
                                Ok(started_attempts
                                    .iter()
                                    .any(|aid| !unsent_attempts.contains(aid)))
                            })
                            .await
                            .unwrap_or(true);
                        if !sent {
                            self.preempt_auto_continue_round(session, run, step.id, round)
                                .await;
                        }
                    }
                    return Err(error);
                }
            };
            self.check_exposed_tools(session, run, &step, snapshot.0, &completion)
                .await?;
            let slots = match call_slots(&completion.message) {
                Ok(slots) => slots,
                Err(error) => {
                    // The cap is a runtime policy applied after the model has
                    // answered. Keep a bounded rejection fact so the refused
                    // response is still auditable without storing its full call
                    // payload or pretending the turn produced executable slots.
                    let reason = error
                        .data
                        .as_ref()
                        .and_then(|data| data["reason"].as_str())
                        .unwrap_or("invalid_tool_manifest");
                    let tool_call_count = completion.message["tool_calls"]
                        .as_array()
                        .map_or(0, Vec::len);
                    self.append(
                        session,
                        "audit.note",
                        json!({
                            "action": "model_tool_batch_rejected",
                            "run_id": run,
                            "step_id": step.id,
                            "snapshot_event_id": snapshot.0,
                            "reason": reason,
                            "tool_call_count": tool_call_count,
                            "limit": super::MAX_TOOL_CALLS_PER_MESSAGE,
                            "usage": completion.usage,
                        }),
                    )
                    .await?;
                    return Err(error);
                }
            };
            let mut payload = json!({"run_id":run,"step_id":step.id,"purpose":"main","snapshot_event_id":snapshot.0,
                "usage":completion.usage,"metadata":completion.metadata,"finish_reason":completion.finish_reason,"call_slots":slots});
            if completion.usage.is_none() {
                payload.as_object_mut().unwrap().remove("usage");
            }
            if encode(&slots)?.len() > 65536 {
                payload.as_object_mut().unwrap().remove("call_slots");
                payload["call_slots_asset"] =
                    serde_json::to_value(self.asset(encode(&slots)?).await?)
                        .map_err(|_| problem("manifest asset encoding"))?;
            }
            if let Some(candidate) = step.settings.context_policy.candidate(&completion.message) {
                payload["inspection_candidate"] = candidate;
            }
            self.attach_message(&mut payload, completion.message.clone())
                .await?;
            self.append(session, "model.response", payload).await?;
            if slots.is_empty() {
                if completion.message["content"]
                    .as_str()
                    .is_some_and(|s| !s.trim().is_empty())
                {
                    return Ok(if completion.finish_reason == "stop" {
                        TurnOutcome::NaturalCompleted
                    } else {
                        TurnOutcome::NonNaturalText
                    });
                } else {
                    empty += 1;
                }
                if empty >= step.settings.empty_reply_limit {
                    self.flag(session, ControlFlag::BudgetExhausted).await?;
                    return Err(problem("empty reply limit")
                        .with_data(json!({"reason":"empty_reply_limit"})));
                }
            } else {
                empty = 0;
                let required_descriptions = &step.versions.required_descriptions;
                let mut replan = false;
                let mut pending = slots.as_slice();
                while let Some((slot, rest)) = pending.split_first() {
                    if !replan {
                        // Once stopped, let the runner's single reconciliation close
                        // the untouched suffix instead of dispatching each slot.
                        self.wait_control(session, run, step.id).await?;
                        let count = self
                            .run_read_batch(session, run, &step, pending, required_descriptions)
                            .await?;
                        if count > 0 {
                            pending = &pending[count..];
                            continue;
                        }
                    }
                    pending = rest;
                    if replan {
                        self.settle(
                            session,
                            slot,
                            synthetic("previous_command_uncertain", "none"),
                            false,
                            false,
                        )
                        .await?;
                        continue;
                    }
                    let result = self
                        .call_from_snapshot(
                            session,
                            run,
                            &step,
                            slot,
                            Some((snapshot.0, required_descriptions.contains(&slot.name))),
                        )
                        .await;
                    self.finish_slot(session, slot, result).await?;
                    if slot.name == "command.execute" {
                        replan = self
                            .lock()
                            .sessions
                            .get_mut(&session)
                            .and_then(|s| s.replan_after_command.take())
                            == Some(slot.call_id);
                    }
                }
            }
            self.flush_repeat_reminders(session, run, step.id).await?;
            self.save_run(session, run, "active", None).await?;
            {
                let mut c = self.lock();
                if let Some(o) = c.sessions.get_mut(&session).and_then(|s| s.owner.as_mut()) {
                    o.step = None;
                    o.permits.clear();
                }
            }
        }
    }

    pub(super) async fn attach_message(
        &self,
        payload: &mut Value,
        message: Value,
    ) -> Result<(), RpcError> {
        let bytes = encode(&message)?;
        if bytes.len() > 65536
            || message.get(crate::providers::continuation::FIELD).is_some()
            || message.get(crate::images::MESSAGE_FIELD).is_some()
        {
            payload["message_asset"] = serde_json::to_value(self.asset(bytes).await?)
                .map_err(|_| problem("asset encoding"))?;
        } else {
            payload["message"] = message;
        }
        Ok(())
    }
}
