//! One serialized durable admission shared by every provider path.
use super::*;
use crate::budget::{Admission, Ledger, Settlement};

impl Session {
    pub(super) fn allows_auxiliary_send(&self) -> bool {
        !self.controls.user_stopped
            && !self.controls.needs_review
            && !self.controls.budget_exhausted
            && self.management.is_none()
            && self.is_active()
    }
}

impl RuntimeService {
    pub(super) fn member_send_allowed(&self, session: Uuid) -> bool {
        let coordinator = self.lock();
        !self.closing.load(Ordering::SeqCst)
            && !self.is_poisoned()
            && coordinator
                .sessions
                .get(&session)
                .is_none_or(Session::allows_auxiliary_send)
    }

    /// Wait briefly if a member send is blocked solely by a transient session
    /// management lock (such as a live setting or title update). Hard session
    /// stops, budget exhaustion, review gates, or cancellation fail immediately.
    pub(super) async fn wait_member_send_allowed_until(
        &self,
        session: Uuid,
        cancel: &CancellationToken,
        deadline: tokio::time::Instant,
    ) -> bool {
        const POLL_INTERVAL: Duration = Duration::from_millis(50);
        loop {
            if cancel.is_cancelled() || self.closing.load(Ordering::SeqCst) || self.is_poisoned() {
                return false;
            }
            let wait_for_management = {
                let coordinator = self.lock();
                match coordinator.sessions.get(&session) {
                    None => return true,
                    Some(s) => {
                        if s.controls.user_stopped
                            || s.controls.needs_review
                            || s.controls.budget_exhausted
                            || !s.is_active()
                        {
                            return false;
                        }
                        s.management.is_some()
                    }
                }
            };
            if !wait_for_management {
                return true;
            }
            let now = tokio::time::Instant::now();
            if now >= deadline {
                return false;
            }
            let sleep_for = (deadline - now).min(POLL_INTERVAL);
            tokio::select! { biased;
                _ = cancel.cancelled() => return false,
                _ = tokio::time::sleep(sleep_for) => {}
            }
        }
    }

