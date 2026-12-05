//! FR-LOOP-20 self-stop wake scheduling, seed and reminder injection.
use super::state::TurnOutcome;
use super::*;
use crate::plan::{Plan, plan_actionable};
use crate::storage::{INTERVAL_RULE_ID, TasknodeOccurrence, TasknodeWake};

#[derive(Clone, Debug)]
pub(super) struct WakeReminder {
    pub(super) wake_id: Uuid,
    pub(super) event_id: Uuid,
    pub(super) message: Value,
    /// Bound into the snapshot so recovery can finish delivery from the frozen
    /// auxiliary request after a crash. It is not an authority by itself.
    pub(super) metadata: Value,
}

#[derive(Clone, Debug)]
pub(super) struct OccurrenceInjection {
    pub occurrence_id: String,
    pub message: Value,
    pub metadata: Value,
}

#[derive(Debug)]
pub(super) enum WakeInjection {
    None,
    Cancelled,
    Ready(WakeReminder),
}

fn bounded_reminder_text(plan: &Plan) -> String {
    let mut text = format!(
        "The previous turn ended naturally. Plan revision {} still has unfinished work. Review progress and update the plan or continue working; the Harness will not mark nodes done automatically and this is not a new permission for external effects.\n",
        plan.revision
    );
    const MAX: usize = 4096;
    for item in plan.items.iter().filter(|item| item.status != "done") {
        let line = match item.status.as_str() {
            "blocked" => format!(
                "- {} [blocked]: waiting for {}; unblock when {}\n",
                item.title,
                item.waiting_for.as_deref().unwrap_or("unknown"),
                item.unblock_condition.as_deref().unwrap_or("unknown")
            ),
            status => format!("- {} [{}]\n", item.title, status),
        };
        const OMITTED: &str = "- ... (additional nodes omitted)\n";
        if text.len() + line.len() + OMITTED.len() > MAX {
            if text.len() + OMITTED.len() <= MAX {
                text.push_str(OMITTED);
            }
            break;
        }
        text.push_str(&line);
    }
    text
}

impl RuntimeService {
    pub(super) async fn schedule_natural_wake(
        &self,
        session: Uuid,
        run: Uuid,
        outcome: TurnOutcome,
        status: &str,
        reconciliation_ok: bool,
    ) -> Result<Option<TasknodeWake>, RpcError> {
        if outcome != TurnOutcome::NaturalCompleted || status != "completed" || !reconciliation_ok {
            return Ok(None);
        }
        if !self
            .db(move |s| Ok(s.pending_inputs(session)?.is_empty()))
            .await?
        {
            return Ok(None);
        }
        let snapshot = {
            let c = self.lock();
            let s = c
                .sessions
                .get(&session)
                .ok_or_else(|| problem("missing session"))?;
            if !s.hydrated
                || !s.is_active()
                || s.control_pending
                || s.management.is_some()
                || s.controls.user_stopped
                || s.controls.budget_exhausted
                || s.controls.needs_review
            {
                return Ok(None);
            }
            let o = s
                .owner
                .as_ref()
                .filter(|o| o.run == run && o.waiting.is_none() && o.question_waiting.is_none())
                .ok_or_else(|| problem("owner ended"))?;
            (o.steps, o.requests, o.tools, o.elapsed().as_millis() as u64)
        };
        let settings = self.live_settings().unattended_limits();
        if snapshot.0 >= u64::from(settings.max_steps)
            || snapshot.1 >= u64::from(settings.max_requests)
            || snapshot.2 >= u64::from(settings.max_tool_calls)
            || snapshot.3 >= settings.max_turn_seconds.saturating_mul(1000)
        {
            return Ok(None);
        }
        let plan = self.db(move |s| s.plan(session)).await?;
        if !plan_actionable(&plan.items) {
            return Ok(None);
        }
        let event_id = Uuid::new_v4();
        let wake = self
            .db(move |s| {
                s.enqueue_self_stop_wake(
                    session,
                    run,
                    plan.revision,
                    snapshot.0,
                    snapshot.1,
                    snapshot.2,
                    snapshot.3,
                    event_id,
                )
            })
            .await?;
        if matches!(wake.status.as_str(), "pending" | "claimed") {
            Ok(Some(wake))
        } else {
            Ok(None)
        }
    }

    fn wake_session_ready(&self, session: Uuid) -> bool {
        let c = self.lock();
        let Some(s) = c.sessions.get(&session) else {
            return false;
        };
        s.hydrated
            && s.owner.is_none()
            && s.is_active()
            && !s.control_pending
            && s.management.is_none()
            && !s.controls.user_stopped
            && !s.controls.budget_exhausted
            && !s.controls.needs_review
    }

    async fn cancel_wake_for_session(&self, session: Uuid, reason: &str) -> Result<(), RpcError> {
        self.cancel_unsettled_wakes(session, reason).await
    }

    /// Unified user/control cancellation: pending wakes are always cancelled,
    /// while a claimed wake with a committed snapshot is the delivery
    /// finalizer's authority and must not be turned into a conflicting cancel.
    /// Claimed rows without a snapshot binding are cancelled normally. The
    /// race where a snapshot commits just after this history read is closed by
    /// delivery finalization accepting claimed-or-cancelled rows.
    pub(super) async fn cancel_unsettled_wakes(
        &self,
        session: Uuid,
        reason: &str,
    ) -> Result<(), RpcError> {
        let reason = reason.to_owned();
        // One Store mutex critical section reads the committed snapshots and
        // updates the wake rows. A snapshot append therefore cannot land
        // between "no binding" and the cancel: it either wins first (the claim
        // is preserved for delivery finalization) or lands after the cancel
        // (cancelled+snapshot is still finalized by the runner/recovery path).
        self.db(move |s| {
            s.cancel_pending_wakes(session, &reason)?;
            let claimed: Vec<TasknodeWake> = s
                .list_wakes(session)?
                .into_iter()
                .filter(|wake| wake.status == "claimed")
                .collect();
            if claimed.is_empty() {
                return Ok(());
            }
            let history = all_events(s, session)?;
            for wake in claimed {
                if Self::snapshot_binding(&history, &wake).is_none() {
                    s.cancel_wake(wake.id, &reason)?;
                }
            }
            Ok(())
        })
        .await
    }

