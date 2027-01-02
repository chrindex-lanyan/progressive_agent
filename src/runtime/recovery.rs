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
            let recovered = async {
                let (version, initial, calls, inputs, legacy) = self
                    .db(move |store| {
                        let version = store.recovery_version(session)?;
                        let mut state = RecoveryState {
                            authority: TeamInputAuthority::with_consumed(consumed_input_ids(
                                store, session,
                            )?),
                            ..RecoveryState::default()
                        };
                        let mut calls = CallEvidence::default();
                        let mut inputs = crate::storage::InputConsumption::default();
                        let mut ledger = crate::budget::Ledger::default();
                        let mut legacy = Some(crate::budget::LegacyRequests::default());
                        store.visit_observed_journal(session, |event| {
                            state.observe(event)?;
                            calls.observe(event);
                            inputs.observe(event)?;
                            ledger.observe(event).map_err(problem)?;
                            if ledger.opened {
                                legacy = None;
                            } else if let Some(requests) = &mut legacy {
                                requests.observe(event);
                            }
                            Ok(())
                        })?;
                        let legacy = legacy
                            .map(|requests| {
                                let mut usage = requests.finish();
                                store.legacy_member_usage(session, &mut usage)?;
                                Ok::<_, RpcError>(usage)
                            })
                            .transpose()?;
                        let version = if same_journal(store, session, &version)? {
                            version
                        } else {
                            None
                        };
                        Ok((version, state, calls, inputs, legacy))
                    })
                    .await?;
                // Settlement may raise flags. Hydrate from the already checked direct-user facts.
                self.hydrate_observed(
                    session,
                    Some(RecoveredAuthority {
                        version: version.clone(),
                        read_only: initial.authority.read_only(),
                        ever_direct: initial.authority.ever_direct(),
                        count: initial.count,
                    }),
                )
                .await?;
                if let Some(usage) = legacy {
                    self.legacy_budget
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert(session, usage);
                }
                // Finish the snapshot -> SQL-consumption crash window without injecting
                // a second user message, or sending a request during recovery.
                let input_version = version.clone();
                self.db(move |store| {
                    if same_journal(store, session, &input_version)? {
                        store.reconcile_observed_inputs(session, inputs)?;
                    } else {
                        store.reconcile_input_consumption(session)?;
                    }
                    store.reconcile_job_notice_reads(session)
                })
                .await?;
                if let Some(question) = self.db(move |s| s.pending_question(session)).await? {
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
                let call_version = version.clone();
                let actions = self
                    .db(move |store| {
                        let evidence = if same_journal(store, session, &call_version)? {
                            calls
                        } else {
                            drop(calls);
                            CallEvidence::read(store, session)?
                        };
                        evidence.actions(store, session)
                    })
                    .await?;
                self.finish_call_recovery(session, actions).await?;
                if let Some(run) = self.db(move |s| s.unfinished_run(session)).await? {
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
                let pending = self.db(move |s| s.pending_approval_ids(session)).await?;
                for id in pending {
                    let record = self.db(move |s| s.decide_approval(id, false, "owner generation ended"))
                        .await?;
                    let mut payload = json!({"approval_id":id,"approved":false,"reason":"owner_generation_ended"});
                    if let Some(member) = record.request.get("member_id") {
                        payload["member_id"] = member.clone();
                    }
                    self.append(session, "approval.decided", payload).await?;
                }
                // Reconciliation can commit a successful tool result (for example
                // an already answered question). Rebuild counters from those new
                // facts too, on the first recovery pass.
                let (controls, state) = self
                    .db(move |store| {
                        let state = if same_journal(store, session, &version)? {
                            initial
                        } else {
                            let mut current = RecoveryState {
                                authority: TeamInputAuthority::with_consumed(consumed_input_ids(
                                    store, session,
                                )?),
                                ..RecoveryState::default()
                            };
                            store
                                .visit_observed_journal(session, |event| current.observe(event))?;
                            current
                        };
                        Ok((store.controls_versioned(session)?, state))
                    })
                    .await?;
                let (failures, reminded) = (0u32, 0u32);
                let mut c = self.lock();
                let s = c.sessions.entry(session).or_default();
                s.revision = controls.revision;
                s.controls = controls.controls;
                s.team_read_only = state.authority.read_only();
                s.ever_direct = state.authority.ever_direct();
                s.hydrated = true;
                s.owner = None;
                s.previous_process = state.previous_process;
                s.failures = failures;
                s.help_reminded_failures = reminded;
                s.format_failures = state.streak.formats;
                s.force_manual = state.streak.manual;
                // SQL revision is the control ordering authority, not journal append order.
                s.control_pending = false;
                s.stop = s
                    .controls
                    .user_stopped
                    .then(|| state.stop.unwrap_or(StopMode::Immediate));
                s.stop_after = None; // Never restore old finite step eligibility.
                Ok::<(), RpcError>(())
            }
            .await;
            if let Err(error) = recovered {
                let invalid_history = error
                    .data
                    .as_ref()
                    .and_then(|data| data.get("code"))
                    .and_then(Value::as_str)
                    == Some("invalid_team_input_history");
                if invalid_history {
                    // A single inconsistent history must not block every other
                    // session in the workspace. Keep this session unhydrated
                    // and read-only; direct hydrate calls still fail closed.
                    log::warn!("session {session} recovery skipped: {error}");
                    let mut c = self.lock();
                    let s = c.sessions.entry(session).or_default();
                    s.hydrated = false;
                    s.team_read_only = true;
                    s.ever_direct = false;
                    s.history_len = None;
                    continue;
                }
                return Err(error);
            }
        }
        self.recovered.store(true, Ordering::SeqCst);
        Ok(())
    }

    pub(super) async fn reconcile_calls(&self, session: Uuid) -> Result<(), RpcError> {
        let actions = self
            .db(move |store| CallEvidence::read(store, session)?.actions(store, session))
            .await?;
        self.finish_call_recovery(session, actions).await
    }

    // A failed dispatcher may already have run the tool or committed its
    // primary. Recover just this slot, leaving its siblings to their owner.
    pub(super) async fn recover_failed_slot(
        &self,
        session: Uuid,
        slot: &CallSlot,
        error: RpcError,
        snapshot: &mut Option<CallEvidence>,
    ) -> Result<(), RpcError> {
        if self.is_poisoned() {
            return Err(error);
        }
        let evidence = match snapshot {
            Some(evidence) => evidence,
            None => snapshot.insert(
                self.db(move |store| CallEvidence::read(store, session))
                    .await?,
            ),
        };
        let call = slot.call_id.to_string();
        if evidence.primaries.contains_key(&call) {
            // Never turn a post-commit error into synthetic late evidence.
            return Err(error);
        }
        let started = evidence.started.contains(&call);
        self.finish_call_recovery(session, vec![CallRecovery::Missing(slot.clone(), started)])
            .await
    }

    async fn finish_call_recovery(
        &self,
        session: Uuid,
        actions: Vec<CallRecovery>,
    ) -> Result<(), RpcError> {
        for action in actions {
            match action {
                CallRecovery::NeedsReview => self.flag(session, ControlFlag::NeedsReview).await?,
                CallRecovery::Missing(slot, started) => {
                    let outcome = if let Some(outcome) =
                        super::questions::reconcile(self, session, &slot).await?
                    {
                        outcome
                    } else if started
                        && matches!(slot.name.as_str(), "job.start" | "command.execute")
                    {
                        super::job_tools::recover_start(self, session, &slot).await?
                    } else if started
                        && (super::tool_loop::is_file_read(&slot.name)
                            || matches!(
                                slot.name.as_str(),
                                "job.read" | crate::tools::GIT_DIFF_TOOL
                            ))
                    {
                        // The read may have run, but it cannot have changed the workspace.
                        synthetic("interrupted", "read")
                    } else if started {
                        synthetic("outcome_unknown", "unknown")
                    } else {
                        synthetic("interrupted", "none")
                    };
                    self.settle(session, &slot, outcome, false, false).await?;
                }
                CallRecovery::InvalidManifest(error) => {
                    if error.code == STORAGE_ERROR {
                        self.poison();
                    }
                    return Err(error);
                }
                CallRecovery::Conflict(reason) => {
                    self.poison();
                    return Err(problem(reason));
                }
            }
        }
        Ok(())
    }
}

