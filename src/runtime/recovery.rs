//! Runtime recovery responsibilities.
use super::*;

impl RuntimeService {
    /// Called before activate. Reconciliation never calls a provider or executor.
    pub async fn recover(&self) -> Result<(), RpcError> {
        if self.ready.load(Ordering::SeqCst) {
            return Err(problem("cannot recover an active runtime"));
        }
        self.recovered.store(false, Ordering::SeqCst);
        self.live_settings().validate()?;
        let sessions = self.db(|s| s.list_all_sessions()).await?;
        for info in sessions {
            let session = info.id;
            // Recovery settlement may raise flags; hydrate their durable baseline first.
            self.hydrate(session).await?;
            let history = self.history(session).await?;
            let ledger = crate::budget::Ledger::from_events(&history).map_err(problem)?;
            if !ledger.opened {
                let mut legacy = crate::budget::LegacyUsage::from_history(&history);
                legacy = self
                    .db(move |store| {
                        store.legacy_member_usage(session, &mut legacy)?;
                        Ok(legacy)
                    })
                    .await?;
                self.legacy_budget
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(session, legacy);
            }
            // Finish the snapshot -> SQL-consumption crash window without injecting
            // a second user message, or sending a request during recovery.
            self.db(move |store| {
                store.reconcile_input_consumption(session)?;
                store.reconcile_job_notice_reads(session)
            })
            .await?;
            let pending_questions = self
                .db(move |store| {
                    Ok(store
                        .list_questions(session, 200)?
                        .into_iter()
                        .filter(|question| question.status == "pending")
                        .collect::<Vec<_>>())
                })
                .await?;
            for question in pending_questions {
                let id = question.id;
                let closed = self
                    .db(move |store| {
                        store.close_question(session, id, "interrupted", "process_restart")
                    })
                    .await?;
                if closed.changed {
                    self.append(
                        session,
                        "question.closed",
                        json!({"question":closed.question}),
                    )
                    .await?;
                }
            }
            self.reconcile_calls(session).await?;
            let runs = self.db(move |s| s.list_runs(session)).await?;
            for run in runs
                .into_iter()
                .filter(|r| matches!(r.status.as_str(), "active" | "waiting_approval"))
            {
                let id = run.id;
                self.append(
                    session,
                    "run.interrupted",
                    json!({"run_id":id,"reason":"process_restart","old_owner_not_restored":true}),
                )
                .await?;
                self.db(move |s| {
                    s.update_run(
                        id,
                        "interrupted",
                        run.steps,
                        run.requests,
                        Some("process_restart"),
                    )
                })
                .await?;
            }
            // Settle stale wake claims but never start a continuation here.
            self.recover_tasknode_wakes(session).await?;
            let approvals = self.db(move |s| s.list_approvals(session)).await?;
            for approval in approvals.into_iter().filter(|a| a.status == "pending") {
                let id = approval.id;
                self.db(move |s| s.decide_approval(id, false, "owner generation ended"))
                    .await?;
                self.append(
                    session,
                    "approval.decided",
                    json!({"approval_id":id,"approved":false,"reason":"owner_generation_ended"}),
                )
                .await?;
            }
            // Reconciliation can commit a successful tool result (for example
            // an already answered question). Rebuild counters from those new
            // facts too, on the first recovery pass.
            let history = self.history(session).await?;
            let controls = self.db(move |s| s.controls_versioned(session)).await?;
            let (failures, reminded) = crate::failure_reminder::state(&history)?;
            let mut formats = 0u32;
            let mut manual = false;
            for event in &history {
                if event.kind == "tool.result" && event.payload["format_error"] == true {
                    formats = formats.saturating_add(1);
                    if formats >= 3 {
                        manual = true;
                    }
                }
                if event.kind == "audit.note"
                    && event.payload["action"] == "manual_escalation_cleared"
                {
                    manual = false;
                    formats = 0;
                }
            }
            let team_read_only = team_read_only_from_history(&history)?;
            let mut c = self.lock();
            let s = c.sessions.entry(session).or_default();
            s.revision = controls.revision;
            s.controls = controls.controls;
            s.team_read_only = team_read_only;
            s.hydrated = true;
            s.owner = None;
            s.previous_process = history.iter().any(|e| e.kind == "request.snapshot");
            s.failures = failures;
            s.help_reminded_failures = reminded;
            let approval = approval_projection(&history);
            s.format_failures = approval["format_failures"]
                .as_u64()
                .unwrap_or(u64::from(formats)) as u32;
            s.force_manual = approval["force_manual"].as_bool().unwrap_or(manual);
            // SQL revision is the control ordering authority, not journal append order.
            s.control_pending = false;
            s.stop = None;
            s.stop_after = None;
            if s.controls.user_stopped {
                s.stop = history
                    .iter()
                    .rev()
                    .find(|e| e.kind == "control.stop")
                    .and_then(|e| serde_json::from_value(e.payload["mode"].clone()).ok())
                    .or(Some(StopMode::Immediate));
                s.stop_after = None; // Never restore old finite step eligibility.
            }
        }
        self.recover_automations().await?;
        self.recovered.store(true, Ordering::SeqCst);
        Ok(())
    }