    pub(super) async fn start_pending_wake(
        self: &Arc<Self>,
        session: Uuid,
    ) -> Result<(), RpcError> {
        if !self.available() {
            return Ok(());
        }
        let has_pending_input = self
            .db(move |s| Ok(!s.pending_inputs(session)?.is_empty()))
            .await?;
        if has_pending_input {
            self.cancel_wake_for_session(session, "pending_user_input")
                .await?;
            self.kick(session);
            return Ok(());
        }
        let pending_approval = self
            .db(move |s| {
                Ok(s.list_approvals(session)?
                    .iter()
                    .any(|approval| approval.status == "pending"))
            })
            .await?;
        let pending_question = self
            .db(move |s| {
                Ok(s.list_questions(session, 200)?
                    .iter()
                    .any(|question| question.status == "pending"))
            })
            .await?;
        if pending_question {
            self.cancel_wake_for_session(session, "pending_question")
                .await?;
            return Ok(());
        }
        if pending_approval {
            self.cancel_wake_for_session(session, "pending_approval")
                .await?;
            return Ok(());
        }
        if !self.wake_session_ready(session) {
            self.cancel_wake_for_session(session, "wake_not_admitted")
                .await?;
            return Ok(());
        }
        let plan = self.db(move |s| s.plan(session)).await?;
        if !plan_actionable(&plan.items) {
            self.cancel_wake_for_session(session, "plan_not_actionable")
                .await?;
            return Ok(());
        }
        self.db(move |s| s.release_expired_wakes(session)).await?;
        let Some(wake) = self
            .db(move |s| s.claim_pending_wake(session, 60_000))
            .await?
        else {
            return Ok(());
        };
        // Claim is not authority: recheck under coord before creating an owner.
        // Revoke rather than requeue so a user turn or stop cannot resurrect it.
        if !self.wake_session_ready(session) {
            self.db(move |s| s.cancel_wake(wake.id, "wake_admission_revoked"))
                .await?;
            return Ok(());
        }
        // A user submit can win after the first check; pending input always wins.
        if !self
            .db(move |s| Ok(s.pending_inputs(session)?.is_empty()))
            .await?
        {
            self.db(move |s| s.cancel_wake(wake.id, "pending_user_input"))
                .await?;
            self.kick(session);
            return Ok(());
        }
        let source_turn_id = wake.source_turn_id;
        let source_completed = self
            .db(move |s| {
                Ok(s.list_runs(session)?
                    .iter()
                    .any(|run| run.id == source_turn_id && run.status == "completed"))
            })
            .await?;
        if !source_completed {
            let id = wake.id;
            self.db(move |s| s.cancel_wake(id, "source_run_not_completed"))
                .await?;
            return Ok(());
        }
        let settings = self.live_settings().unattended_limits();
        let over = wake.steps_used >= u64::from(settings.max_steps)
            || wake.requests_used >= u64::from(settings.max_requests)
            || wake.tools_used >= u64::from(settings.max_tool_calls)
            || wake.active_ms >= settings.max_turn_seconds.saturating_mul(1000);
        if over {
            let id = wake.id;
            self.db(move |s| s.cancel_wake(id, "budget_exhausted"))
                .await?;
            self.flag(session, ControlFlag::BudgetExhausted).await?;
            return Ok(());
        }
        let run = Uuid::new_v4();
        let id = wake.id;
        if self.db(move |s| s.attach_wake_run(id, run)).await.is_err() {
            self.db(move |s| s.cancel_wake(id, "claim_failed")).await?;
            return Ok(());
        }
        #[cfg(test)]
        {
            let gate = self
                .wake_admission_gate
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .clone();
            if let Some(gate) = gate {
                gate.entered.notify_one();
                gate.release.notified().await;
            }
        }
        // User actions can cancel this claimed row while the gate above is
        // paused. Re-read the durable wake and pending input before touching
        // the coordinator; a cancelled wake must not create even a NoWork run.
        let current = self.db(move |s| s.wake(id)).await?;
        if current
            .as_ref()
            .is_none_or(|wake| wake.status != "claimed" || wake.claimed_run_id != Some(run))
        {
            return Ok(());
        }
        if !self
            .db(move |s| Ok(s.pending_inputs(session)?.is_empty()))
            .await?
        {
            self.cancel_unsettled_wakes(session, "pending_user_input")
                .await?;
            self.kick(session);
            return Ok(());
        }
        // Recheck and assign in the SAME coordinator critical section. A user
        // kick that won after the earlier checks must never be overwritten.
        let workspace_lease = match self.workspace_gate.execute() {
            Ok(lease) => lease,
            Err(_) => {
                self.db(move |s| s.cancel_wake(id, "workspace_inactive"))
                    .await?;
                return Ok(());
            }
        };
        let admitted = {
            let mut c = self.lock();
            match c.sessions.get_mut(&session) {
                Some(s)
                    if s.owner.is_none()
                        && s.hydrated
                        && s.is_active()
                        && !s.control_pending
                        && s.management.is_none()
                        && !s.controls.user_stopped
                        && !s.controls.budget_exhausted
                        && !s.controls.needs_review =>
                {
                    s.owner = Some(Owner {
                        _workspace: workspace_lease,
                        run,
                        generation: self.generation,
                        step: None,
                        frozen_model: None,
                        settings: self.live_settings(),
                        cancel: CancellationToken::new(),
                        steps: wake.steps_used,
                        requests: wake.requests_used,
                        tools: wake.tools_used,
                        active_since: Instant::now(),
                        active_elapsed: Duration::from_millis(wake.active_ms),
                        paused: false,
                        permits: HashMap::new(),
                        waiting: None,
                        question_waiting: None,
                        automatic_wake: true,
                        human_goal_authority: false,
                        goal_round: None,
                        goal_admitted: false,
                        goal_touched: false,
                        wake: Some(wake.id),
                        attempted_inputs: HashSet::new(),
                    });
                    true
                }
                _ => false,
            }
        };
        if !admitted {
            self.db(move |s| s.cancel_wake(id, "wake_admission_revoked"))
                .await?;
            return Ok(());
        }
        #[cfg(test)]
        {
            let gate = self
                .wake_final_gate
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .clone();
            if let Some(gate) = gate {
                gate.entered.notify_one();
                gate.release.notified().await;
            }
        }
        // Final durable fence: a user cancel may have raced the lock. Undo the
        // transient owner instead of starting a meaningless continuation run.
        let still_claimed = self
            .db(move |s| {
                Ok(s.wake(id)?.is_some_and(|wake| {
                    wake.status == "claimed" && wake.claimed_run_id == Some(run)
                }))
            })
            .await?;
        if !still_claimed {
            {
                let mut c = self.lock();
                if let Some(s) = c.sessions.get_mut(&session)
                    && s.owner.as_ref().is_some_and(|owner| owner.run == run)
                {
                    s.owner = None;
                }
            }
            self.changed.notify_waiters();
            // A submit may have cancelled the claim after seeing this
            // transient owner, so its earlier kick was a no-op. The user input
            // must not be left ownerless.
            let pending_input = self
                .db(move |s| Ok(!s.pending_inputs(session)?.is_empty()))
                .await?;
            if pending_input {
                self.kick(session);
            }
            return Ok(());
        }
        let pending_input = self
            .db(move |s| Ok(!s.pending_inputs(session)?.is_empty()))
            .await?;
        if pending_input {
            {
                let mut c = self.lock();
                if let Some(s) = c.sessions.get_mut(&session)
                    && s.owner.as_ref().is_some_and(|owner| owner.run == run)
                {
                    s.owner = None;
                }
            }
            self.changed.notify_waiters();
            self.cancel_unsettled_wakes(session, "pending_user_input")
                .await?;
            self.kick(session);
            return Ok(());
        }
        // Stop or submit can land after the final input fence and before the
        // runner exists. Re-read the durable claim and controls; never spawn a
        // continuation that would create an empty NoWork run. A queued submit
        // gets its own ordinary owner instead.
        let still_claimed = self
            .db(move |s| {
                Ok(s.wake(id)?.is_some_and(|wake| {
                    wake.status == "claimed" && wake.claimed_run_id == Some(run)
                }))
            })
            .await?;
        let pending_input = self
            .db(move |s| Ok(!s.pending_inputs(session)?.is_empty()))
            .await?;
        let stopped = {
            let c = self.lock();
            c.sessions.get(&session).is_some_and(|s| {
                s.controls.user_stopped || s.control_pending || self.closing.load(Ordering::SeqCst)
            })
        };
        if !still_claimed || pending_input || stopped {
            {
                let mut c = self.lock();
                if let Some(s) = c.sessions.get_mut(&session)
                    && s.owner.as_ref().is_some_and(|owner| owner.run == run)
                {
                    s.owner = None;
                }
            }
            self.changed.notify_waiters();
            if pending_input {
                self.cancel_unsettled_wakes(session, "pending_user_input")
                    .await?;
                if !stopped {
                    self.kick(session);
                }
            }
            return Ok(());
        }
        #[cfg(test)]
        {
            let gate = self
                .wake_spawn_gate
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .clone();
            if let Some(gate) = gate {
                gate.entered.notify_one();
                gate.release.notified().await;
            }
        }
        self.spawn_runner(session, run);
        Ok(())
    }

