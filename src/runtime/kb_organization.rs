//! A single auxiliary model request; it never joins normal conversation history.
use super::*;
use crate::kb::{OrganizationArgs, OrganizationListArgs, OrganizationPrepared, OrganizationRef};

pub(super) struct OrganizationWork {
    session: Uuid,
    arguments: Vec<u8>,
    source_workspace_id: Option<Uuid>,
    token: CancellationToken,
}
struct WorkGuard {
    runtime: Arc<RuntimeService>,
    operation: Uuid,
}
impl Drop for WorkGuard {
    fn drop(&mut self) {
        self.runtime
            .kb_organization_work
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.operation);
        self.runtime.leaders.fetch_sub(1, Ordering::SeqCst);
        self.runtime.changed.notify_waiters();
    }
}

fn stopped() -> RpcError {
    RpcError::new(
        CONFLICT,
        "knowledge organization was stopped before saving its candidate",
    )
    .with_data(json!({"code":"kb_organization_cancelled"}))
}

impl RuntimeService {
    pub(super) fn cancel_kb_organizations(&self, session: Option<Uuid>) {
        for work in self
            .kb_organization_work
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
        {
            if session.is_none_or(|id| id == work.session) {
                work.token.cancel();
            }
        }
    }

    fn organization_allowed(&self, session: Uuid) -> bool {
        let coordinator = self.lock();
        !self.closing.load(Ordering::SeqCst)
            && self.recovered.load(Ordering::SeqCst)
            && !self.is_poisoned()
            && self.workspace_gate.is_active()
            && coordinator.sessions.get(&session).is_some_and(|s| {
                s.is_active()
                    && !s.controls.user_stopped
                    && !s.controls.needs_review
                    && !s.controls.budget_exhausted
                    && !s.control_pending
                    && s.management.is_none()
            })
    }