    pub(super) async fn reconcile_calls(&self, session: Uuid) -> Result<(), RpcError> {
        let history = self.history(session).await?;
        let verifications = self
            .db(move |store| store.list_verifications(session))
            .await?;
        // Index evidence without interpreting it yet. Conflicts are handled
        // only when the owning slot is visited, in manifest order.
        let mut primaries = HashMap::new();
        let mut started = HashSet::new();
        for event in &history {
            match event.kind.as_str() {
                "tool.result" => {
                    if let Some(call_id) = event.payload["call_id"].as_str() {
                        primaries
                            .entry(call_id)
                            .and_modify(|entry: &mut (&JournalEvent, bool)| entry.1 = true)
                            .or_insert((event, false));
                    }
                }
                "tool.started" => {
                    if let Some(call_id) = event.payload["call_id"].as_str() {
                        started.insert(call_id);
                    }
                }
                _ => {}
            }
        }
        let verified: HashSet<_> = verifications
            .into_iter()
            .map(|record| (record.call_id, record.primary_event_id))
            .collect();
        let mut ids = HashSet::new();
        // Prototype auto-approval responses were audit-only, never main history
        // or executable manifests (some incorrectly contained tool_calls + []).
        // Keep main-model manifest validation strict, including missing slots.
        for response in history
            .iter()
            .filter(|e| e.kind == "model.response" && is_history(e))
        {
            let response_copy = response.clone();
            let slots = self.db(move |s| durable_slots(s, &response_copy)).await?;
            for slot in slots {
                if !ids.insert(slot.call_id) {
                    self.poison();
                    return Err(problem("duplicate durable call slot"));
                }
                // Match the canonical slot string exactly, as before; do not
                // treat other spellings of the same UUID as evidence.
                let call_id = slot.call_id.to_string();
                if let Some(&(primary, duplicate)) = primaries.get(call_id.as_str()) {
                    if duplicate || primary.event_id != slot.primary_result_event_id {
                        self.poison();
                        return Err(problem("conflicting primary tool result"));
                    }
                    let unknown = primary.payload["effect"] == "unknown"
                        || matches!(
                            primary.payload["status"].as_str(),
                            Some("unknown" | "outcome_unknown")
                        );
                    if unknown && !verified.contains(&(slot.call_id, primary.event_id)) {
                        self.flag(session, ControlFlag::NeedsReview).await?;
                    }
                    continue;
                }
                if let Some(outcome) = super::questions::reconcile(self, session, &slot).await? {
                    self.settle(session, &slot, outcome, false, false).await?;
                    continue;
                }
                let started = started.contains(call_id.as_str());
                let outcome = synthetic(
                    if started {
                        "outcome_unknown"
                    } else {
                        "interrupted"
                    },
                    if started { "unknown" } else { "none" },
                );
                self.settle(session, &slot, outcome, false, false).await?;
            }
        }
        Ok(())
    }
}