    pub(super) async fn activate_ready(self: &Arc<Self>) {
        let sessions: Vec<_> = self.lock().sessions.keys().copied().collect();
        for session in sessions {
            if !self.available() {
                return;
            }
            let pending_input = self
                .db(move |s| Ok(!s.pending_inputs(session)?.is_empty()))
                .await
                .unwrap_or(false);
            if pending_input {
                let _ = self
                    .cancel_wake_for_session(session, "pending_user_input")
                    .await;
                self.kick(session);
                continue;
            }
            let _ = self.start_pending_wake(session).await;
        }
    }

    /// Recovery never starts a turn. A claimed wake is finalized only from a
    /// committed snapshot that binds the exact reminder auxiliary; otherwise it
    /// is cancelled (unknown/failed) and unbound reminder rows never become
    /// history.
    pub(super) async fn recover_tasknode_wakes(&self, session: Uuid) -> Result<(), RpcError> {
        let (wakes, snapshots, injected) = self
            .db(move |store| {
                let wakes = store.list_wakes(session)?;
                let mut snapshots = HashMap::new();
                let mut injected = HashSet::new();
                let pending: HashMap<_, _> = wakes
                    .iter()
                    .filter(|wake| wake.status != "delivered")
                    .map(|wake| (wake.id, wake))
                    .collect();
                if !pending.is_empty() {
                    let event_ids: HashSet<_> =
                        pending.values().filter_map(|wake| wake.event_id).collect();
                    store.visit_observed_journal(session, |event| {
                        if event.kind == "reminder.injected" && event_ids.contains(&event.event_id)
                        {
                            injected.insert(event.event_id);
                        }
                        if event.kind == "request.snapshot"
                            && let Some(wake) = event.payload["reminder"]["wake_id"]
                                .as_str()
                                .and_then(|id| Uuid::parse_str(id).ok())
                                .and_then(|id| pending.get(&id))
                            && Self::snapshot_binding(std::slice::from_ref(event), wake).is_some()
                        {
                            snapshots.entry(wake.id).or_insert_with(|| event.clone());
                        }
                        Ok(())
                    })?;
                }
                Ok((wakes, snapshots, injected))
            })
            .await?;
        if wakes.iter().all(|wake| wake.status == "delivered") {
            return self.db(move |s| s.release_expired_wakes(session)).await;
        }
        let runs = self.db(move |s| s.list_runs(session)).await?;
        let plan = self.db(move |s| s.plan(session)).await?;
        let actionable = plan_actionable(&plan.items);
        let controls = self.db(move |s| s.controls(session)).await?;
        let active = self
            .db(move |s| Ok(s.session_metadata(session)?.lifecycle == SessionLifecycle::Active))
            .await?;
        let pending_approval = self
            .db(move |s| {
                Ok(s.list_approvals(session)?
                    .iter()
                    .any(|approval| approval.status == "pending"))
            })
            .await?;
        for wake in wakes {
            if wake.status == "delivered" {
                continue;
            }
            if wake.status == "cancelled" {
                // Cancellation may race a committed snapshot. The snapshot is
                // still authoritative: finish its delivery chain instead of
                // leaving an unbound reminder or a delivery-less history.
                if let Some(snapshot) = snapshots.get(&wake.id)
                    && self
                        .deliver_from_snapshot(session, &wake, snapshot)
                        .await
                        .is_err()
                {
                    return Err(problem("cancelled snapshot delivery finalization failed"));
                }
                continue;
            }
            // A committed auxiliary snapshot is the only authority that can
            // reconstruct/finish reminder delivery without a live runner.
            if let Some(snapshot) = snapshots.get(&wake.id) {
                self.deliver_from_snapshot(session, &wake, snapshot).await?;
                continue;
            }
            let source_completed = runs
                .iter()
                .any(|run| run.id == wake.source_turn_id && run.status == "completed");
            if !source_completed {
                self.db(move |s| s.cancel_wake(wake.id, "source_run_not_completed"))
                    .await?;
                continue;
            }
            if wake.status != "claimed" {
                let reason = if !active {
                    Some("session_not_active")
                } else if controls.user_stopped
                    || controls.budget_exhausted
                    || controls.needs_review
                    || pending_approval
                {
                    Some("controls_blocked")
                } else if !actionable {
                    Some("plan_not_actionable")
                } else {
                    None
                };
                if let Some(reason) = reason {
                    self.db(move |s| s.cancel_wake(wake.id, reason)).await?;
                }
                continue;
            }
            let Some(run_id) = wake.claimed_run_id else {
                // No executor ever attached a run. If a reminder was injected,
                // do not requeue it; otherwise it is safe to release immediately.
                if wake.event_id.is_some_and(|id| injected.contains(&id)) {
                    self.db(move |s| s.cancel_wake(wake.id, "state_unknown"))
                        .await?;
                } else {
                    self.db(move |s| s.release_wake(wake.id)).await?;
                }
                continue;
            };
            let Some(run) = runs.iter().find(|run| run.id == run_id) else {
                self.db(move |s| s.cancel_wake(wake.id, "continuation_run_missing"))
                    .await?;
                continue;
            };
            let reason = if run.status != "completed" {
                "continuation_interrupted"
            } else {
                "state_unknown"
            };
            self.db(move |s| s.cancel_wake(wake.id, reason)).await?;
        }
        self.db(move |s| s.release_expired_wakes(session)).await?;
        Ok(())
    }

