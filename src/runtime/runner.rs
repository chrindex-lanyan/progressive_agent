//! One admitted run owns the model/tool loop; journal facts never grant execution.
use super::tasknode::WakeInjection;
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
        self.kick_with_goal(session, None);
    }

    pub(super) fn kick_with_goal(self: &Arc<Self>, session: Uuid, goal: Option<crate::goal::Goal>) {
        if !self.available() {
            return;
        }
        let Ok(workspace_lease) = self.workspace_gate.execute() else {
            return;
        };
        let run = Uuid::new_v4();
        {
            let mut c = self.lock();
            let s = c.sessions.entry(session).or_default();
            if !s.hydrated
                || s.owner.is_some()
                || s.control_pending
                || s.management.is_some()
                || !s.is_active()
                || s.controls.user_stopped
                || s.controls.budget_exhausted
                || s.controls.needs_review
                || goal.as_ref().is_some_and(|goal| {
                    s.goal_armed != Some(goal.id) || s.noninteractive || s.team_read_only
                })
            {
                return;
            }
            s.owner = Some(Owner {
                _workspace: workspace_lease,
                run,
                generation: self.generation,
                step: None,
                frozen_model: None,
                settings: self.live_settings(),
                cancel: CancellationToken::new(),
                steps: 0,
                requests: 0,
                tools: 0,
                active_since: Instant::now(),
                active_elapsed: Duration::ZERO,
                paused: false,
                permits: HashMap::new(),
                waiting: None,
                question_waiting: None,
                automatic_wake: goal.is_some(),
                human_goal_authority: false,
                goal_round: goal,
                goal_admitted: false,
                goal_touched: false,
                wake: None,
                attempted_inputs: HashSet::new(),
            });
        }
        self.spawn_runner(session, run);
    }

    pub(super) fn spawn_runner(self: &Arc<Self>, session: Uuid, run: Uuid) {
        self.leaders.fetch_add(1, Ordering::SeqCst);
        let service = self.clone();
        tokio::spawn(async move {
            let mut guard = RunnerGuard {
                service: service.clone(),
                session,
                run,
                finished: false,
            };
            service.runner(session, run).await;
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
            || s.controls.budget_exhausted
            || s.controls.needs_review
            || (s.controls.user_stopped
                && !(s.stop == Some(StopMode::Boundary) && s.stop_after == Some(step)))
        {
            return Err(problem("step admission revoked"));
        }
        if o.elapsed() >= Duration::from_secs(o.settings.max_turn_seconds) {
            return Err(problem("active_time_budget"));
        }
        Ok(())
    }

    pub(super) async fn freeze_main_boundary_context(
        &self,
        session: Uuid,
        run: Uuid,
        step: &mut Step,
        at: String,
    ) -> Result<(), RpcError> {
        let preserve_progress = crate::providers::continuation::enabled(&step.model.config);
        let sampled_at = step.clock["utc"]
            .as_str()
            .ok_or_else(|| problem("missing step clock timestamp"))?
            .to_owned();
        let sampled = sampled_at.clone();
        let settings = step.settings.clone();
        let checkpoint_boundary = (step.model.capabilities.tools
            && !self.session_team_read_only(session))
        .then_some(crate::progress::CheckpointBoundary::Current);
        let boundary = self
            .db(move |s| {
                s.main_boundary_progress_and_clock(
                    session,
                    at,
                    preserve_progress,
                    &sampled,
                    &settings,
                    checkpoint_boundary,
                )
            })
            .await?;
        step.progress = boundary.progress;
        if let Some(checkpoint) = boundary.checkpoint {
            self.wait_control(session, run, step.id).await?;
            self.append(
                session,
                crate::progress::REMINDER_EVENT,
                json!({"run_id":run,"step_id":step.id,"injected_at":sampled_at,
                    "requires_binding":true,"checkpoint":checkpoint,
                    "message":checkpoint.message(&sampled_at)?}),
            )
            .await?;
        }
        if boundary.clock_due {
            // Stage at this exact history position for budgeting and replay.
            // Only the bound successful main response makes it future history.
            self.wait_control(session, run, step.id).await?;
            self.append(
                session,
                crate::context::CLOCK_NOTICE_EVENT,
                json!({"run_id":run,"step_id":step.id,"injected_at":sampled_at,
                    "requires_binding":true,"message":crate::context::clock_notice_message(&sampled_at)?}),
            )
            .await?;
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
            #[cfg(test)]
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

    pub(super) fn remaining(&self, session: Uuid, run: Uuid) -> Result<Duration, RpcError> {
        let c = self.lock();
        let o = c
            .sessions
            .get(&session)
            .and_then(|s| s.owner.as_ref())
            .filter(|o| o.run == run)
            .ok_or_else(|| problem("owner ended"))?;
        Ok(Duration::from_secs(o.settings.max_turn_seconds).saturating_sub(o.elapsed()))
    }

    pub(super) async fn run_completed(&self, session: Uuid, run: Uuid) -> Result<bool, RpcError> {
        self.db(move |store| {
            Ok(store
                .run_in_session(session, run)?
                .is_some_and(|record| record.status == "completed"))
        })
        .await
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
        let result = self.turn(session, run).await;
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
        // Always settle the entire committed manifest, including calls for which
        // no intent was ever written. On storage uncertainty this fails closed.
        let reconciliation = self.reconcile_calls(session).await;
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
                    Some(skills::SELECTION_CHANGED) => skills::SELECTION_CHANGED,
                    _ => "runtime_step_failed",
                };
                ("failed", Some(reason))
            } else {
                ("completed", None)
            }
        };
        // Failure/stop must not leave a claimed, undelivered wake behind. A
        // committed auxiliary snapshot is authoritative and is finalized;
        // otherwise cancel with the observed outcome reason.
        if let Err(error) = self
            .settle_undelivered_wake(session, run, reason.unwrap_or("not_delivered"))
            .await
        {
            let _ = error;
            self.poison();
        }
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
            let journal_ok = self.append(session, "run.finished", finished).await.is_ok();
            let run_ok = self.save_run(session, run, status, reason).await.is_ok();
            let status = status.to_owned();
            let session_ok = self
                .db(move |s| s.set_session_status(session, &status))
                .await
                .is_ok();
            finish_committed = journal_ok && run_ok && session_ok;
        }
        if finish_committed
            && reconciliation_ok
            && status == "completed"
            && natural_outcome == Some(TurnOutcome::NaturalCompleted)
        {
            super::title_tools::finish_local(&self, session, run).await;
        }
        if self
            .finish_automation(session, run, status, reason)
            .await
            .is_err()
        {
            self.poison();
        }
        let goal_controls_this_end = {
            let c = self.lock();
            c.sessions
                .get(&session)
                .and_then(|s| s.owner.as_ref().map(|owner| (s, owner)))
                .is_some_and(|(s, owner)| {
                    owner.run == run
                        && (owner.goal_round.is_some()
                            || owner.goal_touched
                            || (s.goal_armed.is_some() && owner.human_goal_authority))
                })
        };
        let spent_settled = !goal_controls_this_end
            || !finish_committed
            || !reconciliation_ok
            || self.settle_spent_goal(session, run).await.is_ok();
        let goal = if goal_controls_this_end
            && spent_settled
            && finish_committed
            && reconciliation_ok
            && status == "completed"
            && natural_outcome == Some(TurnOutcome::NaturalCompleted)
            && self.available()
        {
            match self.next_goal(session, run).await {
                Ok(goal) => goal,
                Err(_) => {
                    self.disarm_goal(session);
                    None
                }
            }
        } else {
            if goal_controls_this_end
                && (status != "completed"
                    || !spent_settled
                    || !finish_committed
                    || natural_outcome == Some(TurnOutcome::NonNaturalText))
            {
                self.disarm_goal(session);
            }
            None
        };
        // Snapshot the owner counters before release, then release ownership
        // before making the single scheduling decision below.
        let wake = if exists && reconciliation_ok && !goal_controls_this_end {
            match natural_outcome {
                Some(TurnOutcome::NaturalCompleted) => self
                    .schedule_natural_wake(
                        session,
                        run,
                        TurnOutcome::NaturalCompleted,
                        status,
                        true,
                    )
                    .await
                    .unwrap_or(None),
                _ => None,
            }
        } else {
            None
        };
        let attempted_inputs = {
            let c = self.lock();
            c.sessions
                .get(&session)
                .and_then(|s| s.owner.as_ref())
                .filter(|owner| owner.run == run)
                .map(|owner| owner.attempted_inputs.clone())
                .unwrap_or_default()
        };
        let late_goal_request = {
            let mut c = self.lock();
            if let Some(s) = c.sessions.get_mut(&session)
                && s.owner.as_ref().is_some_and(|o| o.run == run)
            {
                s.owner.take().is_some_and(|owner| {
                    owner.goal_touched || owner.human_goal_authority || owner.goal_round.is_some()
                }) && s.goal_armed.is_some()
            } else {
                false
            }
        };
        self.changed.notify_waiters();
        if let Ok(state) = self.state_window(session).await {
            self.emit("session.state", state);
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
            let cancelled = self
                .cancel_unsettled_wakes(session, "pending_user_input")
                .await;
            // A human message can queue while the failed owner is unwinding;
            // it earns the same single recovery attempt as an idle submit.
            if cancelled.is_ok()
                && finish_committed
                && reason.is_some_and(super::controls::context_gate_reason)
                && let Some(id) = pending_inputs.iter().find_map(|(id, origin)| {
                    (origin.is_user() && !attempted_inputs.contains(id)).then_some(*id)
                })
            {
                let _ = self.wake_context_blocked_by_input(session, id).await;
            }
            self.kick(session);
        } else if pending_inputs.is_empty() {
            if goal.is_some()
                || (late_goal_request
                    && finish_committed
                    && reconciliation_ok
                    && status == "completed"
                    && natural_outcome == Some(TurnOutcome::NaturalCompleted))
            {
                // A toolbar start racing the last owner release still gets
                // one scheduling attempt, using the latest durable revision.
                self.kick_idle_goal(session).await;
            } else if wake.is_some() {
                let _ = self.start_pending_wake(session).await;
            }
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
        let host_settings = self.sample_workbench_settings().await;
        let (settings, limit_reason) = {
            let c = self.lock();
            let s = c
                .sessions
                .get(&session)
                .ok_or_else(|| problem("missing session"))?;
            let o = s.owner.as_ref().ok_or_else(|| problem("missing owner"))?;
            if o.run != run
                || s.controls.user_stopped
                || s.control_pending
                || s.management.is_some()
                || !s.is_active()
                || s.controls.needs_review
                || s.controls.budget_exhausted
                || o.cancel.is_cancelled()
            {
                return Err(problem("cannot start another step"));
            }
            let settings = if s.noninteractive || s.team_read_only || o.automatic_wake {
                configuration.settings.clone().unattended_limits()
            } else {
                configuration.settings.clone()
            };
            let reason = if settings.max_steps != 0 && o.steps >= u64::from(settings.max_steps) {
                Some("turn_step_limit")
            } else if o.elapsed() >= Duration::from_secs(settings.max_turn_seconds) {
                Some("active_time_budget")
            } else {
                None
            };
            (settings.with_reminders(host_settings.reminders), reason)
        };
        if let Some(reason) = limit_reason {
            self.flag(session, ControlFlag::BudgetExhausted).await?;
            return Err(problem("step/time budget exhausted").with_data(json!({"reason":reason})));
        }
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
        // Freeze the local instruction scopes and skill selection from the same
        // physically verified step-boundary history. Their files and assets
        // are still checked separately, and writes recheck current rules.
        let (scope_dirs, skill_events) = self
            .db(move |store| {
                let mut scope_dirs = Vec::new();
                let skill_events = skills::step_evidence(store, session, Some(&mut scope_dirs))?;
                Ok((scope_dirs, skill_events))
            })
            .await?;
        let (instructions, instruction_scope_dirs) =
            instructions::load_for_step(self, session, scope_dirs).await?;
        let skills = skills::load_for_step(self, skill_events, settings.skills.clone()).await?;
        let step_id = Uuid::new_v4();
        let root_instructions = root_rules::load_for_step(self, session, run, step_id).await?;
        let root_image_read = if model.capabilities.tools {
            super::root_image_tools::visible_for_prefix(self, session, &model.config).await?
        } else {
            None
        };
        let frozen_history: Arc<crate::history_access::FrozenHistoryGrants> = self
            .history_access
            .get()
            .filter(|_| model.capabilities.tools)
            .map(|access| access.freeze_history_grants(session))
            .transpose()?
            .unwrap_or_default()
            .into();
        let mut c = self.lock();
        let s = c.sessions.get_mut(&session).unwrap();
        // Recheck after any prior lock release; stop linearizes in this domain.
        if s.controls.user_stopped || s.control_pending || s.management.is_some() || !s.is_active()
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
        let help_reminder = (model.capabilities.tools
            && crate::failure_reminder::eligible(
                s.failures,
                s.help_reminded_failures,
                settings.tool_failure_help_threshold,
            ))
        .then_some((s.failures, settings.tool_failure_help_threshold));
        let step = Step {
            goal_available: !s.noninteractive,
            ssh_read: model.capabilities.tools
                && self
                    .history_access
                    .get()
                    .is_some_and(|a| a.remote_ssh_available(session)),
            ssh_exec: model.capabilities.tools
                && self
                    .history_access
                    .get()
                    .is_some_and(|a| a.remote_ssh_exec_available(session)),
            ssh_write: model.capabilities.tools
                && self
                    .history_access
                    .get()
                    .is_some_and(|a| a.remote_ssh_write_available(session)),
            root_image_read,
            help_reminder,
            ai_approval: host_settings.ai_approval,
            approval_only: false,
            document_sources: false,
            kb_global_write: model.capabilities.tools
                && self.kb_available()
                && self
                    .history_access
                    .get()
                    .is_some_and(|access| access.model_global_kb_write_available(session)),
            kb_global_read: model.capabilities.tools
                && self.kb_available()
                && self
                    .history_access
                    .get()
                    .is_some_and(|access| access.model_global_kb_available(session)),
            history_read: frozen_history.has_history(),
            frozen_history,
            root_write: model.capabilities.tools
                && self
                    .history_access
                    .get()
                    .and_then(|a| a.roots().ok())
                    .is_some_and(|r| r.effects_available(session, false)),
            root_execute: model.capabilities.tools
                && self
                    .history_access
                    .get()
                    .and_then(|a| a.roots().ok())
                    .is_some_and(|r| r.effects_available(session, true)),
            root_instructions,
            root_document_read: model.capabilities.tools
                && self
                    .history_access
                    .get()
                    .and_then(|access| access.roots().ok())
                    .is_some_and(|roots| roots.document_available(session)),
            root_read: model.capabilities.tools
                && self
                    .history_access
                    .get()
                    .is_some_and(|access| access.roots_available(session)),
            artifact_read: model.capabilities.tools
                && self.history_access.get().is_some_and(|access| {
                    access
                        .available_for(session, crate::history_access::ReadTarget::SessionArtifacts)
                }),
            progress: None,
            instructions,
            instruction_scope_dirs,
            skills,
            model,
            prompt,
            settings,
            id: step_id,
            clock: json!({"utc":now(),"elapsed_since_previous_step_ms":elapsed,"elapsed_unavailable_reason":reason,"generation":self.generation}),
        };
        s.previous_step = Some(instant);
        let o = s.owner.as_mut().unwrap();
        o.step = Some(step.id);
        o.settings = step.settings.clone();
        o.steps += 1;
        Ok(step)
    }

    pub(super) async fn turn(
        self: &Arc<Self>,
        session: Uuid,
        run: Uuid,
    ) -> Result<TurnOutcome, RpcError> {
        let pending = self.db(move |s| s.pending_inputs(session)).await?;
        let automation_inputs = pending.iter().map(|i| i.id).collect::<Vec<_>>();
        self.db(move |s| s.automation_start_inputs(session, &automation_inputs, run))
            .await?;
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
        let (continuation, wake, goal_candidate) = {
            let mut c = self.lock();
            let s = c.sessions.get_mut(&session).unwrap();
            let v = s.continue_requested;
            s.continue_requested = false;
            (
                v,
                s.owner.as_ref().and_then(|owner| owner.wake),
                s.owner.as_ref().and_then(|owner| owner.goal_round.clone()),
            )
        };
        if goal_candidate.is_some() && !pending.is_empty() {
            return Ok(TurnOutcome::NoWork);
        }
        if pending.is_empty() && !continuation && wake.is_none() && goal_candidate.is_none() {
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
        let mut first_step = Some(first_step);
        let mut kb_wrapup_sent = false;
        let mut goal_candidate = goal_candidate;
        let mut substantive_calls = HashSet::new();
        loop {
            let mut step = match first_step.take() {
                Some(step) => step,
                None => self.begin_step(session, run).await?,
            };
            let (inputs, document_sources) = self
                .db(move |s| {
                    let inputs = s.pending_inputs(session)?;
                    let document_sources = inputs.iter().any(|input| {
                        input.origin == crate::journal::InputOrigin::User
                            && !input.documents.is_empty()
                    }) || s.has_consumed_input_documents(session)?;
                    Ok((inputs, document_sources))
                })
                .await?;
            step.document_sources = document_sources
                || self
                    .history_access
                    .get()
                    .is_some_and(|access| access.has_selected_documents(session));
            let automation_inputs = inputs.iter().map(|i| i.id).collect::<Vec<_>>();
            self.db(move |s| s.automation_start_inputs(session, &automation_inputs, run))
                .await?;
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
                        s.team_read_only = false;
                    } else if has_team {
                        s.team_read_only = true;
                    }
                    if let Some(owner) = s.owner.as_mut() {
                        if !unattended {
                            owner.automatic_wake = owner.goal_round.is_some();
                        } else if !has_team {
                            // Persist the unattended cap across subsequent steps,
                            // which reload live settings even without new inputs.
                            owner.automatic_wake = true;
                            owner.human_goal_authority = false;
                        }
                    }
                    if unattended {
                        step.settings = step.settings.unattended_limits();
                        if let Some(owner) = s.owner.as_mut() {
                            owner.settings = step.settings.clone();
                        }
                    }
                }
            }
            if goal_candidate.is_some() && !inputs.is_empty() {
                return Ok(TurnOutcome::NoWork);
            }
            let has_direct_input = inputs.iter().any(|input| input.origin.is_direct());
            let human_candidates = inputs
                .iter()
                .filter(|input| input.origin == crate::journal::InputOrigin::User)
                .map(|input| input.id)
                .collect::<Vec<_>>();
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
                                )
                            }
                            crate::journal::InputOrigin::JobCompletion => {
                                let expected = self
                                    .db(move |s| s.background_job_notice(session, id))
                                    .await?;
                                if input.id != input.operation_id
                                    || expected.0 != input.created_at
                                    || expected.1 != input.content
                                {
                                    return Err(problem("job completion input source mismatch"));
                                }
                                crate::context::render_injected(
                                    input.origin,
                                    &input.created_at,
                                    &injected_at,
                                    &input.content,
                                )
                            }
                            crate::journal::InputOrigin::User
                            | crate::journal::InputOrigin::OperatorVerification => {
                                crate::context::render_injected_with_documents(
                                    input.origin,
                                    &input.created_at,
                                    &injected_at,
                                    &input.content,
                                    &input.documents,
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
                    if !input.documents.is_empty() {
                        if input.origin != crate::journal::InputOrigin::User {
                            return Err(problem("documents require direct user input"));
                        }
                        payload["documents"] = json!(input.documents);
                    }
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
            // A pending self-stop wake is injected before prepare/snapshot so it
            // is part of the authoritative request. It is never an input_id.
            let injection = self.inject_pending_wake(session, run, &step).await?;
            if matches!(injection, WakeInjection::Cancelled) {
                // A user submit can cancel the wake after the final pending
                // input fence and before this runner attaches. The already
                // appended user input must still execute as an ordinary turn;
                // controls remain fail-closed in current/model. Only an empty
                // cancelled continuation is NoWork.
                if input_ids.is_empty() {
                    return Ok(TurnOutcome::NoWork);
                }
            }
            #[cfg(test)]
            if matches!(injection, WakeInjection::Ready(_)) {
                let gate = self
                    .post_injection_gate
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .clone();
                if let Some(gate) = gate {
                    gate.entered.notify_one();
                    gate.release.notified().await;
                    if gate.fail {
                        return Err(problem("injected continuation failure"));
                    }
                }
            }
            #[cfg(test)]
            let continuation = matches!(&injection, WakeInjection::Ready(_));
            let mut occurrence =
                if matches!(&injection, WakeInjection::Ready(_)) || goal_candidate.is_some() {
                    None
                } else {
                    self.inject_due_occurrence(session, run, &step).await?
                };
            if let Some(candidate) = occurrence.take() {
                let allowed = {
                    let c = self.lock();
                    c.sessions.get(&session).is_some_and(|s| {
                        !s.controls.user_stopped
                            && !s.control_pending
                            && s.management.is_none()
                            && !s.controls.budget_exhausted
                            && !s.controls.needs_review
                    })
                };
                if allowed {
                    occurrence = Some(candidate);
                } else {
                    let id = candidate.occurrence_id.clone();
                    self.db(move |s| s.release_occurrence(session, &id)).await?;
                }
            }
            #[cfg(test)]
            if occurrence.is_some() {
                let gate = self
                    .occurrence_gate
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .clone();
                if let Some(gate) = gate {
                    gate.entered.notify_one();
                    gate.release.notified().await;
                }
            }
            if let Some(candidate) = occurrence.take() {
                let allowed = {
                    let c = self.lock();
                    c.sessions.get(&session).is_some_and(|s| {
                        !s.controls.user_stopped
                            && !s.control_pending
                            && s.management.is_none()
                            && !s.controls.budget_exhausted
                            && !s.controls.needs_review
                    })
                };
                if allowed {
                    occurrence = Some(candidate);
                } else {
                    let id = candidate.occurrence_id.clone();
                    self.db(move |s| s.release_occurrence(session, &id)).await?;
                }
            }
            let (auxiliary, reminder) = if let WakeInjection::Ready(reminder) = &injection {
                (
                    Some(vec![reminder.message.clone()]),
                    Some(reminder.metadata.clone()),
                )
            } else if let Some(occurrence) = &occurrence {
                (
                    Some(vec![occurrence.message.clone()]),
                    Some(occurrence.metadata.clone()),
                )
            } else {
                (None, None)
            };
            let admitted_goal = if let Some(expected) = goal_candidate.take() {
                if !step.model.capabilities.tools {
                    self.disarm_goal(session);
                    return Ok(TurnOutcome::NoWork);
                }
                let Some(goal) = self.admit_goal_round(session, run, &step, expected).await? else {
                    return Ok(TurnOutcome::NoWork);
                };
                Some(goal)
            } else {
                None
            };
            self.freeze_main_boundary_context(session, run, &mut step, now())
                .await?;
            let mut snapshot = self
                .snapshot_main(
                    session,
                    run,
                    &mut step,
                    input_ids,
                    auxiliary.clone(),
                    reminder.clone(),
                )
                .await?;
            #[cfg(test)]
            if continuation {
                let gate = self
                    .pre_delivery_gate
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .clone();
                if let Some(gate) = gate {
                    gate.entered.notify_one();
                    gate.release.notified().await;
                }
            }
            self.deliver_pending_wake(session, snapshot.0, injection)
                .await?;
            if let Some(occurrence) = &occurrence {
                self.deliver_occurrence(session, &occurrence.occurrence_id, snapshot.0)
                    .await?;
            }
            #[cfg(test)]
            if continuation {
                let gate = self
                    .post_snapshot_gate
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .clone();
                if let Some(gate) = gate {
                    gate.entered.notify_one();
                    gate.release.notified().await;
                }
            }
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
            let blocked = {
                let c = self.lock();
                c.sessions.get(&session).is_some_and(|s| {
                    s.controls.user_stopped
                        || s.control_pending
                        || self.closing.load(Ordering::SeqCst)
                })
            };
            if pending_input && !blocked {
                if let Some(admitted) = admitted_goal {
                    let step = step.id;
                    if let Some((_, event)) = self
                        .db(move |store| {
                            store.change_goal(
                                session,
                                Uuid::new_v4(),
                                crate::storage::GoalChange::PreemptRound { admitted, step },
                            )
                        })
                        .await?
                    {
                        self.emit("session.event", json!({"session_id":session,"event":event}));
                    }
                }
                return Ok(TurnOutcome::NoWork);
            }
            if !human_candidates.is_empty() {
                let human = self
                    .db(move |s| {
                        for input in human_candidates {
                            if s.direct_goal_input(session, input)? {
                                return Ok(true);
                            }
                        }
                        Ok(false)
                    })
                    .await?;
                if human
                    && let Some(o) = self
                        .lock()
                        .sessions
                        .get_mut(&session)
                        .and_then(|s| s.owner.as_mut())
                        .filter(|o| o.run == run && o.goal_round.is_none())
                {
                    o.human_goal_authority = true;
                }
            }
            let mut completion = match self.model(session, run, &step, &snapshot).await {
                Ok(completion) => completion,
                Err(error)
                    if error
                        .data
                        .as_ref()
                        .and_then(|d| d["provider_code"].as_str())
                        == Some("context_window_exceeded") =>
                {
                    match self
                        .snapshot_main_for_overflow(
                            session, run, &step, &snapshot, auxiliary, reminder,
                        )
                        .await?
                    {
                        Some(recovery) => {
                            snapshot = recovery;
                            self.model(session, run, &step, &snapshot).await?
                        }
                        None => return Err(error),
                    }
                }
                Err(error) => return Err(error),
            };
            if crate::providers::continuation::enabled(&step.model.config)
                && let Some(frozen) = &step.progress
            {
                crate::providers::continuation::bind_progress(
                    &mut completion.message, &step.model.config, &snapshot.1,
                    &crate::progress::message(frozen)?,
                ).map_err(|error| problem("provider continuation progress cannot be preserved")
                    .with_data(json!({"reason":"provider_continuation_incompatible","provider_code":error.code()})))?;
            }
            if crate::providers::continuation::enabled(&step.model.config)
                && step.help_reminder.is_some()
            {
                let snapshot_id = snapshot.0;
                let reminder = self
                    .db(move |s| {
                        let history = all_events(s, session)?;
                        let snapshot = history
                            .iter()
                            .find(|event| {
                                event.event_id == snapshot_id && event.kind == "request.snapshot"
                            })
                            .ok_or_else(|| problem("missing frozen failure reminder snapshot"))?;
                        crate::failure_reminder::frozen_input(&snapshot.payload)
                    })
                    .await?;
                if let Some(reminder) = reminder {
                    crate::providers::continuation::bind_failure_reminder(
                        &mut completion.message, &step.model.config, &snapshot.1, &reminder,
                    ).map_err(|error| problem("provider continuation reminder cannot be preserved")
                        .with_data(json!({"reason":"provider_continuation_incompatible","provider_code":error.code()})))?;
                }
            }
            self.check_exposed_tools(session, run, &step, snapshot.0, &completion)
                .await?;
            let slots = call_slots(&completion.message)?;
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
                    if step.settings.kb_wrapup_reminder
                        && !kb_wrapup_sent
                        && !substantive_calls.is_empty()
                        && completion.finish_reason == "stop"
                        && self
                            .kb_wrapup_eligible(session, run, &step, &substantive_calls)
                            .await?
                    {
                        self.wait_control(session, run, step.id).await?;
                        let at = now();
                        let message = crate::kb::wrapup_message(&at)?;
                        self.append(
                            session,
                            "kb.wrapup.reminder",
                            json!({
                                "run_id":run,"step_id":step.id,"injected_at":at,"message":message,
                            }),
                        )
                        .await?;
                        kb_wrapup_sent = true;
                        empty = 0;
                    } else {
                        return Ok(if completion.finish_reason == "stop" {
                            TurnOutcome::NaturalCompleted
                        } else {
                            TurnOutcome::NonNaturalText
                        });
                    }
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
                let required_descriptions = self.required_descriptions(session, snapshot.0).await?;
                for slot in slots {
                    if !kb_wrapup_sent
                        && self.kb_available()
                        && matches!(
                            slot.name.split('.').next(),
                            Some("file" | "command" | "web" | "document" | "ssh" | "job")
                        )
                    {
                        substantive_calls.insert(slot.call_id.to_string());
                    }
                    // An individual failure must not strand later manifest slots.
                    if let Err(error) = self
                        .call_from_snapshot(
                            session,
                            run,
                            &step,
                            &slot,
                            Some((snapshot.0, required_descriptions.contains(&slot.name))),
                        )
                        .await
                    {
                        if self.is_poisoned() {
                            return Err(error);
                        }
                        self.settle(
                            session,
                            &slot,
                            synthetic("interrupted", "none"),
                            false,
                            false,
                        )
                        .await?;
                        if error
                            .data
                            .as_ref()
                            .is_some_and(|data| data["reason"] == "turn_tool_call_limit")
                        {
                            // The runner reconciles the unvisited slots before closing.
                            // Preserve the reason rather than losing it on the next step.
                            return Err(error);
                        }
                    }
                }
            }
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

    async fn kb_wrapup_eligible(
        &self,
        session: Uuid,
        run: Uuid,
        step: &Step,
        substantive_calls: &HashSet<String>,
    ) -> Result<bool, RpcError> {
        if !self.kb_available() || !step.model.capabilities.tools
            // A discretionary check must not consume an explicitly capped lifetime budget.
            || step.settings.cumulative.max_requests.is_some() || step.settings.cumulative.max_tokens.is_some()
        {
            return Ok(false);
        }
        {
            let c = self.lock();
            let Some(s) = c.sessions.get(&session) else {
                return Ok(false);
            };
            let Some(owner) = s.owner.as_ref().filter(|owner| owner.run == run) else {
                return Ok(false);
            };
            if s.team_read_only
                || s.noninteractive
                || owner.automatic_wake
                || s.controls.user_stopped
                || s.control_pending
                || s.controls.needs_review
                || (step.settings.max_steps > 0
                    && owner.steps >= u64::from(step.settings.max_steps))
                || (step.settings.max_requests > 0
                    && owner.requests >= u64::from(step.settings.max_requests))
                || (step.settings.max_tool_calls > 0
                    && owner.tools >= u64::from(step.settings.max_tool_calls))
                || owner.elapsed() >= Duration::from_secs(step.settings.max_turn_seconds)
            {
                return Ok(false);
            }
        }
        let calls = substantive_calls.clone();
        self.db(move |s| {
            if s.has_pending_inputs(session)? {
                return Ok(false);
            }
            let mut reads = 0_u64;
            let mut wrote = false;
            s.visit_observed_journal(session, |event| {
                if event.kind == "run.started" {
                    reads = 0;
                    wrote = false;
                } else if event.kind == "tool.result"
                    && event.payload["status"] == "completed"
                    && event.payload["call_id"]
                        .as_str()
                        .is_some_and(|id| calls.contains(id))
                {
                    match event.payload["effect"].as_str() {
                        Some("write" | "confirmed") => wrote = true,
                        Some("read") => reads += 1,
                        _ => {}
                    }
                }
                Ok(())
            })?;
            Ok(wrote || reads >= 3)
        })
        .await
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