    /// Wait for transient session management locks to clear and acquire a
    /// member model concurrency permit. If a transient management lock begins
    /// while waiting for the semaphore, drops the permit and retries within the
    /// shared 2-second deadline instead of aborting the member step.
    pub(super) async fn acquire_member_send_permit(
        &self,
        session: Uuid,
        cancel: &CancellationToken,
    ) -> Result<tokio::sync::OwnedSemaphorePermit, bool> {
        const MANAGEMENT_WAIT_BUDGET: Duration = Duration::from_secs(2);
        let deadline = tokio::time::Instant::now() + MANAGEMENT_WAIT_BUDGET;
        loop {
            if !self
                .wait_member_send_allowed_until(session, cancel, deadline)
                .await
            {
                return Err(cancel.is_cancelled());
            }
            let permit = match self.acquire_member_model_permit(cancel).await {
                Ok(permit) => permit,
                Err(_) => return Err(true),
            };
            if self.member_send_allowed(session) {
                return Ok(permit);
            }
            drop(permit);
            // Retry only when blocked solely by a transient management lock
            // within the shared deadline; hard stops/cancels fail immediately.
            let transient_management = !cancel.is_cancelled()
                && !self.closing.load(Ordering::SeqCst)
                && !self.is_poisoned()
                && self.lock().sessions.get(&session).is_some_and(|s| {
                    !s.controls.user_stopped
                        && !s.controls.needs_review
                        && !s.controls.budget_exhausted
                        && s.is_active()
                        && s.management.is_some()
                });
            if !transient_management || tokio::time::Instant::now() >= deadline {
                return Err(cancel.is_cancelled());
            }
        }
    }
    pub(super) fn budget_projection(
        &self,
        session: Uuid,
        history: &[JournalEvent],
        settings: &crate::budget::BudgetSettings,
    ) -> Result<Value, RpcError> {
        let mut ledger = Ledger::from_events(history).map_err(problem)?;
        if !ledger.opened {
            ledger.legacy = self
                .legacy_budget
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&session)
                .cloned()
                .unwrap_or_default();
        }
        Ok(ledger.projection(settings, history))
    }

    pub(super) async fn admit_budget(
        &self,
        session: Uuid,
        run: Uuid,
        request_id: Uuid,
        purpose: &str,
        model: &ActiveModel,
        body: &Value,
    ) -> Result<(), RpcError> {
        if self.closing.load(Ordering::SeqCst) || self.is_poisoned() {
            return Err(problem("runtime is stopping"));
        }
        let settings = self.live_settings().cumulative;
        settings.validate().map_err(RpcError::invalid_params)?;
        let request_bytes = encode(body)?.len() as u64;
        let output_tokens = u64::from(model.config.max_output_tokens);
        let legacy = self
            .legacy_budget
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&session)
            .cloned()
            .unwrap_or_default();
        let explicit_summary =
            purpose == "context_summary" && self.is_standalone_compaction(session, run);
        let admission = Admission {
            request_id,
            run_id: run,
            purpose: purpose.into(),
            selection: model.selection.clone(),
            request_bytes,
            output_tokens,
            reserved_tokens: request_bytes.saturating_add(output_tokens),
            max_requests: settings.max_requests,
            max_tokens: settings.max_tokens,
            price: settings
                .prices
                .iter()
                .find(|p| p.selection == model.selection)
                .cloned(),
        };
        let result = self
            .db(move |store| {
                if store.session_metadata(session)?.lifecycle != SessionLifecycle::Active {
                    return Err(problem("restore this session before model admission"));
                }
                let controls = store.controls(session)?;
                // Main requests retain the existing finite-step boundary-stop
                // rule enforced before and after this admission by current().
                // Only a separate user-requested summary can run while stopped.
                if (controls.user_stopped && admission.purpose != "main" && !explicit_summary)
                    || controls.needs_review
                    || (controls.budget_exhausted
                        && !(explicit_summary
                            && store
                                .context_retry_run_reason(session, None)?
                                .as_deref()
                                .is_some_and(super::controls::context_gate_reason)))
                {
                    return Err(problem("session controls refuse cumulative admission"));
                }
                // The completed turn still owns the session until title work
                // finishes. Give already queued user input first claim.
                if admission.purpose == "title"
                    && (admission.max_requests.is_some() || admission.max_tokens.is_some())
                    && store
                        .pending_inputs(session)?
                        .iter()
                        .any(|i| i.origin.is_user())
                {
                    return Err(problem(
                        "queued user input takes priority over title inference",
                    ));
                }
                let mut ledger = Ledger::default();
                store.visit_observed_journal(session, |event| {
                    ledger.observe(event).map_err(problem)
                })?;
                if !ledger.opened {
                    ledger.legacy = legacy;
                }
                if let Some(code) = ledger.refusal(
                    admission.max_requests,
                    admission.max_tokens,
                    admission.reserved_tokens,
                ) {
                    return Err(problem("session cumulative budget exhausted")
                        .with_data(json!({"kind":"budget","code":code})));
                }
                let mut events = Vec::new();
                if !ledger.opened {
                    events.push(append_budget_event(
                        store,
                        session,
                        "budget.opened",
                        json!(ledger.legacy),
                    )?);
                }
                events.push(append_budget_event(
                    store,
                    session,
                    "budget.admitted",
                    json!(admission),
                )?);
                Ok(events)
            })
            .await;
        match result {
            Ok(events) => {
                for event in events {
                    self.emit("session.event", json!({"session_id":session,"event":event}));
                }
                Ok(())
            }
            Err(error) => {
                // A title can always fall back locally. Refusing that optional
                // request must not put a completed conversation on hold.
                if purpose != "title" && error.data.as_ref().is_some_and(|v| v["kind"] == "budget")
                {
                    self.flag(session, ControlFlag::BudgetExhausted).await?;
                }
                Err(error)
            }
        }
    }

    pub(super) async fn settle_budget(
        &self,
        session: Uuid,
        request_id: Uuid,
        status: &str,
        usage: Option<Value>,
    ) -> Result<(), RpcError> {
        let settlement = Settlement {
            request_id,
            status: status.into(),
            usage: usage.filter(Value::is_object),
        };
        self.append(session, "budget.settled", json!(settlement))
            .await?;
        Ok(())
    }
}

fn append_budget_event(
    store: &mut Storage,
    session: Uuid,
    kind: &str,
    payload: Value,
) -> Result<JournalEvent, RpcError> {
    match store.append(EventDraft {
        event_id: Uuid::new_v4(),
        session_id: session,
        kind: kind.into(),
        created_at: now(),
        payload,
    }) {
        AppendOutcome::Committed(event) => Ok(event),
        AppendOutcome::RejectedBeforeWrite(error) | AppendOutcome::Indeterminate { error, .. } => {
            Err(error)
        }
    }
}