    fn snapshot_binding<'a>(
        history: &'a [JournalEvent],
        wake: &TasknodeWake,
    ) -> Option<&'a JournalEvent> {
        let event_id = wake.event_id?;
        let run = wake.claimed_run_id?;
        history.iter().find(|event| {
            event.kind == "request.snapshot"
                && event.payload["purpose"] == "main"
                && event.payload["run_id"] == run.to_string()
                && event.payload["reminder"]["wake_id"] == wake.id.to_string()
                && event.payload["reminder"]["event_id"] == event_id.to_string()
        })
    }

    async fn verify_snapshot_binding(
        &self,
        session: Uuid,
        snapshot: &JournalEvent,
        metadata: &Value,
    ) -> Result<bool, RpcError> {
        if metadata["target_agent_id"] != session.to_string()
            || metadata["run_id"] != snapshot.payload["run_id"]
            || metadata["timezone"] != "UTC"
            || metadata["rule_id"] != "tasknode.self_stop"
            || metadata["trigger"] != "self_stop"
            || metadata["kind"] != "tasknode"
        {
            return Ok(false);
        }
        let created = metadata["created_at"]
            .as_str()
            .ok_or_else(|| problem("missing reminder creation time"))?;
        let injected = metadata["injected_at"]
            .as_str()
            .ok_or_else(|| problem("missing reminder injection time"))?;
        let text = metadata["text"]
            .as_str()
            .ok_or_else(|| problem("missing reminder text"))?;
        let expected = crate::context::render_harness_message(
            crate::context::HarnessOrigin::SystemReminder,
            created,
            injected,
            text,
        )?;
        let Some(reference) = snapshot.payload.get("auxiliary_messages_asset") else {
            return Ok(false);
        };
        let reference: crate::journal::AssetRef = serde_json::from_value(reference.clone())
            .map_err(|_| problem("invalid auxiliary asset reference"))?;
        let bytes = self.db(move |s| s.read_asset(&reference)).await?;
        let messages: Vec<Value> = serde_json::from_slice(&bytes)
            .map_err(|_| problem("invalid auxiliary message asset"))?;
        Ok(messages.len() == 1 && messages[0] == expected)
    }

    async fn deliver_from_snapshot(
        &self,
        session: Uuid,
        wake: &TasknodeWake,
        snapshot: &JournalEvent,
    ) -> Result<(), RpcError> {
        let metadata = snapshot.payload["reminder"].clone();
        if !self
            .verify_snapshot_binding(session, snapshot, &metadata)
            .await?
        {
            return Err(problem("snapshot reminder auxiliary mismatch"));
        }
        let wake_id = wake.id;
        let event_id = wake
            .event_id
            .ok_or_else(|| problem("wake has no reminder event identity"))?;
        let expected = crate::context::render_harness_message(
            crate::context::HarnessOrigin::SystemReminder,
            metadata["created_at"]
                .as_str()
                .ok_or_else(|| problem("missing reminder creation time"))?,
            metadata["injected_at"]
                .as_str()
                .ok_or_else(|| problem("missing reminder injection time"))?,
            metadata["text"]
                .as_str()
                .ok_or_else(|| problem("missing reminder text"))?,
        )?;
        let injected_at = metadata["injected_at"]
            .as_str()
            .ok_or_else(|| problem("missing reminder injection time"))?
            .to_owned();
        let existing_history = self.history(session).await?;
        let reminder_event_exists = existing_history
            .iter()
            .any(|event| event.kind == "reminder.injected" && event.event_id == event_id);
        if !reminder_event_exists
            && existing_history.iter().any(|event| {
                event.kind == "injection.delivered"
                    && event.payload["message_id"] == event_id.to_string()
            })
        {
            return Err(problem("delivery exists without a durable reminder"));
        }
        let reminder = match self.db(move |s| s.event_status(session, event_id)).await? {
            Some(event) => {
                if event.kind != "reminder.injected"
                    || event.payload["message"] != expected
                    || event.payload["target_agent_id"] != session.to_string()
                    || event.seq.parse::<u64>().unwrap_or(0)
                        <= snapshot.seq.parse::<u64>().unwrap_or(u64::MAX)
                    || !crate::projection::reminder_metadata_matches(
                        &metadata,
                        &event.payload,
                        &snapshot.payload["run_id"],
                    )
                {
                    return Err(problem("invalid durable reminder binding"));
                }
                event
            }
            None => {
                let mut payload = metadata;
                if let Some(object) = payload.as_object_mut() {
                    object.remove("wake_id");
                    object.remove("event_id");
                    object.remove("run_id");
                }
                payload["message"] = expected;
                self.append_id(session, event_id, "reminder.injected", payload)
                    .await?
            }
        };
        let related: Vec<_> = self
            .history(session)
            .await?
            .into_iter()
            .filter(|event| {
                event.kind == "injection.delivered"
                    && (event.payload["message_id"] == reminder.event_id.to_string()
                        || event.payload["source_event_seq"] == reminder.seq
                        || event.payload["snapshot_event_id"] == snapshot.event_id.to_string())
            })
            .collect();
        if related.len() > 1 {
            return Err(problem("duplicate durable delivery"));
        }
        if let Some(prior) = related.first() {
            if prior.payload["message_id"] != reminder.event_id.to_string()
                || prior.payload["target_agent_id"] != session.to_string()
                || prior.payload["snapshot_event_id"] != snapshot.event_id.to_string()
                || prior.payload["source_event_seq"] != reminder.seq
                || prior.payload["rendered_content_ref"] != reminder.event_id.to_string()
                || prior.payload["injected_at"].as_str() != Some(injected_at.as_str())
                || prior.payload["timezone"] != "UTC"
                || prior.seq.parse::<u64>().unwrap_or(0)
                    <= reminder.seq.parse::<u64>().unwrap_or(u64::MAX)
            {
                return Err(problem("invalid durable delivery binding"));
            }
        } else {
            self.append(
                session,
                "injection.delivered",
                json!({
                    "source_event_seq":reminder.seq,
                    "message_id":reminder.event_id,
                    "target_agent_id":session,
                    "snapshot_event_id":snapshot.event_id,
                    "injected_at":injected_at,
                    "timezone":"UTC",
                    "rendered_content_ref":reminder.event_id,
                }),
            )
            .await?;
        }
        let step_id = snapshot.payload["step_id"]
            .as_str()
            .and_then(|value| Uuid::parse_str(value).ok())
            .ok_or_else(|| problem("missing reminder delivery step"))?;
        let delivered_at = injected_at.clone();
        self.db(move |s| {
            s.mark_wake_delivered_with_baseline(wake_id, session, &delivered_at, step_id)
        })
        .await
    }

    pub(super) async fn inject_pending_wake(
        &self,
        session: Uuid,
        run: Uuid,
        step: &Step,
    ) -> Result<WakeInjection, RpcError> {
        let wake_id = {
            let c = self.lock();
            c.sessions
                .get(&session)
                .and_then(|s| s.owner.as_ref())
                .filter(|o| o.run == run)
                .and_then(|o| o.wake)
        };
        let Some(wake_id) = wake_id else {
            return Ok(WakeInjection::None);
        };
        let clear = |service: &Self| {
            if let Some(s) = service.lock().sessions.get_mut(&session)
                && let Some(o) = s.owner.as_mut()
                && o.wake == Some(wake_id)
            {
                o.wake = None;
            }
        };
        let Some(wake) = self.db(move |s| s.wake(wake_id)).await? else {
            clear(self);
            return Ok(WakeInjection::Cancelled);
        };
        if wake.status != "claimed" || wake.claimed_run_id != Some(run) {
            clear(self);
            return Ok(WakeInjection::Cancelled);
        }
        if !self
            .db(move |s| Ok(s.pending_inputs(session)?.is_empty()))
            .await?
        {
            self.db(move |s| s.cancel_wake(wake_id, "pending_user_input"))
                .await?;
            clear(self);
            return Ok(WakeInjection::Cancelled);
        }
        let ready = {
            let c = self.lock();
            c.sessions.get(&session).is_some_and(|s| {
                s.is_active()
                    && !s.control_pending
                    && s.management.is_none()
                    && !s.controls.user_stopped
                    && !s.controls.budget_exhausted
                    && !s.controls.needs_review
                    && s.owner.as_ref().is_some_and(|o| {
                        o.run == run && o.waiting.is_none() && o.question_waiting.is_none()
                    })
            })
        };
        if !ready {
            self.db(move |s| s.cancel_wake(wake_id, "wake_control_revoked"))
                .await?;
            clear(self);
            return Ok(WakeInjection::Cancelled);
        }
        let plan = self.db(move |s| s.plan(session)).await?;
        if !plan_actionable(&plan.items) {
            self.db(move |s| s.cancel_wake(wake_id, "plan_not_actionable"))
                .await?;
            clear(self);
            return Ok(WakeInjection::Cancelled);
        }
        let text = bounded_reminder_text(&plan);
        // The wake enqueue time is authoritative for created_at; the physical
        // request injection time is a separate observation. Nothing is journaled
        // until the enclosing snapshot succeeds.
        let created_at = wake.created_at.clone();
        let injected_at = now_micros();
        let message = crate::context::render_harness_message(
            crate::context::HarnessOrigin::SystemReminder,
            &created_at,
            &injected_at,
            &text,
        )?;
        let event_id = wake.event_id.unwrap_or_else(Uuid::new_v4);
        let metadata = json!({
            "wake_id":wake.id,
            "event_id":event_id,
            "run_id":run,
            "rule_id":"tasknode.self_stop",
            "trigger":"self_stop",
            "source_turn_id":wake.source_turn_id,
            "tasknode_revision":plan.revision,
            "kind":"tasknode",
            "text":text,
            "target_agent_id":session,
            "created_at":created_at,
            "injected_at":injected_at,
            "timezone":"UTC",
        });
        let _ = step;
        Ok(WakeInjection::Ready(WakeReminder {
            wake_id,
            event_id,
            message,
            metadata,
        }))
    }

    /// Called only after `snapshot_with` committed the auxiliary reminder.
    /// Snapshot < reminder < delivery is the durable order.
    pub(super) async fn deliver_pending_wake(
        &self,
        session: Uuid,
        snapshot_event_id: Uuid,
        injection: WakeInjection,
    ) -> Result<(), RpcError> {
        let WakeInjection::Ready(reminder) = injection else {
            return Ok(());
        };
        let wake_id = reminder.wake_id;
        let event_id = reminder.event_id;
        let wake = self
            .db(move |s| s.wake(wake_id))
            .await?
            .ok_or_else(|| problem("missing reminder wake"))?;
        if !matches!(wake.status.as_str(), "claimed" | "cancelled" | "delivered") {
            return Err(problem("wake is not deliverable"));
        }
        let history = self.history(session).await?;
        let Some(binding) = Self::snapshot_binding(&history, &wake) else {
            return Err(problem("delivery snapshot is not the committed binding"));
        };
        if binding.event_id != snapshot_event_id || binding.payload["reminder"] != reminder.metadata
        {
            return Err(problem("delivery snapshot is not the committed binding"));
        }
        if !self
            .verify_snapshot_binding(session, binding, &reminder.metadata)
            .await?
        {
            return Err(problem("delivery snapshot auxiliary is not verified"));
        }
        let snapshot_seq = self
            .db(move |s| s.event_status(session, snapshot_event_id))
            .await?
            .filter(|event| event.kind == "request.snapshot")
            .ok_or_else(|| problem("missing reminder snapshot"))?
            .seq
            .parse::<u64>()
            .map_err(|_| problem("invalid reminder snapshot sequence"))?;
        let event_seq = match self.db(move |s| s.event_status(session, event_id)).await? {
            Some(event) => {
                if event.kind != "reminder.injected"
                    || event.seq.parse::<u64>().unwrap_or(0) <= snapshot_seq
                {
                    self.poison();
                    return Err(problem("wake event identity conflict"));
                }
                if event.payload["message"] != reminder.message
                    || event.payload["target_agent_id"] != session.to_string()
                    || !crate::projection::reminder_metadata_matches(
                        &binding.payload["reminder"],
                        &event.payload,
                        &binding.payload["run_id"],
                    )
                {
                    return Err(problem("invalid durable reminder binding"));
                }
                event.seq
            }
            None => {
                let mut payload = reminder.metadata.clone();
                if let Some(object) = payload.as_object_mut() {
                    object.remove("wake_id");
                    object.remove("event_id");
                    object.remove("run_id");
                }
                payload["message"] = reminder.message;
                self.append_id(session, event_id, "reminder.injected", payload)
                    .await?
                    .seq
            }
        };
        let injected_at = reminder.metadata["injected_at"]
            .as_str()
            .ok_or_else(|| problem("missing reminder injection time"))?
            .to_owned();
        let related: Vec<_> = self
            .history(session)
            .await?
            .into_iter()
            .filter(|event| {
                event.kind == "injection.delivered"
                    && (event.payload["message_id"] == event_id.to_string()
                        || event.payload["source_event_seq"] == event_seq
                        || event.payload["snapshot_event_id"] == snapshot_event_id.to_string())
            })
            .collect();
        if related.len() > 1 {
            return Err(problem("duplicate durable delivery"));
        }
        if let Some(prior) = related.first() {
            if prior.payload["message_id"] != event_id.to_string()
                || prior.payload["target_agent_id"] != session.to_string()
                || prior.payload["snapshot_event_id"] != snapshot_event_id.to_string()
                || prior.payload["source_event_seq"] != event_seq
                || prior.payload["rendered_content_ref"] != event_id.to_string()
                || prior.payload["injected_at"] != injected_at
                || prior.payload["timezone"] != "UTC"
                || prior.seq.parse::<u64>().unwrap_or(0)
                    <= event_seq.parse::<u64>().unwrap_or(u64::MAX)
            {
                return Err(problem("delivery identity conflict"));
            }
        } else {
            self.append(
                session,
                "injection.delivered",
                json!({
                    "source_event_seq":event_seq,
                    "message_id":event_id,
                    "target_agent_id":session,
                    "snapshot_event_id":snapshot_event_id,
                    "injected_at":injected_at,
                    "timezone":"UTC",
                    "rendered_content_ref":event_id,
                }),
            )
            .await?;
        }
        let step_id = binding.payload["step_id"]
            .as_str()
            .and_then(|value| Uuid::parse_str(value).ok())
            .ok_or_else(|| problem("missing reminder delivery step"))?;
        let delivered_at = injected_at.clone();
        self.db(move |s| {
            s.mark_wake_delivered_with_baseline(wake_id, session, &delivered_at, step_id)
        })
        .await?;
        if let Some(s) = self.lock().sessions.get_mut(&session)
            && let Some(o) = s.owner.as_mut()
            && o.wake == Some(wake_id)
        {
            o.wake = None;
        }
        Ok(())
    }

    /// Runner finalization must never leave an undelivered claimed wake behind.
    /// A committed reminder snapshot is authoritative and is finalized; without
    /// one the wake is cancelled with the failure reason.
    pub(super) async fn settle_undelivered_wake(
        &self,
        session: Uuid,
        run: Uuid,
        reason: &str,
    ) -> Result<(), RpcError> {
        let wake_id = {
            let c = self.lock();
            c.sessions
                .get(&session)
                .and_then(|s| s.owner.as_ref())
                .filter(|o| o.run == run)
                .and_then(|o| o.wake)
        };
        let reason = reason.to_owned();
        let Some(wake_id) = wake_id else {
            return Ok(());
        };
        let Some(wake) = self.db(move |s| s.wake(wake_id)).await? else {
            return Ok(());
        };
        if wake.status == "delivered" {
            return Ok(());
        }
        let same_run = wake.claimed_run_id == Some(run);
        if wake.status != "claimed" && wake.status != "cancelled" {
            return Ok(());
        }
        let history = self.history(session).await?;
        if same_run && let Some(snapshot) = Self::snapshot_binding(&history, &wake) {
            self.deliver_from_snapshot(session, &wake, snapshot).await?;
            if let Some(s) = self.lock().sessions.get_mut(&session)
                && let Some(o) = s.owner.as_mut()
                && o.wake == Some(wake_id)
            {
                o.wake = None;
            }
            return Ok(());
        }
        if wake.status == "claimed" && same_run {
            self.db(move |s| s.cancel_wake(wake_id, &reason)).await?;
        }
        if let Some(s) = self.lock().sessions.get_mut(&session)
            && let Some(o) = s.owner.as_mut()
            && o.wake == Some(wake_id)
        {
            o.wake = None;
        }
        Ok(())
    }
}