// A restart can append an interrupted run or settle a tool. Reuse the initial
// projection only while both the physical journal and its commit receipt still agree.
pub(super) fn same_journal(
    store: &Storage,
    session: Uuid,
    expected: &Option<crate::storage::RecoveryVersion>,
) -> Result<bool, RpcError> {
    let Some(expected) = expected else {
        return Ok(false);
    };
    Ok(store.recovery_version(session)?.as_ref() == Some(expected))
}

#[derive(Default)]
struct RecoveryState {
    authority: TeamInputAuthority,
    count: usize,
    previous_process: bool,
    stop: Option<StopMode>,
    streak: ApprovalStreak,
}

impl RecoveryState {
    fn observe(&mut self, event: &JournalEvent) -> Result<(), RpcError> {
        self.count += 1;
        self.authority.observe(event)?;
        self.previous_process |= event.kind == "request.snapshot";
        if event.kind == "control.stop" {
            self.stop = serde_json::from_value(event.payload["mode"].clone()).ok();
        }
        self.streak.observe(event);
        Ok(())
    }
}

enum CallRecovery {
    NeedsReview,
    Missing(CallSlot, bool),
    InvalidManifest(RpcError),
    Conflict(&'static str),
}

struct PrimaryResult {
    id: Uuid,
    duplicate: bool,
    requires_review: bool,
}

#[derive(Default)]
pub(super) struct CallEvidence {
    primaries: HashMap<String, PrimaryResult>,
    started: HashSet<String>,
    has_response: bool,
}

impl CallEvidence {
    fn observe(&mut self, event: &JournalEvent) {
        match event.kind.as_str() {
            "tool.result" => {
                if let Some(call) = event.payload["call_id"].as_str() {
                    self.primaries
                        .entry(call.to_owned())
                        .and_modify(|result: &mut PrimaryResult| result.duplicate = true)
                        .or_insert_with(|| PrimaryResult {
                            id: event.event_id,
                            duplicate: false,
                            requires_review: crate::journal::tool_result_requires_review(
                                &event.payload,
                            ),
                        });
                }
            }
            "tool.started" => {
                if let Some(call) = event.payload["call_id"].as_str() {
                    self.started.insert(call.to_owned());
                }
            }
            "model.response" if is_history(event) => self.has_response = true,
            _ => {}
        }
    }