    async fn organization_receipt<T: Send + 'static>(
        &self,
        write: impl FnOnce(&mut Storage) -> Result<T, RpcError> + Send + 'static,
    ) -> Result<T, RpcError> {
        let kb = self
            .kb
            .get()
            .cloned()
            .ok_or_else(|| problem("knowledge base is unavailable"))?;
        self.db(move |local| kb.with_merge_storage(local, write))
            .await
    }

    pub(crate) async fn kb_organization_rpc(
        self: &Arc<Self>,
        method: &str,
        params: Value,
        subject: String,
    ) -> Result<Value, RpcError> {
        let _admission = self.kb_organization_admission.lock().await;
        let kb = self
            .kb
            .get()
            .cloned()
            .ok_or_else(|| RpcError::new(NOT_READY, "knowledge base is unavailable"))?;
        let generation = self.generation;
        if method == "kb.merge.candidate.organize.list" {
            let args: OrganizationListArgs = serde_json::from_value(params)
                .map_err(|_| RpcError::invalid_params("invalid organization page"))?;
            args.validate()?;
            let running = self
                .kb_organization_work
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .filter_map(|(id, work)| {
                    (work.source_workspace_id == args.source_workspace_id).then_some(*id)
                })
                .collect();
            return tokio::task::spawn_blocking(move || {
                kb.with_merge_service(|view| {
                    view.organization_list(&subject, &args, generation, &running)
                })
            })
            .await
            .map_err(|_| problem("organization listing failed"))?;
        }
        if method == "kb.merge.candidate.organize" {
            let args: OrganizationArgs = serde_json::from_value(params)
                .map_err(|_| RpcError::invalid_params("invalid organization arguments"))?;
            args.validate()?;
            self.hydrate(args.session_id).await?;
            if !self.organization_allowed(args.session_id) {
                return Err(stopped());
            }
            let arguments = encode(&args)?;
            let (guard, token) = {
                let mut work = self
                    .kb_organization_work
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if self.closing.load(Ordering::SeqCst) {
                    return Err(stopped());
                }
                if let Some(existing) = work.get(&args.operation_id) {
                    if existing.arguments != arguments {
                        return Err(RpcError::new(
                            CONFLICT,
                            "active organization operation belongs to different arguments",
                        ));
                    }
                    (None, existing.token.clone())
                } else {
                    if work.len() >= 8 {
                        return Err(RpcError::new(
                            BUSY,
                            "too many active knowledge organization requests",
                        ));
                    }
                    let token = CancellationToken::new();
                    work.insert(
                        args.operation_id,
                        OrganizationWork {
                            session: args.session_id,
                            arguments,
                            source_workspace_id: args.source_workspace_id,
                            token: token.clone(),
                        },
                    );
                    self.leaders.fetch_add(1, Ordering::SeqCst);
                    (
                        Some(WorkGuard {
                            runtime: self.clone(),
                            operation: args.operation_id,
                        }),
                        token,
                    )
                }
            };
            let prepared = {
                let kb = kb.clone();
                let subject = subject.clone();
                tokio::task::spawn_blocking(move || {
                    kb.with_merge_service(|view| {
                        view.organization_prepare(&subject, args, generation)
                    })
                })
                .await
                .map_err(|_| problem("organization preparation failed"))??
            };
            if prepared.input.is_none() {
                if guard.is_some()
                    && prepared.record.generation == generation
                    && matches!(
                        prepared.record.state.as_str(),
                        "prepared" | "requesting" | "ready"
                    )
                {
                    let reference = prepared.record.args.reference();
                    let mark = reference.clone();
                    self.organization_receipt(move |s| {
                        s.kb_organization_failure(&mark, generation, "kb_organization_interrupted")
                    })
                    .await?;
                    return tokio::task::spawn_blocking(move || {
                        kb.with_merge_service(|view| {
                            view.organization_get(&subject, &reference, generation)
                        })
                    })
                    .await
                    .map_err(|_| problem("organization lookup failed"))?;
                }
                return Ok(prepared.record.public(generation));
            }
            let guard = guard.ok_or_else(|| problem("organization admission identity mismatch"))?;
            let result = prepared.record.public(generation);
            let runtime = self.clone();
            tokio::spawn(async move {
                let _guard = guard;
                let reference = prepared.record.args.reference();
                let session = prepared.record.args.session_id;
                if let Err(error) = runtime
                    .run_kb_organization(kb, subject, prepared, token)
                    .await
                {
                    let code = error
                        .data
                        .as_ref()
                        .and_then(|data| data["code"].as_str())
                        .unwrap_or("kb_organization_failed")
                        .to_owned();
                    let mark = reference.clone();
                    let saved = code.clone();
                    let _ = runtime
                        .organization_receipt(move |s| {
                            s.kb_organization_failure(&mark, generation, &saved)
                        })
                        .await;
                    let _=runtime.append(session,"audit.note",json!({"action":"kb.organization.failed","operation_id":reference.operation_id,"code":code})).await;
                }
            });
            return Ok(result);
        }
        let reference: OrganizationRef = serde_json::from_value(params)
            .map_err(|_| RpcError::invalid_params("invalid organization reference"))?;
        reference.validate()?;
        match method {
            "kb.merge.candidate.organize.get" => {
                let running = self
                    .kb_organization_work
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(&reference.operation_id)
                    .is_some_and(|work| work.source_workspace_id == reference.source_workspace_id);
                tokio::task::spawn_blocking(move || {
                    kb.with_merge_service(|view| {
                        view.organization_status(&subject, &reference, generation, running)
                    })
                })
                .await
                .map_err(|_| problem("organization lookup failed"))?
            }
            "kb.merge.candidate.organize.cancel" => {
                let operation = reference.operation_id;
                let value = tokio::task::spawn_blocking(move || {
                    kb.with_merge_service(|view| {
                        view.organization_cancel(&subject, &reference, generation)
                    })
                })
                .await
                .map_err(|_| problem("organization cancellation failed"))??;
                if value["status"] == "cancelled"
                    && let Some(work) = self
                        .kb_organization_work
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .get(&operation)
                {
                    work.token.cancel();
                }
                Ok(value)
            }
            _ => Err(RpcError::new(
                -32601,
                "unknown knowledge organization method",
            )),
        }
    }

    async fn run_kb_organization(
        self: &Arc<Self>,
        kb: Arc<crate::kb::KbService>,
        subject: String,
        prepared: OrganizationPrepared,
        cancel: CancellationToken,
    ) -> Result<(), RpcError> {
        let record = prepared.record;
        let args = record.args;
        let reference = args.reference();
        let session = args.session_id;
        let input = prepared
            .input
            .ok_or_else(|| problem("organization input is unavailable"))?;
        if cancel.is_cancelled() || !self.organization_allowed(session) {
            return Err(stopped());
        }
        let model = self.registry().resolve(&args.selection)?;
        let messages = crate::kb::organization_messages(&input, &args.instructions);
        let body = chat::build_request(&model.config, &messages, &[]).map_err(|_| {
            RpcError::new(
                CONFLICT,
                "organization request configuration is unsupported",
            )
        })?;
        let body_bytes = encode(&body)?;
        if body_bytes.len() > 3 * 1024 * 1024 {
            return Err(RpcError::invalid_params(
                "organization request exceeds its bounded input",
            ));
        }
        let request_asset = self.db(move |s| s.put_asset(&body_bytes)).await?;
        let request_id = Uuid::new_v4();
        let generation = self.generation;
        self.append(session,"audit.note",json!({"action":"kb.organization.request","operation_id":args.operation_id,"request_id":request_id,
            "parent_job_id":args.job_id,"parent_plan_digest":args.plan_digest,"selection":model.selection,
            "input_digest":record.input_digest,"request_asset":request_asset,"provider_config":model.config,"tools":false,"automatic_retry":false})).await?;
        let mark = reference.clone();
        let saved = request_asset.clone();
        self.organization_receipt(move |s| s.kb_organization_request(&mark, generation, saved))
            .await?;
        self.admit_budget(
            session,
            args.operation_id,
            request_id,
            "kb_organization",
            &model,
            &body,
        )
        .await?;
        #[cfg(test)]
        {
            let gate = self.model_admission_gate.lock().unwrap().clone();
            if let Some(gate) = gate {
                gate.entered.notify_one();
                gate.release.notified().await;
            }
        }
        let admission = || {
            if cancel.is_cancelled()
                || !self.organization_allowed(session)
                || !kb.organization_send_allowed(&subject, prepared.source_binding.as_ref())
            {
                return Err(chat::ProviderError::admission_refused());
            }
            Ok(())
        };
        // One attempt, even if transport is ambiguous or the JSON is invalid.
        // A callback repeats the live permission check after provider startup.
        let result = if admission().is_err() {
            Err(chat::ProviderError::admission_refused())
        } else {
            let timeout = Duration::from_secs(self.live_settings().max_turn_seconds.min(300));
            let response = tokio::time::timeout(
                timeout,
                model
                    .client
                    .complete_with_admission(body, cancel.clone(), None, Some(&admission)),
            )
            .await;
            match response {
                Ok(result) => result,
                Err(_) => {
                    cancel.cancel();
                    self.settle_budget(session, request_id, "failed", None)
                        .await?;
                    return Err(RpcError::new(NOT_READY, "organization request timed out")
                        .with_data(json!({"code":"kb_organization_timeout"})));
                }
            }
        };
        let status = if result.is_ok() {
            "completed"
        } else if result
            .as_ref()
            .err()
            .is_some_and(|e| e.code() == "model_admission_refused")
        {
            "not_sent"
        } else {
            "failed"
        };
        self.settle_budget(
            session,
            request_id,
            status,
            result.as_ref().ok().and_then(|c| c.usage.clone()),
        )
        .await?;
        let completion=result.map_err(|error|if cancel.is_cancelled(){stopped()}else{
            RpcError::new(NOT_READY,"organization provider request failed").with_data(json!({"code":error.code(),"kind":error.kind(),"http_status":error.http_status()}))})?;
        let bytes = encode(&completion)?;
        let response_asset = self.db(move |s| s.put_asset(&bytes)).await?;
        self.append(session,"audit.note",json!({"action":"kb.organization.response","operation_id":args.operation_id,"request_id":request_id,
            "response_asset":response_asset,"usage":completion.usage,"finish_reason":completion.finish_reason})).await?;
        let mark = reference.clone();
        let saved = response_asset.clone();
        self.organization_receipt(move |s| s.kb_organization_response(&mark, generation, saved))
            .await?;
        if cancel.is_cancelled() || !self.organization_allowed(session) {
            return Err(stopped());
        }
        if !matches!(completion.finish_reason.as_str(), "stop" | "end_turn")
            || completion
                .message
                .get("tool_calls")
                .is_some_and(|v| !v.as_array().is_some_and(Vec::is_empty))
        {
            return Err(RpcError::new(
                CONFLICT,
                "organization returned incomplete text or tool calls",
            )
            .with_data(json!({"code":"kb_organization_output_invalid"})));
        }
        let primaries = input["targets"]
            .as_array()
            .ok_or_else(|| problem("invalid frozen organization targets"))?
            .iter()
            .map(|target| {
                serde_json::from_value::<Uuid>(target["primary_source_item_id"].clone())
                    .map_err(|_| problem("invalid frozen organization primary"))
            })
            .collect::<Result<std::collections::BTreeSet<_>, _>>()?;
        let edits = crate::kb::parse_organization_output(
            completion.message["content"].as_str().unwrap_or(""),
            &primaries,
        )?;
        let operation = args.operation_id;
        let runtime = self.clone();
        let saved = tokio::task::spawn_blocking(move || {
            kb.with_merge_service(|view| {
                view.organization_finish(
                    &subject,
                    &reference,
                    generation,
                    edits,
                    response_asset,
                    || {
                        if cancel.is_cancelled() || !runtime.organization_allowed(session) {
                            return Err(stopped());
                        }
                        Ok(())
                    },
                )
            })
        })
        .await
        .map_err(|_| problem("organization candidate save failed"))??;
        self.append(session,"audit.note",json!({"action":"kb.organization.completed","operation_id":operation,"candidate_job_id":saved.candidate_job_id,
            "requires_review":true,"source_unchanged":true})).await?;
        Ok(())
    }
}