impl RuntimeService {
    fn step_has_plan_set(&self, step: &Step) -> bool {
        self.main_registry(step)
            .iter()
            .any(|tool| tool["function"]["name"] == "task.plan.set")
    }

    fn occurrence_snapshot_binding<'a>(
        history: &'a [JournalEvent],
        occurrence: &TasknodeOccurrence,
    ) -> Option<&'a JournalEvent> {
        let event_id = occurrence.event_id?;
        history.iter().find(|event| {
            event.kind == "request.snapshot"
                && event.payload["purpose"] == "main"
                && event.payload["reminder"]["rule_id"] == INTERVAL_RULE_ID
                && event.payload["reminder"]["occurrence_id"] == occurrence.occurrence_id.as_str()
                && event.payload["reminder"]["event_id"] == event_id.to_string()
        })
    }

    async fn verify_occurrence_snapshot(
        &self,
        session: Uuid,
        snapshot: &JournalEvent,
        metadata: &Value,
    ) -> Result<bool, RpcError> {
        if snapshot.payload["purpose"] != "main"
            || metadata.get("wake_id").is_some()
            || metadata["target_agent_id"] != session.to_string()
            || metadata["run_id"] != snapshot.payload["run_id"]
            || metadata["rule_id"] != INTERVAL_RULE_ID
            || metadata["trigger"] != "interval"
            || metadata["kind"] != "time"
            || metadata["timezone"] != "UTC"
            || metadata["occurrence_id"] != metadata["due_at"]
            || metadata["source_turn_id"] != snapshot.payload["run_id"]
            || metadata["interval_sec"].as_u64().is_none_or(|interval| {
                !(crate::plan::MIN_PLAN_REMINDER_INTERVAL_SEC
                    ..=crate::plan::MAX_PLAN_REMINDER_INTERVAL_SEC)
                    .contains(&interval)
            })
            || metadata["tasknode_revision"].as_u64().is_none()
        {
            return Ok(false);
        }
        let created = metadata["created_at"]
            .as_str()
            .ok_or_else(|| problem("missing occurrence creation time"))?;
        let injected = metadata["injected_at"]
            .as_str()
            .ok_or_else(|| problem("missing occurrence injection time"))?;
        let text = metadata["text"]
            .as_str()
            .ok_or_else(|| problem("missing occurrence text"))?;
        if text.is_empty()
            || text.len() > 4096
            || chrono::DateTime::parse_from_rfc3339(created).is_err()
            || chrono::DateTime::parse_from_rfc3339(injected).is_err()
            || metadata["due_at"]
                .as_str()
                .is_none_or(|due| chrono::DateTime::parse_from_rfc3339(due).is_err())
        {
            return Ok(false);
        }
        let expected = crate::context::render_harness_message(
            crate::context::HarnessOrigin::SystemReminder,
            created,
            injected,
            text,
        )?;
        let Some(reference) = snapshot.payload.get("auxiliary_messages_asset") else {
            return Ok(false);
        };
        let reference: crate::journal::AssetRef = serde_json::from_value(reference.clone())
            .map_err(|_| problem("invalid occurrence auxiliary reference"))?;
        let bytes = self.db(move |s| s.read_asset(&reference)).await?;
        let messages: Vec<Value> = serde_json::from_slice(&bytes)
            .map_err(|_| problem("invalid occurrence auxiliary asset"))?;
        Ok(messages.len() == 1 && messages[0] == expected)
    }

    async fn cancel_unbound_occurrences(
        &self,
        session: Uuid,
        history: &[JournalEvent],
    ) -> Result<(), RpcError> {
        for occurrence in self.db(move |s| s.list_occurrences(session)).await? {
            if matches!(occurrence.status.as_str(), "pending" | "claimed")
                && Self::occurrence_snapshot_binding(history, &occurrence).is_none()
            {
                let id = occurrence.occurrence_id.clone();
                self.db(move |s| s.cancel_unbound_occurrence(session, &id))
                    .await?;
            }
        }
        Ok(())
    }

    pub(super) fn bounded_interval_text(plan: &Plan, interval_sec: u64, due_at: &str) -> String {
        let mut text = format!(
            "The task plan still has unfinished work. Periodic reminder interval {}s is due at {}. Plan revision {}. Review progress and update the plan or continue working; the Harness will not mark nodes done automatically and this is not a new permission for external effects.\n",
            interval_sec, due_at, plan.revision
        );
        const MAX: usize = 4096;
        for item in plan.items.iter().filter(|item| item.status != "done") {
            let line = match item.status.as_str() {
                "blocked" => format!(
                    "- {} [blocked]: waiting for {}; unblock when {}\n",
                    item.title,
                    item.waiting_for.as_deref().unwrap_or(""),
                    item.unblock_condition.as_deref().unwrap_or("")
                ),
                status => format!("- {} [{}]\n", item.title, status),
            };
            const OMITTED: &str = "- ...\n";
            if text.len() + line.len() + OMITTED.len() > MAX {
                if text.len() + OMITTED.len() <= MAX {
                    text.push_str(OMITTED);
                }
                break;
            }
            text.push_str(&line);
        }
        text
    }

    pub(super) async fn inject_due_occurrence(
        &self,
        session: Uuid,
        run: Uuid,
        step: &Step,
    ) -> Result<Option<OccurrenceInjection>, RpcError> {
        let allowed = {
            let c = self.lock();
            c.sessions.get(&session).is_some_and(|s| {
                s.hydrated
                    && s.is_active()
                    && s.owner.as_ref().is_some_and(|owner| {
                        owner.run == run
                            && owner.step == Some(step.id)
                            && owner.waiting.is_none()
                            && owner.question_waiting.is_none()
                    })
                    && !s.control_pending
                    && s.management.is_none()
                    && !s.controls.user_stopped
                    && !s.controls.budget_exhausted
                    && !s.controls.needs_review
            })
        };
        if !allowed {
            return Ok(None);
        }
        // Expired claimed rows are recoverable audit state, not a new wake:
        // clear the stale lease on this active step before reuse.
        self.db(move |s| s.release_expired_occurrences(session))
            .await?;
        if !self.step_has_plan_set(step) {
            return Ok(None);
        }
        let plan = self.db(move |s| s.plan(session)).await?;
        let history = self.history(session).await?;
        let occurrences = self.db(move |s| s.list_occurrences(session)).await?;
        let mut settled = false;
        for occurrence in occurrences.iter().filter(|occurrence| {
            matches!(
                occurrence.status.as_str(),
                "pending" | "claimed" | "cancelled"
            )
        }) {
            if let Some(snapshot) = Self::occurrence_snapshot_binding(&history, occurrence) {
                self.finalize_occurrence(session, occurrence, snapshot)
                    .await?;
                settled = true;
            }
        }
        if settled {
            return Ok(None);
        }
        if !plan_actionable(&plan.items) {
            self.cancel_unbound_occurrences(session, &history).await?;
            return Ok(None);
        }
        let interval_sec = plan.reminder_interval_sec;
        if !(crate::plan::MIN_PLAN_REMINDER_INTERVAL_SEC
            ..=crate::plan::MAX_PLAN_REMINDER_INTERVAL_SEC)
            .contains(&interval_sec)
        {
            return Ok(None);
        }
        let Some(last) = plan
            .last_reminded_at
            .as_deref()
            .and_then(|value| chrono::DateTime::parse_from_rfc3339(value).ok())
            .map(|value| value.with_timezone(&chrono::Utc))
        else {
            self.cancel_unbound_occurrences(session, &history).await?;
            return Ok(None);
        };
        let now_dt = chrono::Utc::now();
        let interval = chrono::Duration::seconds(i64::try_from(interval_sec).unwrap_or(i64::MAX));
        let Some(next_due) = last.checked_add_signed(interval) else {
            return Ok(None);
        };
        if now_dt < next_due {
            self.cancel_unbound_occurrences(session, &history).await?;
            return Ok(None);
        }
        let elapsed = (now_dt - next_due).num_seconds().max(0);
        let missed = elapsed / interval.num_seconds().max(1);
        let Some(latest_due) =
            next_due.checked_add_signed(interval * i32::try_from(missed).unwrap_or(i32::MAX))
        else {
            return Ok(None);
        };
        let due_at = latest_due.to_rfc3339_opts(chrono::SecondsFormat::Micros, true);
        let mut reuse = None;
        for occurrence in occurrences
            .iter()
            .filter(|occurrence| matches!(occurrence.status.as_str(), "pending" | "claimed"))
        {
            if occurrence.occurrence_id == due_at
                && occurrence.due_at == due_at
                && occurrence.plan_revision == plan.revision
                && occurrence.interval_sec == interval_sec
                && occurrence.event_id.is_some()
            {
                reuse = Some(occurrence.clone());
            } else {
                let id = occurrence.occurrence_id.clone();
                self.db(move |s| s.cancel_unbound_occurrence(session, &id))
                    .await?;
            }
        }
        let created_at = now_micros();
        let occurrence = if let Some(existing) = reuse {
            let id = existing.occurrence_id.clone();
            self.db(move |s| s.claim_occurrence(session, &id, 60_000))
                .await?
        } else {
            let reserve_due = due_at.clone();
            let reserve_created = created_at.clone();
            self.db(move |s| {
                s.reserve_occurrence(
                    session,
                    &reserve_due,
                    &reserve_due,
                    plan.revision,
                    interval_sec,
                    Uuid::new_v4(),
                    &reserve_created,
                )
            })
            .await?
        };
        let occurrence = if occurrence.status == "pending" {
            let id = occurrence.occurrence_id.clone();
            self.db(move |s| s.claim_occurrence(session, &id, 60_000))
                .await?
        } else {
            occurrence
        };
        let event_id = occurrence
            .event_id
            .ok_or_else(|| problem("occurrence has no event identity"))?;
        let injected_at = now_micros();
        let text = Self::bounded_interval_text(&plan, interval_sec, &due_at);
        let message = crate::context::render_harness_message(
            crate::context::HarnessOrigin::SystemReminder,
            &occurrence.created_at,
            &injected_at,
            &text,
        )?;
        let metadata = json!({
            "rule_id":INTERVAL_RULE_ID,
            "trigger":"interval",
            "kind":"time",
            "occurrence_id":occurrence.occurrence_id,
            "due_at":occurrence.due_at,
            "interval_sec":occurrence.interval_sec,
            "event_id":event_id,
            "run_id":run,
            "source_turn_id":run,
            "tasknode_revision":occurrence.plan_revision,
            "text":text,
            "target_agent_id":session,
            "created_at":occurrence.created_at,
            "injected_at":injected_at,
            "timezone":"UTC"
        });
        Ok(Some(OccurrenceInjection {
            occurrence_id: occurrence.occurrence_id,
            message,
            metadata,
        }))
    }

    async fn finalize_occurrence(
        &self,
        session: Uuid,
        occurrence: &TasknodeOccurrence,
        snapshot: &JournalEvent,
    ) -> Result<(), RpcError> {
        let metadata = snapshot.payload["reminder"].clone();
        if !self
            .verify_occurrence_snapshot(session, snapshot, &metadata)
            .await?
        {
            return Err(problem("occurrence snapshot auxiliary mismatch"));
        }
        let event_id = metadata["event_id"]
            .as_str()
            .and_then(|value| Uuid::parse_str(value).ok())
            .ok_or_else(|| problem("missing occurrence event identity"))?;
        if occurrence.event_id != Some(event_id)
            || occurrence.occurrence_id != metadata["occurrence_id"].as_str().unwrap_or("")
            || occurrence.due_at != metadata["due_at"].as_str().unwrap_or("")
            || occurrence.plan_revision
                != metadata["tasknode_revision"].as_u64().unwrap_or(u64::MAX)
            || occurrence.interval_sec != metadata["interval_sec"].as_u64().unwrap_or(0)
        {
            return Err(problem("occurrence snapshot identity mismatch"));
        }
        let expected = crate::context::render_harness_message(
            crate::context::HarnessOrigin::SystemReminder,
            metadata["created_at"]
                .as_str()
                .ok_or_else(|| problem("missing occurrence creation time"))?,
            metadata["injected_at"]
                .as_str()
                .ok_or_else(|| problem("missing occurrence injection time"))?,
            metadata["text"]
                .as_str()
                .ok_or_else(|| problem("missing occurrence text"))?,
        )?;
        let injected_at = metadata["injected_at"]
            .as_str()
            .ok_or_else(|| problem("missing occurrence injection time"))?
            .to_owned();
        let step_id = snapshot.payload["step_id"]
            .as_str()
            .and_then(|value| Uuid::parse_str(value).ok())
            .ok_or_else(|| problem("missing occurrence snapshot step"))?;
        let snapshot_seq = snapshot
            .seq
            .parse::<u64>()
            .map_err(|_| problem("invalid occurrence snapshot sequence"))?;
        let existing = self.db(move |s| s.event_status(session, event_id)).await?;
        let event_seq = match existing {
            Some(event) => {
                if event.kind != "reminder.injected"
                    || event.payload["message"] != expected
                    || event.payload["target_agent_id"] != session.to_string()
                    || event.seq.parse::<u64>().unwrap_or(0) <= snapshot_seq
                    || !occurrence_metadata_matches(&metadata, &event.payload)
                {
                    return Err(problem("invalid durable occurrence reminder binding"));
                }
                event.seq
            }
            None => {
                let mut payload = metadata;
                if let Some(object) = payload.as_object_mut() {
                    object.remove("event_id");
                    object.remove("run_id");
                }
                payload["message"] = expected;
                self.append_id(session, event_id, "reminder.injected", payload)
                    .await?
                    .seq
            }
        };
        let related: Vec<_> = self
            .history(session)
            .await?
            .into_iter()
            .filter(|event| {
                event.kind == "injection.delivered"
                    && (event.payload["message_id"] == event_id.to_string()
                        || event.payload["source_event_seq"] == event_seq
                        || event.payload["snapshot_event_id"] == snapshot.event_id.to_string())
            })
            .collect();
        if related.len() > 1 {
            return Err(problem("duplicate durable occurrence delivery"));
        }
        if let Some(prior) = related.first() {
            if prior.payload["message_id"] != event_id.to_string()
                || prior.payload["target_agent_id"] != session.to_string()
                || prior.payload["snapshot_event_id"] != snapshot.event_id.to_string()
                || prior.payload["source_event_seq"] != event_seq
                || prior.payload["rendered_content_ref"] != event_id.to_string()
                || prior.payload["injected_at"].as_str() != Some(injected_at.as_str())
                || prior.payload["timezone"] != "UTC"
                || prior.seq.parse::<u64>().unwrap_or(0)
                    <= event_seq.parse::<u64>().unwrap_or(u64::MAX)
            {
                return Err(problem("invalid durable occurrence delivery binding"));
            }
        } else {
            self.append(
                session,
                "injection.delivered",
                json!({
                    "source_event_seq":event_seq,
                    "message_id":event_id,
                    "target_agent_id":session,
                    "snapshot_event_id":snapshot.event_id,
                    "injected_at":injected_at,
                    "timezone":"UTC",
                    "rendered_content_ref":event_id,
                }),
            )
            .await?;
        }
        let occurrence_id = occurrence.occurrence_id.clone();
        self.db(move |s| {
            s.mark_occurrence_delivered(session, &occurrence_id, &injected_at, step_id)
        })
        .await?;
        Ok(())
    }

    pub(super) async fn deliver_occurrence(
        &self,
        session: Uuid,
        occurrence_id: &str,
        snapshot_event_id: Uuid,
    ) -> Result<(), RpcError> {
        let occurrence = self
            .db({
                let id = occurrence_id.to_owned();
                move |s| s.occurrence(session, &id)
            })
            .await?
            .ok_or_else(|| problem("missing occurrence"))?;
        let history = self.history(session).await?;
        let snapshot = history
            .iter()
            .find(|event| event.kind == "request.snapshot" && event.event_id == snapshot_event_id)
            .ok_or_else(|| problem("missing occurrence snapshot"))?;
        self.finalize_occurrence(session, &occurrence, snapshot)
            .await
    }
}

fn occurrence_metadata_matches(metadata: &Value, payload: &Value) -> bool {
    const FIELDS: [&str; 13] = [
        "rule_id",
        "trigger",
        "kind",
        "occurrence_id",
        "due_at",
        "interval_sec",
        "source_turn_id",
        "tasknode_revision",
        "text",
        "target_agent_id",
        "created_at",
        "injected_at",
        "timezone",
    ];
    FIELDS
        .iter()
        .all(|field| metadata[*field] == payload[*field])
}

fn now_micros() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Micros, true)
}