    fn read(store: &Storage, session: Uuid) -> Result<Self, RpcError> {
        let mut evidence = Self::default();
        store.visit_observed_journal(session, |event| {
            evidence.observe(event);
            Ok(())
        })?;
        Ok(evidence)
    }

    // Collect only identities and unsettled work. Manifest bodies and already-settled
    // arguments can be discarded as each response is validated. Earlier slots still
    // settle before a later invalid manifest or conflicting primary is reported.
    fn actions(self, store: &Storage, session: Uuid) -> Result<Vec<CallRecovery>, RpcError> {
        let verified: HashSet<_> = store
            .list_verifications(session)?
            .into_iter()
            .map(|r| (r.call_id, r.primary_event_id))
            .collect();
        let mut actions = Vec::new();
        if !self.has_response {
            return Ok(actions);
        }
        let mut ids = HashSet::new();
        store.visit_observed_journal(session, |event| {
            if event.kind != "model.response"
                || !is_history(event)
                || matches!(
                    actions.last(),
                    Some(CallRecovery::Conflict(_) | CallRecovery::InvalidManifest(_))
                )
            {
                return Ok(());
            }
            let slots = match durable_slots(store, event) {
                Ok(slots) => slots,
                Err(error) => {
                    actions.push(CallRecovery::InvalidManifest(error));
                    return Ok(());
                }
            };
            for slot in slots {
                if !ids.insert(slot.call_id) {
                    actions.push(CallRecovery::Conflict("duplicate durable call slot"));
                    break;
                }
                // Non-canonical spellings are not evidence for this slot.
                let call = slot.call_id.to_string();
                if let Some(primary) = self.primaries.get(&call) {
                    if primary.duplicate || primary.id != slot.primary_result_event_id {
                        actions.push(CallRecovery::Conflict("conflicting primary tool result"));
                        break;
                    }
                    if primary.requires_review && !verified.contains(&(slot.call_id, primary.id)) {
                        actions.push(CallRecovery::NeedsReview);
                    }
                } else {
                    actions.push(CallRecovery::Missing(slot, self.started.contains(&call)));
                }
            }
            Ok(())
        })?;
        Ok(actions)
    }
}
