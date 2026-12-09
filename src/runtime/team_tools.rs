//! Explicitly enabled, bounded read-only tool loops for team members.
//!
//! The legacy single-request member path lives in team.rs and is deliberately
//! untouched. Manual and automatic tool runs share this driver, its durable
//! evidence boundaries, frozen budgets, cancellation and final progress.
use super::*;
use crate::team::{MAX_INBOX_BYTES_PER_STEP, MemberRunProgress, MemberStepError, MemberToolCall};

pub(super) const MEMBER_BASE_TOOL_NAMES: [&str; 5] =
    ["file.read", "file.list", "file.glob", "file.search", "help"];

/// One authoritative dynamic registry for definitions, help validation and
/// execution admission. KB presence is a per-runtime registry condition, not
/// a capability or durable grant.
pub(super) fn member_tool_names(runtime: &RuntimeService) -> Vec<&'static str> {
    let mut names = MEMBER_BASE_TOOL_NAMES.to_vec();
    if runtime.kb_available() {
        names.extend_from_slice(&super::kb_tools::KB_READ_ONLY_TOOL_NAMES);
    }
    if runtime.member_kb_proposal_available() {
        names.extend_from_slice(&super::kb_tools::KB_PROPOSAL_TOOL_NAMES);
    }
    names
}
pub(super) const MAX_MEMBER_REQUEST_BYTES: usize = 1024 * 1024;
pub(super) const MAX_MEMBER_TOOL_RESULT_BYTES: usize = 1024 * 1024;

pub struct MemberToolRunSuccess {
    pub resolved: ModelSelection,
    pub completion: Completion,
    pub progress: MemberRunProgress,
}

pub struct MemberToolRunFailure {
    pub error: RpcError,
    pub progress: MemberRunProgress,
}

/// Resolve one frozen model for the whole tool run. An explicit tools=true
/// request never silently degrades to the legacy no-tool request.
pub(super) fn member_tool_model(
    runtime: &RuntimeService,
    selection: &ModelSelection,
) -> Result<ActiveModel, RpcError> {
    member_tool_model_with_thinking(runtime, selection, None)
}

pub(super) fn member_tool_model_with_thinking(
    runtime: &RuntimeService,
    selection: &ModelSelection,
    thinking_level: Option<&str>,
) -> Result<ActiveModel, RpcError> {
    let model = runtime
        .registry()
        .resolve_with_thinking(selection, thinking_level)?;
    if !model.capabilities.tools {
        return Err(member_error(
            "member_tools_unsupported",
            "protocol",
            "the selected member model does not support tools",
        ));
    }
    Ok(model)
}

/// Adapt a team member's generation config when persisted plain-text member
/// history lacks the reasoning or continuation carrier required by the model's
/// default thinking/reasoning mode (e.g. Run 2+ or message wake on DeepSeek
/// thinking+tools or OpenAI Responses reasoning). A fresh member run without
/// prior plain-text assistant history preserves its configured reasoning mode.
pub(super) fn member_history_compatible_model(
    model: ActiveModel,
    messages: &[Value],
    has_tools: bool,
) -> Result<ActiveModel, RpcError> {
    let has_plain_assistant = messages.iter().any(|message| {
        message["role"] == "assistant"
            && message.get(crate::providers::continuation::FIELD).is_none()
            && !message
                .get("reasoning_content")
                .is_some_and(Value::is_string)
    });
    if !has_plain_assistant {
        return Ok(model);
    }
    let needs_strip = match model.config.profile {
        chat::Profile::OpenAiResponses => {
            crate::providers::responses::continuation::enabled(&model.config)
        }
        chat::Profile::DeepSeek => has_tools && model.config.thinking_enabled(),
        chat::Profile::OpenAi | chat::Profile::AnthropicMessages => false,
    };
    if !needs_strip {
        return Ok(model);
    }
    let mut config = crate::compaction::l2_summary_provider_config(&model.config);
    if config.profile == chat::Profile::DeepSeek {
        // DeepSeek defaults `thinking: None` to thinking_enabled() == true, so
        // plain-text tool history requires an explicit disabled switch.
        config.thinking = Some(false);
    } else if super::turn::responses_supports_explicit_off(&model) {
        // Responses models that declare explicit off (`none`) send
        // `reasoning: {"effort": "none"}` so default-reasoning gateways do not
        // silently run reasoning when continuation is stripped.
        config.thinking = Some(false);
    }
    let client = model
        .client
        .with_generation_config(config.clone())
        .map_err(|_| problem("member provider configuration is invalid"))?;
    Ok(ActiveModel {
        selection: model.selection,
        config,
        capabilities: model.capabilities,
        client: Arc::new(client),
    })
}

pub(super) fn member_tool_capability(
    runtime: &RuntimeService,
    selection: &ModelSelection,
) -> Result<bool, RpcError> {
    Ok(runtime.registry().resolve(selection)?.capabilities.tools)
}

/// Definitions originate at the real ToolHost, then pass through an exact
/// allowlist in a stable order. In particular, help cannot enumerate schemas
/// for write/edit/command even though those exist in the main-agent host.
#[cfg(test)]
pub(super) fn member_tool_definitions(runtime: &RuntimeService) -> Result<Vec<Value>, RpcError> {
    member_tool_definitions_for(runtime, tool_description::Version::RequiredV1, false)
}

fn member_tool_definitions_for(
    runtime: &RuntimeService,
    version: tool_description::Version,
    team_send: bool,
) -> Result<Vec<Value>, RpcError> {
    let host = runtime.tools.definitions();
    let kb_definitions = super::kb_tools::member_definitions();
    let mut names = member_tool_names(runtime);
    if team_send {
        names.push(super::team_messaging::SEND);
    }
    let mut registry = Vec::with_capacity(names.len());
    for allowed in &names {
        let mut definition = if *allowed == super::team_messaging::SEND {
            Some(super::team_messaging::send_definition(false))
        } else if MEMBER_BASE_TOOL_NAMES.contains(allowed) {
            host.iter()
                .find(|definition| definition["function"]["name"] == *allowed)
                .cloned()
        } else {
            kb_definitions
                .iter()
                .find(|definition| definition["function"]["name"] == *allowed)
                .cloned()
        }
        .ok_or_else(|| problem("member read-only tool definitions are unavailable"))?;
        if *allowed == "help" {
            let name_count = {
                let list = definition
                    .pointer_mut("/function/parameters/properties/names/items/enum")
                    .and_then(Value::as_array_mut)
                    .ok_or_else(|| problem("member help schema is unavailable"))?;
                *list = names.iter().map(|name| json!(name)).collect();
                list.len()
            };
            if let Some(max) =
                definition.pointer_mut("/function/parameters/properties/names/maxItems")
            {
                *max = json!(name_count);
            }
        }
        registry.push(definition);
    }
    Ok(wire_definitions_with_version(registry, version))
}

pub(super) fn kb_arguments_oversized(arguments: &Value) -> Result<bool, RpcError> {
    Ok(serde_json::to_vec(arguments)
        .map_err(|_| problem("cannot encode kb arguments"))?
        .len()
        > super::kb_tools::MAX_ARGUMENT_BYTES)
}

fn validate_slots(slots: &[CallSlot]) -> Result<(), RpcError> {
    let mut ids = HashSet::with_capacity(slots.len());
    for slot in slots {
        if slot.provider_tool_id.trim().is_empty()
            || slot.provider_tool_name.trim().is_empty()
            || !ids.insert(slot.provider_tool_id.as_str())
        {
            return Err(member_error(
                "member_tool_call_identity",
                "protocol",
                "invalid member tool call identity",
            ));
        }
    }
    Ok(())
}

pub(super) fn member_call_slots(message: &Value) -> Result<Vec<CallSlot>, RpcError> {
    let slots = call_slots(message)?;
    validate_slots(&slots)?;
    Ok(slots)
}

pub(super) fn member_error(code: &str, kind: &str, message: &'static str) -> RpcError {
    problem(message).with_data(json!({"kind":kind,"code":code}))
}

fn provider_error(error: crate::providers::chat::ProviderError) -> RpcError {
    RpcError::new(NOT_READY, "member provider invocation failed").with_data(json!({
        "kind": error.kind(),
        "code": error.code(),
        "http_status": error.http_status(),
    }))
}

fn error_parts(error: &RpcError) -> (String, String, Option<u16>) {
    let data = error.data.clone().unwrap_or(Value::Null);
    (
        data.get("kind")
            .and_then(Value::as_str)
            .unwrap_or("provider")
            .to_owned(),
        data.get("code")
            .and_then(Value::as_str)
            .unwrap_or("member_provider_error")
            .to_owned(),
        data.get("http_status")
            .and_then(Value::as_u64)
            .and_then(|value| u16::try_from(value).ok()),
    )
}

struct Engine {
    runtime: Arc<RuntimeService>,
    runs: Arc<ActiveRunRegistry>,
    session: Uuid,
    run_id: Uuid,
    member_id: Uuid,
    model: ActiveModel,
    messages: Vec<Value>,
    definitions: Vec<Value>,
    settings: RuntimeSettings,
    token: CancellationToken,
    process_epoch: Option<String>,
    started: Instant,
    steps: u64,
    requests: u64,
    tools_used: u64,
    message_wake: bool,
    #[cfg(test)]
    expire_before_remaining: bool,
}

#[derive(Clone)]
struct InboxBatch {
    ids: Vec<Uuid>,
    injected_at: String,
}

/// Durable-row classification for unfinished member evidence. Only a started
/// KB read is interrupted; other started tools keep the historical
/// unknown/unknown target.
pub(super) fn unfinished_target(
    status: &str,
    durable_tool_name: &str,
    _slot_name: &str,
) -> Option<&'static str> {
    match status {
        "intent" | "prepared" => Some("interrupted"),
        "started" if super::kb_tools::is_read_only_tool_name(durable_tool_name) => {
            Some("interrupted")
        }
        "started" => Some("unknown"),
        _ => None,
    }
}

impl Engine {
    fn progress(&self) -> MemberRunProgress {
        MemberRunProgress {
            steps_used: self.steps,
            requests_used: self.requests,
            tools_used: self.tools_used,
            active_ms: u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX),
        }
    }

    fn remaining(&self) -> Result<Duration, RpcError> {
        let total = Duration::from_secs(self.settings.max_turn_seconds);
        let remaining = total.saturating_sub(self.started.elapsed());
        if remaining.is_zero() {
            Err(member_error(
                "member_time_budget",
                "budget",
                "member run time budget exhausted",
            ))
        } else {
            Ok(remaining)
        }
    }

    fn control(&self) -> Result<(), RpcError> {
        if self.runtime.closing.load(Ordering::SeqCst)
            || self.runtime.is_poisoned()
            || !self.runs.is_accepting()
        {
            return Err(RpcError::new(NOT_READY, "member runtime is stopping"));
        }
        if self.token.is_cancelled() {
            return Err(member_error(
                "member_stopped",
                "cancelled",
                "member run was stopped",
            ));
        }
        self.remaining().map(|_| ())
    }

    fn build_checked_request(&self) -> Result<Value, RpcError> {
        let request = chat::build_request(&self.model.config, &self.messages, &self.definitions)
            .map_err(|error| {
                member_error(
                    error.code(),
                    "protocol",
                    "member tool request configuration is unsupported",
                )
            })?;
        let encoded = encode(&request)?;
        let bytes = encoded.len();
        let input_tokens = crate::compaction::estimate_script_tokens(&encoded);
        let budget = crate::compaction::ContextBudget::new(
            self.model.capabilities.context_window,
            self.model.config.max_output_tokens,
            self.settings.context_budget_tokens,
        );
        if bytes > MAX_MEMBER_REQUEST_BYTES || input_tokens > budget.main_strict_limit() {
            return Err(member_error(
                "member_context_budget",
                "budget",
                "member context budget exhausted",
            ));
        }
        Ok(request)
    }

    fn fitting_request(&mut self, trim_history: bool, keep: usize) -> Result<Value, RpcError> {
        loop {
            match self.build_checked_request() {
                Err(error)
                    if trim_history
                        && self.messages.len() > keep
                        && error_parts(&error).1 == "member_context_budget" =>
                {
                    // Only the first, not-yet-sent wake request may drop old history.
                    self.messages.remove(1);
                }
                request => return request,
            }
        }
    }

    /// Poll at the boundary after the previous tool results. The receipt is
    /// committed together with the exact request containing these messages.
    async fn request_with_deliveries(&mut self) -> Result<(Value, InboxBatch), RpcError> {
        let (session, member_id, run_id) = (self.session, self.member_id, self.run_id);
        let pending = self
            .runtime
            .db(move |store| store.member_step_deliveries(session, member_id, run_id))
            .await?;
        let first_wake = self.message_wake && self.steps == 0;
        let mut request = self.fitting_request(first_wake, 2)?;
        let mut batch = InboxBatch {
            ids: Vec::new(),
            injected_at: now(),
        };
        let mut bytes = 0usize;
        for message in pending {
            let rendered = crate::context::render_member_team_content(&message, &batch.injected_at);
            let next = bytes + rendered.len();
            if bytes != 0 && next > MAX_INBOX_BYTES_PER_STEP {
                break;
            }
            self.messages
                .push(json!({"role":"user","content":rendered}));
            match self.fitting_request(first_wake && batch.ids.is_empty(), 3) {
                Ok(fitted) => {
                    request = fitted;
                    batch.ids.push(message.id);
                    bytes = next;
                }
                Err(error)
                    if error_parts(&error).1 == "member_context_budget"
                        && !(first_wake && batch.ids.is_empty()) =>
                {
                    // Deferred messages stay pending for a later boundary or wake.
                    self.messages.pop();
                    break;
                }
                Err(error) => return Err(error),
            }
        }
        if first_wake && batch.ids.is_empty() {
            return Err(member_error(
                "member_delivery_unavailable",
                "policy",
                "no message is available for this wake",
            ));
        }
        Ok((request, batch))
    }

    async fn settle_unsent_step(
        &self,
        request_id: Uuid,
        inbox: InboxBatch,
    ) -> Result<(), RpcError> {
        let released = if inbox.ids.is_empty() {
            Ok(())
        } else {
            let run_id = self.run_id;
            self.runtime
                .db(move |store| {
                    store.release_unsent_member_deliveries(run_id, &inbox.ids, &inbox.injected_at)
                })
                .await
        };
        let settled = self
            .runtime
            .settle_budget(self.session, request_id, "not_sent", None)
            .await;
        released.and(settled)
    }

    fn step_error(error: &RpcError) -> MemberStepError {
        let (kind, code, http_status) = error_parts(error);
        MemberStepError {
            kind,
            code,
            http_status,
        }
    }

    async fn prepare_step(
        &self,
        step_index: u32,
        request: &Value,
        inbox: InboxBatch,
    ) -> Result<(), RpcError> {
        let session = self.session;
        let run_id = self.run_id;
        let member_id = self.member_id;
        let process_epoch = self.process_epoch.clone();
        let selection = self.model.selection.clone();
        let tools = Value::Array(self.definitions.clone());
        let request = request.clone();
        self.runtime
            .db(move |store| {
                store.prepare_member_step_with_deliveries(
                    session,
                    run_id,
                    member_id,
                    step_index,
                    &request,
                    &selection,
                    &tools,
                    process_epoch.as_deref(),
                    &inbox.ids,
                    &inbox.injected_at,
                )
            })
            .await?;
        Ok(())
    }

    async fn record_step(
        &self,
        step_index: u32,
        completion: Option<&Completion>,
        error: Option<&RpcError>,
    ) -> Result<(), RpcError> {
        let response = completion
            .map(serde_json::to_value)
            .transpose()
            .map_err(|_| problem("member response encoding failed"))?;
        let finish_reason = completion.map(|completion| completion.finish_reason.clone());
        let usage = completion.and_then(|completion| completion.usage.clone());
        let step_error = error.map(Self::step_error);
        let session = self.session;
        let run_id = self.run_id;
        let member_id = self.member_id;
        self.runtime
            .db(move |store| {
                store.record_member_step_response(
                    session,
                    run_id,
                    member_id,
                    step_index,
                    response.as_ref(),
                    finish_reason.as_deref(),
                    usage.as_ref(),
                    step_error.as_ref(),
                )
            })
            .await?;
        Ok(())
    }

    async fn record_intent(&self, step_index: u32, slot: &CallSlot) -> Result<(), RpcError> {
        let process_epoch = self.process_epoch.clone();
        let call_id = slot.call_id;
        let provider_tool_id = slot.provider_tool_id.clone();
        let tool_name = slot.name.clone();
        let arguments_raw = slot.raw_arguments.clone();
        let session = self.session;
        let run_id = self.run_id;
        let member_id = self.member_id;
        self.runtime
            .db(move |store| {
                store.record_member_tool_intent(
                    session,
                    run_id,
                    member_id,
                    step_index,
                    call_id,
                    &provider_tool_id,
                    &tool_name,
                    &arguments_raw,
                    process_epoch.as_deref(),
                )
            })
            .await?;
        Ok(())
    }

    async fn record_prepared(
        &self,
        step_index: u32,
        slot: &CallSlot,
        plan_hash: &str,
        risk: &str,
        effect: &str,
    ) -> Result<(), RpcError> {
        let process_epoch = self.process_epoch.clone();
        let call_id = slot.call_id;
        let plan_hash = plan_hash.to_owned();
        let risk = risk.to_owned();
        let effect = effect.to_owned();
        let session = self.session;
        let run_id = self.run_id;
        let member_id = self.member_id;
        self.runtime
            .db(move |store| {
                store.record_member_tool_prepared(
                    session,
                    run_id,
                    member_id,
                    step_index,
                    call_id,
                    &plan_hash,
                    &risk,
                    &effect,
                    process_epoch.as_deref(),
                )
            })
            .await?;
        Ok(())
    }

    async fn record_started(&self, step_index: u32, slot: &CallSlot) -> Result<(), RpcError> {
        let process_epoch = self.process_epoch.clone();
        let call_id = slot.call_id;
        let session = self.session;
        let run_id = self.run_id;
        let member_id = self.member_id;
        self.runtime
            .db(move |store| {
                store.record_member_tool_started(
                    session,
                    run_id,
                    member_id,
                    step_index,
                    call_id,
                    process_epoch.as_deref(),
                )
            })
            .await?;
        Ok(())
    }

    fn activity(&self, call: &MemberToolCall) {
        let _ = self.runtime.events.send(notification(
            "team.activity",
            json!({
                "session_id": self.session,
                "kind": "tool",
                "member_id": self.member_id,
                "run_id": self.run_id,
                "step_index": call.step_index,
                "call_id": call.id,
                "tool_name": call.tool_name,
                "status": call.status,
                "effect": call.effect,
                "created_at": call.created_at,
            }),
        ));
    }

    async fn record_result(
        &self,
        step_index: u32,
        slot: &CallSlot,
        result: &Value,
        effect: &str,
        format_error: bool,
        denied: bool,
    ) -> Result<(), RpcError> {
        let process_epoch = self.process_epoch.clone();
        let call_id = slot.call_id;
        let result_value = result.clone();
        let effect = effect.to_owned();
        let session = self.session;
        let run_id = self.run_id;
        let member_id = self.member_id;
        let call = self
            .runtime
            .db(move |store| {
                if denied {
                    store.record_member_tool_denied(
                        session,
                        run_id,
                        member_id,
                        step_index,
                        call_id,
                        &result_value,
                        &effect,
                        format_error,
                        process_epoch.as_deref(),
                    )
                } else {
                    store.record_member_tool_result(
                        session,
                        run_id,
                        member_id,
                        step_index,
                        call_id,
                        &result_value,
                        &effect,
                        format_error,
                        process_epoch.as_deref(),
                    )
                }
            })
            .await?;
        self.activity(&call);
        Ok(())
    }

    async fn reject_budget(&self, step_index: u32, slot: &CallSlot) -> Result<(), RpcError> {
        let normalized = json!({
            "status":"interrupted",
            "effect":"none",
            "result":{"code":"member_tool_budget","not_executed":true},
            "artifacts":[],
        });
        let process_epoch = self.process_epoch.clone();
        let session = self.session;
        let run_id = self.run_id;
        let member_id = self.member_id;
        let call_id = slot.call_id;
        let provider_tool_id = slot.provider_tool_id.clone();
        let tool_name = slot.name.clone();
        let arguments_raw = slot.raw_arguments.clone();
        let call = self
            .runtime
            .db(move |store| {
                store.record_member_tool_budget_rejection(
                    session,
                    run_id,
                    member_id,
                    step_index,
                    call_id,
                    &provider_tool_id,
                    &tool_name,
                    &arguments_raw,
                    &normalized,
                    false,
                    process_epoch.as_deref(),
                )
            })
            .await?;
        self.activity(&call);
        Ok(())
    }

    async fn record_interrupted_evidence(
        &self,
        step_index: u32,
        slot: &CallSlot,
    ) -> Result<(), RpcError> {
        let normalized = json!({
            "status":"interrupted",
            "effect":"none",
            "result":{"code":"member_tool_interrupted","not_executed":true},
            "artifacts":[],
        });
        let process_epoch = self.process_epoch.clone();
        let session = self.session;
        let run_id = self.run_id;
        let member_id = self.member_id;
        let call_id = slot.call_id;
        let provider_tool_id = slot.provider_tool_id.clone();
        let tool_name = slot.name.clone();
        let arguments_raw = slot.raw_arguments.clone();
        let call = self
            .runtime
            .db(move |store| {
                store.record_member_tool_interrupted_evidence(
                    session,
                    run_id,
                    member_id,
                    step_index,
                    call_id,
                    &provider_tool_id,
                    &tool_name,
                    &arguments_raw,
                    &normalized,
                    false,
                    process_epoch.as_deref(),
                )
            })
            .await?;
        self.activity(&call);
        Ok(())
    }

    async fn denied(
        &self,
        step_index: u32,
        slot: &CallSlot,
        code: &str,
        format_error: bool,
    ) -> Result<Value, RpcError> {
        let normalized = json!({
            "status":"failed",
            "effect":"none",
            "result":{"code":code,"format_error":format_error,"not_executed":true},
            "artifacts":[],
        });
        self.record_result(step_index, slot, &normalized, "none", format_error, true)
            .await?;
        Ok(normalized)
    }

    fn start_fn(
        &self,
        step_index: u32,
        slot: &CallSlot,
        plan_hash: String,
    ) -> crate::tools::StartFn {
        let storage = self.runtime.store.clone();
        let runs = self.runs.clone();
        let session = self.session;
        let run_id = self.run_id;
        let member_id = self.member_id;
        let call_id = slot.call_id;
        let process_epoch = self.process_epoch.clone();
        Box::new(move || {
            // Revalidate the durable run/dispatch at the actual execution
            // boundary. The started method is idempotent for this second check.
            let mut store = storage
                .lock()
                .map_err(|_| ToolError::new("admission_revoked", false))?;
            store
                .record_member_tool_started(
                    session,
                    run_id,
                    member_id,
                    step_index,
                    call_id,
                    process_epoch.as_deref(),
                )
                .map_err(|_| ToolError::new("admission_revoked", false))?;
            drop(store);
            if runs.consume_tool_permit(run_id, call_id, &plan_hash) {
                Ok(())
            } else {
                Err(ToolError::new("admission_revoked", false))
            }
        })
    }

    async fn record_small_outcome(
        &self,
        step_index: u32,
        slot: &CallSlot,
        outcome: crate::tools::ToolOutcome,
    ) -> Result<Value, RpcError> {
        let format_error = outcome.result["format_error"] == true;
        let outcome_effect = outcome.effect.clone();
        let mut normalized = json!({
            "status":outcome.status,
            "effect":outcome.effect,
            "result":outcome.result,
            "artifacts":[],
        });
        if encode(&normalized)?.len() > MAX_MEMBER_TOOL_RESULT_BYTES {
            normalized = json!({
                "status":"failed",
                "effect":outcome_effect,
                "result":{"code":"member_tool_result_too_large"},
                "artifacts":[],
            });
        }
        self.record_result(
            step_index,
            slot,
            &normalized,
            &outcome_effect,
            format_error,
            false,
        )
        .await?;
        Ok(normalized)
    }

    async fn execute_kb_read(
        &mut self,
        step_index: u32,
        slot: CallSlot,
        arguments: Value,
    ) -> Result<Value, RpcError> {
        let Some(kb) = self.runtime.kb.get().cloned() else {
            return self
                .denied(step_index, &slot, "member_tool_unsupported", false)
                .await;
        };
        if kb_arguments_oversized(&arguments)? {
            return self
                .denied(step_index, &slot, "kb_arguments_too_large", false)
                .await;
        }
        let plan_hash = super::kb_tools::kb_hash(&slot.name, &arguments);
        self.record_prepared(step_index, &slot, &plan_hash, "allow", "none")
            .await?;
        self.control()?;
        let not_after = Instant::now()
            .checked_add(self.remaining()?)
            .ok_or_else(|| {
                member_error("member_time_budget", "budget", "member deadline is invalid")
            })?;
        self.record_started(step_index, &slot).await?;
        #[cfg(test)]
        super::kb_tools::wait_kb_test_gate(self.session, 0).await;
        if !self
            .runs
            .issue_tool_permit(self.run_id, slot.call_id, plan_hash.clone())
        {
            let outcome = super::kb_tools::interrupted("admission_revoked");
            return self.record_small_outcome(step_index, &slot, outcome).await;
        }
        let start = self.start_fn(step_index, &slot, plan_hash);
        #[cfg(test)]
        super::kb_tools::wait_kb_test_gate(self.session, 1).await;
        if let Err(error) = start() {
            let outcome = super::kb_tools::interrupted(error.code);
            return self.record_small_outcome(step_index, &slot, outcome).await;
        }
        // No worker is created before these checks: cancellation, deadline or
        // admission revocation is a pre-dispatch interruption.
        if self.token.is_cancelled() {
            let outcome = super::kb_tools::interrupted("cancelled");
            return self.record_small_outcome(step_index, &slot, outcome).await;
        }
        if Instant::now() >= not_after {
            let outcome = super::kb_tools::interrupted("timeout");
            return self.record_small_outcome(step_index, &slot, outcome).await;
        }
        let session = self.session;
        let name = slot.name.clone();
        let args = arguments;
        let worker = tokio::task::spawn_blocking(move || match name.as_str() {
            "kb.search" => kb.model_search(session, args),
            "kb.item.get" => kb.model_item_get(session, args),
            "kb.category.list" => kb.model_category_list(session, args),
            _ => Err(RpcError::invalid_params("unknown kb tool")),
        });
        #[cfg(test)]
        super::kb_tools::wait_kb_test_gate(self.session, 2).await;
        tokio::pin!(worker);
        let deadline = tokio::time::sleep_until(tokio::time::Instant::from_std(not_after));
        tokio::pin!(deadline);
        let cancel = self.token.clone();
        // Once the read is dispatched, wait for the real worker result. A read
        // has no externally visible effect, so it is never fabricated as an
        // unknown write.
        let result = tokio::select! {
            biased;
            _ = cancel.cancelled() => worker.await,
            _ = &mut deadline => worker.await,
            result = &mut worker => result,
        };
        let outcome = super::kb_tools::outcome_from(result, false);
        self.record_small_outcome(step_index, &slot, outcome).await
    }

    async fn mark_write_unknown(
        &self,
        step_index: u32,
        slot: &CallSlot,
    ) -> Result<Value, RpcError> {
        let process_epoch = self.process_epoch.clone();
        let session = self.session;
        let run_id = self.run_id;
        let member_id = self.member_id;
        let call_id = slot.call_id;
        let call = self
            .runtime
            .db(move |store| {
                store.mark_member_tool_unknown(
                    session,
                    run_id,
                    member_id,
                    step_index,
                    call_id,
                    Some("member write outcome is unknown"),
                    process_epoch.as_deref(),
                )
            })
            .await?;
        self.activity(&call);
        Err(member_error(
            "member_tool_outcome_unknown",
            "tool",
            "member tool outcome is unknown",
        ))
    }

    async fn execute_kb_proposal(
        &mut self,
        step_index: u32,
        slot: CallSlot,
        arguments: Value,
    ) -> Result<Value, RpcError> {
        let Some(kb) = self.runtime.kb.get().cloned() else {
            return self
                .denied(step_index, &slot, "member_tool_unsupported", false)
                .await;
        };
        if kb_arguments_oversized(&arguments)? {
            return self
                .denied(step_index, &slot, "kb_arguments_too_large", false)
                .await;
        }
        let plan_hash = super::kb_tools::kb_hash(&slot.name, &arguments);
        // A proposal is a pending-write: prepared must never claim confirmed.
        self.record_prepared(step_index, &slot, &plan_hash, "allow", "unknown")
            .await?;
        self.control()?;
        let not_after = Instant::now()
            .checked_add(self.remaining()?)
            .ok_or_else(|| {
                member_error("member_time_budget", "budget", "member deadline is invalid")
            })?;
        self.record_started(step_index, &slot).await?;
        #[cfg(test)]
        super::kb_tools::wait_kb_test_gate(self.session, 0).await;
        if !self
            .runs
            .issue_tool_permit(self.run_id, slot.call_id, plan_hash.clone())
        {
            let outcome = super::kb_tools::interrupted("admission_revoked");
            return self.record_small_outcome(step_index, &slot, outcome).await;
        }
        let start = self.start_fn(step_index, &slot, plan_hash);
        #[cfg(test)]
        super::kb_tools::wait_kb_test_gate(self.session, 1).await;
        if let Err(error) = start() {
            let outcome = super::kb_tools::interrupted(error.code);
            return self.record_small_outcome(step_index, &slot, outcome).await;
        }
        if self.token.is_cancelled() {
            let outcome = super::kb_tools::interrupted("cancelled");
            return self.record_small_outcome(step_index, &slot, outcome).await;
        }
        if Instant::now() >= not_after {
            let outcome = super::kb_tools::interrupted("timeout");
            return self.record_small_outcome(step_index, &slot, outcome).await;
        }
        let session = self.session;
        let call_id = slot.call_id;
        let name = slot.name.clone();
        let args = arguments;
        let worker = tokio::task::spawn_blocking(move || {
            super::kb_tools::model_member_proposal_create(&name, &kb, session, call_id, args)
        });
        #[cfg(test)]
        super::kb_tools::wait_kb_test_gate(self.session, 2).await;
        tokio::pin!(worker);
        let deadline = tokio::time::sleep_until(tokio::time::Instant::from_std(not_after));
        tokio::pin!(deadline);
        let cancel = self.token.clone();
        // A dispatched proposal may already have committed. Wait for the real
        // worker result rather than fabricating a cancellation/failure.
        let result = tokio::select! {
            biased;
            _ = cancel.cancelled() => worker.await,
            _ = &mut deadline => worker.await,
            result = &mut worker => result,
        };
        let outcome = super::kb_tools::outcome_from(result, true);
        if outcome.effect == "unknown" {
            return self.mark_write_unknown(step_index, &slot).await;
        }
        let format_error = outcome.result["format_error"] == true;
        let outcome_effect = outcome.effect.clone();
        let mut normalized = json!({
            "status":outcome.status,
            "effect":outcome.effect,
            "result":outcome.result,
            "artifacts":[],
        });
        if encode(&normalized)?.len() > MAX_MEMBER_TOOL_RESULT_BYTES {
            if outcome_effect == "confirmed" {
                return self.mark_write_unknown(step_index, &slot).await;
            }
            normalized = json!({
                "status":"failed",
                "effect":outcome_effect,
                "result":{"code":"member_tool_result_too_large"},
                "artifacts":[],
            });
        }
        self.record_result(
            step_index,
            &slot,
            &normalized,
            &outcome_effect,
            format_error,
            false,
        )
        .await?;
        Ok(normalized)
    }

    async fn execute_message(
        &self,
        step_index: u32,
        slot: &CallSlot,
        arguments: Value,
    ) -> Result<Value, RpcError> {
        let Ok(args) = serde_json::from_value::<super::team_messaging::MemberSendArgs>(arguments)
        else {
            return self
                .denied(step_index, slot, "invalid_team_message_arguments", true)
                .await;
        };
        if !crate::team::valid_message(&args.content) {
            return self
                .denied(step_index, slot, "invalid_team_message_arguments", true)
                .await;
        }
        let hash = digest(&encode(&(super::team_messaging::SEND, &args.content))?);
        self.record_prepared(step_index, slot, &hash, "allow", "unknown")
            .await?;
        self.control()?;
        self.record_started(step_index, slot).await?;
        if !self
            .runs
            .issue_tool_permit(self.run_id, slot.call_id, hash.clone())
            || self.start_fn(step_index, slot, hash)().is_err()
        {
            return self
                .record_small_outcome(
                    step_index,
                    slot,
                    super::kb_tools::interrupted("admission_revoked"),
                )
                .await;
        }
        let (session, run, member, operation) =
            (self.session, self.run_id, self.member_id, slot.call_id);
        let token = self.token.clone();
        let runs = self.runs.clone();
        let deadline = Instant::now() + self.remaining()?;
        let result = self
            .runtime
            .db(move |store| {
                runs.with_terminal_gate(|| {
                    if token.is_cancelled() || Instant::now() >= deadline {
                        return Err(problem("team message admission revoked"));
                    }
                    store.send_member_message_from_run(
                        session,
                        run,
                        member,
                        &args.content,
                        operation,
                    )
                })
            })
            .await;
        let outcome = match result {
            Ok(sent) => {
                self.runtime
                    .member_message_committed(session, &sent.message, sent.inserted);
                if sent.inserted
                    && let Err(error) = self.runtime.notify_team_message(session).await
                {
                    log::warn!("member message committed but leader notify failed: {error}");
                }
                ToolOutcome {
                    status: "completed".into(),
                    effect: "confirmed".into(),
                    result: json!({"message_id":sent.message.id,"sent_to_leader":true}),
                    artifacts: Vec::new(),
                }
            }
            Err(error) if error.code == STORAGE_ERROR => {
                return self.mark_write_unknown(step_index, slot).await;
            }
            Err(_) => ToolOutcome {
                status: "failed".into(),
                effect: "none".into(),
                result: json!({"code":"team_message_rejected"}),
                artifacts: Vec::new(),
            },
        };
        self.record_small_outcome(step_index, slot, outcome).await
    }

    async fn execute_slot(&mut self, step_index: u32, slot: CallSlot) -> Result<Value, RpcError> {
        self.control()?;
        let tool_names = self
            .definitions
            .iter()
            .filter_map(|definition| definition["function"]["name"].as_str().map(core_tool_name))
            .collect::<Vec<_>>();
        if self.tools_used >= u64::from(self.settings.max_tool_calls) {
            self.reject_budget(step_index, &slot).await?;
            return Err(member_error(
                "member_tool_budget",
                "budget",
                "member tool budget exhausted",
            ));
        }
        self.record_intent(step_index, &slot).await?;
        self.tools_used = self.tools_used.saturating_add(1);

        if !tool_names.contains(&slot.name.as_str()) {
            return self
                .denied(step_index, &slot, "member_tool_unsupported", true)
                .await;
        }
        let (business, description) = tool_description::split(&slot.raw_arguments);
        let arguments = match serde_json::from_str::<Value>(&business) {
            Ok(arguments) => arguments,
            Err(_) => {
                return self
                    .denied(step_index, &slot, "invalid_arguments_json", true)
                    .await;
            }
        };
        if description.is_none()
            && self
                .definitions
                .iter()
                .any(|entry| tool_description::required_for(entry, &slot.name))
        {
            return self
                .denied(step_index, &slot, "invalid_tool_description", true)
                .await;
        }
        let arguments = match decode_wire_arguments(&slot.name, arguments) {
            Ok(arguments) => arguments,
            Err(_) => {
                return self
                    .denied(step_index, &slot, "invalid_arguments", true)
                    .await;
            }
        };
        if slot.name == "help"
            && arguments
                .get("names")
                .and_then(Value::as_array)
                .is_some_and(|names| {
                    names
                        .iter()
                        .any(|name| name.as_str().is_none_or(|name| !tool_names.contains(&name)))
                })
        {
            return self
                .denied(step_index, &slot, "member_tool_unsupported", true)
                .await;
        }

        if slot.name == super::team_messaging::SEND {
            return self.execute_message(step_index, &slot, arguments).await;
        }
        if super::kb_tools::is_read_only_tool_name(&slot.name) {
            return self.execute_kb_read(step_index, slot, arguments).await;
        }
        if super::kb_tools::is_proposal_tool_name(&slot.name) {
            return self.execute_kb_proposal(step_index, slot, arguments).await;
        }
        let help_names = if slot.name == "help" {
            arguments
                .get("names")
                .and_then(Value::as_array)
                .map(|names| {
                    names
                        .iter()
                        .filter_map(Value::as_str)
                        .map(|name| wire_tool_name(name).to_owned())
                        .collect::<Vec<_>>()
                })
        } else {
            None
        };
        let tools = self.runtime.tools.clone();
        let call_id = slot.call_id;
        let name = slot.name.clone();
        let prepared = if matches!(name.as_str(), "command.execute" | "job.start") {
            let deadline = Instant::now() + self.remaining()?;
            super::tool_loop::prepare_command_on_worker(&self.token, deadline, move |cancel| {
                tools.prepare_with_limits(call_id, &name, arguments, &cancel, deadline)
            })
            .await
        } else {
            tokio::task::spawn_blocking(move || tools.prepare(call_id, &name, arguments)).await
        }
        .map_err(|_| problem("member tool prepare worker failed"))?;
        let prepared = match prepared {
            Ok(prepared) => prepared,
            Err(error) => {
                return self
                    .denied(step_index, &slot, error.code, error.format_error)
                    .await;
            }
        };
        if prepared.name != slot.name {
            return self
                .denied(step_index, &slot, "member_tool_unsupported", true)
                .await;
        }
        let risk = match prepared.risk {
            Risk::Allow => "allow",
            Risk::Ask => "ask",
            Risk::Manual => "manual",
        };
        let effect = if slot.name == "help" { "none" } else { "read" };
        let plan_hash = prepared.digest.clone();
        self.record_prepared(step_index, &slot, &plan_hash, risk, effect)
            .await?;
        if prepared.risk != Risk::Allow {
            return self
                .denied(step_index, &slot, "member_tool_requires_approval", false)
                .await;
        }
        self.control()?;
        self.record_started(step_index, &slot).await?;
        if !self
            .runs
            .issue_tool_permit(self.run_id, slot.call_id, plan_hash.clone())
        {
            let normalized = json!({"status":"interrupted","effect":"none","result":{"code":"admission_revoked","not_executed":true},"artifacts":[]});
            self.record_result(step_index, &slot, &normalized, "none", false, false)
                .await?;
            return Ok(normalized);
        }

        let start = self.start_fn(step_index, &slot, plan_hash);
        let not_after = Instant::now()
            .checked_add(self.remaining()?)
            .ok_or_else(|| {
                member_error("member_time_budget", "budget", "member deadline is invalid")
            })?;
        let outcome = if slot.name == "help" {
            match start() {
                Ok(()) => ToolOutcome {
                    status: "completed".into(),
                    effect: "none".into(),
                    result: json!({"tools":self.definitions.iter().filter(|definition| {
                        help_names.as_ref().is_none_or(|names| {
                            names.iter().any(|name| {
                                definition["function"]["name"].as_str() == Some(name.as_str())
                            })
                        })
                    }).collect::<Vec<_>>()}),
                    artifacts: Vec::new(),
                },
                Err(error) => ToolOutcome {
                    status: "failed".into(),
                    effect: "none".into(),
                    result: json!({"code":error.code,"format_error":error.format_error,"not_executed":true}),
                    artifacts: Vec::new(),
                },
            }
        } else {
            self.runtime
                .tools
                .execute_with_deadline_and_revocation(
                    prepared,
                    self.token.clone(),
                    start,
                    not_after,
                    self.runtime.storage_poisoned.clone(),
                )
                .await
        };
        let mut artifacts = Vec::new();
        for artifact in outcome.artifacts {
            if digest(&artifact.bytes) != artifact.sha256 {
                self.runtime.poison();
                return Err(problem("member tool artifact hash mismatch"));
            }
            let reference = self.runtime.asset(artifact.bytes).await?;
            if reference.sha256 != artifact.sha256 {
                self.runtime.poison();
                return Err(problem("persisted member artifact hash mismatch"));
            }
            artifacts.push(json!({
                "asset":reference,
                "media_type":artifact.media_type,
            }));
        }
        let format_error = outcome.result["format_error"] == true;
        let outcome_status = outcome.status.clone();
        let outcome_effect = outcome.effect.clone();
        let outcome_result = outcome.result.clone();
        let mut normalized = json!({
            "status":outcome_status,
            "effect":outcome_effect,
            "result":outcome_result,
            "artifacts":artifacts,
        });
        if encode(&normalized)?.len() > MAX_MEMBER_TOOL_RESULT_BYTES {
            normalized = json!({
                "status":"failed",
                "effect":outcome_effect,
                "result":{"code":"member_tool_result_too_large"},
                "artifacts":[],
            });
        }
        if outcome.effect == "unknown" {
            let process_epoch = self.process_epoch.clone();
            let call_id = slot.call_id;
            let session = self.session;
            let run_id = self.run_id;
            let member_id = self.member_id;
            let call = self
                .runtime
                .db(move |store| {
                    store.mark_member_tool_unknown(
                        session,
                        run_id,
                        member_id,
                        step_index,
                        call_id,
                        Some("member tool outcome is unknown"),
                        process_epoch.as_deref(),
                    )
                })
                .await?;
            self.activity(&call);
            return Err(member_error(
                "member_tool_outcome_unknown",
                "tool",
                "member tool outcome is unknown",
            ));
        }
        self.record_result(
            step_index,
            &slot,
            &normalized,
            &outcome.effect,
            format_error,
            false,
        )
        .await?;
        Ok(normalized)
    }

    async fn settle_unfinished(
        &mut self,
        step_index: u32,
        slots: &[CallSlot],
    ) -> Result<(), RpcError> {
        let session = self.session;
        let run_id = self.run_id;
        let member_id = self.member_id;
        let mut rows = self
            .runtime
            .db(move |store| store.member_tool_calls(session, run_id, member_id))
            .await?;
        for slot in slots {
            let mut status = rows
                .iter()
                .find(|row| row.id == slot.call_id)
                .map(|row| row.status.clone());
            let mut durable_tool_name = rows
                .iter()
                .find(|row| row.id == slot.call_id)
                .map(|row| row.tool_name.clone())
                .unwrap_or_default();
            if status.is_none() {
                if self.tools_used < u64::from(self.settings.max_tool_calls)
                    && self.record_intent(step_index, slot).await.is_ok()
                {
                    self.tools_used = self.tools_used.saturating_add(1);
                    status = Some("intent".into());
                    rows = self
                        .runtime
                        .db(move |store| store.member_tool_calls(session, run_id, member_id))
                        .await?;
                    durable_tool_name = rows
                        .iter()
                        .find(|row| row.id == slot.call_id)
                        .map(|row| row.tool_name.clone())
                        .unwrap_or_default();
                } else {
                    // Terminal runs cannot acquire ordinary intent, but the
                    // provider-issued call still gets bounded, non-counted
                    // interrupted evidence instead of disappearing silently.
                    self.record_interrupted_evidence(step_index, slot).await?;
                    continue;
                }
            }
            let Some(status) = status else {
                continue;
            };
            // The durable row, not the provider slot, decides whether a
            // started read is a KB read. A malformed/inconsistent slot can
            // therefore never reclassify a settled KB read as unknown.
            let Some(target) = unfinished_target(&status, &durable_tool_name, &slot.name) else {
                continue;
            };
            let process_epoch = self.process_epoch.clone();
            let call_id = slot.call_id;
            let reason = format!("member run ended before tool {status} settled");
            let call = self
                .runtime
                .db(move |store| {
                    if target == "unknown" {
                        store.mark_member_tool_unknown(
                            session,
                            run_id,
                            member_id,
                            step_index,
                            call_id,
                            Some(&reason),
                            process_epoch.as_deref(),
                        )
                    } else {
                        store.mark_member_tool_interrupted(
                            session,
                            run_id,
                            member_id,
                            step_index,
                            call_id,
                            Some(&reason),
                            process_epoch.as_deref(),
                        )
                    }
                })
                .await?;
            self.activity(&call);
        }
        Ok(())
    }

    async fn run(&mut self) -> Result<MemberToolRunSuccess, RpcError> {
        let mut step_index = 0u32;
        loop {
            self.control()?;
            if self.steps >= u64::from(self.settings.max_steps) {
                return Err(member_error(
                    "member_step_budget",
                    "budget",
                    "member step budget exhausted",
                ));
            }
            if self.requests >= u64::from(self.settings.max_requests) {
                return Err(member_error(
                    "member_request_budget",
                    "budget",
                    "member request budget exhausted",
                ));
            }
            let (request, inbox) = self.request_with_deliveries().await?;
            step_index = step_index.checked_add(1).ok_or_else(|| {
                member_error("member_step_budget", "budget", "member step overflow")
            })?;
            let request_id = Uuid::new_v4();
            self.runtime
                .admit_budget(
                    self.session,
                    self.run_id,
                    request_id,
                    "member",
                    &self.model,
                    &request,
                )
                .await?;
            if let Err(error) = self.prepare_step(step_index, &request, inbox.clone()).await {
                self.settle_unsent_step(request_id, inbox).await?;
                return Err(error);
            }
            self.steps = self.steps.saturating_add(1);
            self.requests = self.requests.saturating_add(1);

            let pre_send = match self.control() {
                Ok(()) if self.runtime.member_send_allowed(self.session) => {
                    #[cfg(test)]
                    if self.expire_before_remaining {
                        self.started = Instant::now()
                            .checked_sub(Duration::from_secs(
                                self.settings.max_turn_seconds.saturating_add(1),
                            ))
                            .unwrap_or(self.started);
                    }
                    self.remaining()
                }
                Ok(()) => Err(problem("session stopped before member send")),
                Err(error) => Err(error),
            };
            let remaining = match pre_send {
                Ok(remaining) => remaining,
                Err(error) => {
                    self.settle_unsent_step(request_id, inbox).await?;
                    return Err(error);
                }
            };
            let admission = || {
                if self.control().is_err()
                    || !self.runtime.member_send_allowed(self.session)
                    || !self.runtime.member_history_allowed(self.session)
                {
                    return Err(chat::ProviderError::admission_refused());
                }
                Ok(())
            };
            let result = tokio::time::timeout(
                remaining,
                self.model.client.complete_with_admission(
                    request,
                    self.token.clone(),
                    None,
                    Some(&admission),
                ),
            )
            .await;
            let completion = match result {
                Ok(Ok(completion)) => completion,
                Ok(Err(error)) => {
                    if error.code() == "model_admission_refused" {
                        self.settle_unsent_step(request_id, inbox).await?;
                    } else {
                        self.runtime
                            .settle_budget(self.session, request_id, "failed", None)
                            .await?;
                    }
                    let error = provider_error(error);
                    self.record_step(step_index, None, Some(&error)).await?;
                    return Err(error);
                }
                Err(_) => {
                    self.runtime
                        .settle_budget(self.session, request_id, "failed", None)
                        .await?;
                    let error = member_error(
                        "member_time_budget",
                        "budget",
                        "member provider request exceeded the run deadline",
                    );
                    self.record_step(step_index, None, Some(&error)).await?;
                    return Err(error);
                }
            };

            self.runtime
                .settle_budget(
                    self.session,
                    request_id,
                    "completed",
                    completion.usage.clone(),
                )
                .await?;
            let parsed = member_call_slots(&completion.message);
            let slots = match parsed {
                Ok(slots) => slots,
                Err(error) => {
                    self.record_step(step_index, Some(&completion), Some(&error))
                        .await?;
                    return Err(error);
                }
            };
            if slots.is_empty() {
                let valid = completion.message["content"]
                    .as_str()
                    .is_some_and(|content| {
                        !content.trim().is_empty()
                            && content.len() <= crate::team::MAX_MEMBER_OUTPUT_BYTES
                    });
                if !valid {
                    let error = member_error(
                        "member_empty_output",
                        "protocol",
                        "member model returned no final text",
                    );
                    self.record_step(step_index, Some(&completion), Some(&error))
                        .await?;
                    return Err(error);
                }
                self.record_step(step_index, Some(&completion), None)
                    .await?;
                let progress = self.progress();
                return Ok(MemberToolRunSuccess {
                    resolved: self.model.selection.clone(),
                    completion,
                    progress,
                });
            }
            self.record_step(step_index, Some(&completion), None)
                .await?;
            self.messages.push(completion.message.clone());
            for (index, slot) in slots.iter().cloned().enumerate() {
                let provider_tool_id = slot.provider_tool_id.clone();
                let normalized = match self.execute_slot(step_index, slot.clone()).await {
                    Ok(normalized) => normalized,
                    Err(error) => {
                        self.settle_unfinished(step_index, &slots[index..]).await?;
                        return Err(error);
                    }
                };
                self.messages.push(json!({
                    "role":"tool",
                    "tool_call_id":provider_tool_id,
                    "content":serde_json::to_string(&normalized)
                        .map_err(|_| problem("member tool result encoding failed"))?,
                }));
            }
        }
    }
}

impl RuntimeService {
    pub fn member_tool_model(&self, selection: &ModelSelection) -> Result<ActiveModel, RpcError> {
        member_tool_model(self, selection)
    }

    pub fn member_tool_model_with_thinking(
        &self,
        selection: &ModelSelection,
        thinking_level: Option<&str>,
    ) -> Result<ActiveModel, RpcError> {
        member_tool_model_with_thinking(self, selection, thinking_level)
    }

    pub fn supports_member_tools(&self, selection: &ModelSelection) -> Result<bool, RpcError> {
        member_tool_capability(self, selection)
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn member_tool_loop_with_cancel(
        self: &Arc<Self>,
        runs: Arc<ActiveRunRegistry>,
        session: Uuid,
        run_id: Uuid,
        member_id: Uuid,
        model: ActiveModel,
        settings: RuntimeSettings,
        messages: Vec<Value>,
        token: CancellationToken,
        process_epoch: Option<String>,
    ) -> Result<MemberToolRunSuccess, MemberToolRunFailure> {
        self.member_loop(
            runs,
            session,
            run_id,
            member_id,
            model,
            settings,
            messages,
            token,
            process_epoch,
            false,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn member_loop(
        self: &Arc<Self>,
        runs: Arc<ActiveRunRegistry>,
        session: Uuid,
        run_id: Uuid,
        member_id: Uuid,
        model: ActiveModel,
        settings: RuntimeSettings,
        messages: Vec<Value>,
        token: CancellationToken,
        process_epoch: Option<String>,
        message_wake: bool,
    ) -> Result<MemberToolRunSuccess, MemberToolRunFailure> {
        if let Err(error) = self
            .ensure_history_dependencies(session)
            .await
            .and_then(|_| {
                if self.member_history_allowed(session) {
                    Ok(())
                } else {
                    Err(problem("member history requires separate authority"))
                }
            })
        {
            return Err(MemberToolRunFailure {
                error,
                progress: MemberRunProgress::default(),
            });
        }
        let started = Instant::now();
        let settings = settings.unattended_limits();
        // Select once, before the first member step. Every subsequent request,
        // validation and help response uses the immutable engine definitions.
        let definitions = match async {
            settings.validate()?;
            let version = self.tool_description_version(session).await?;
            let can_send =
                model.capabilities.tools && self.db(move |store| store.team_mode(session)).await?;
            if message_wake {
                // A notification never grants the child's workspace tools.
                let definitions = if can_send {
                    vec![super::team_messaging::send_definition(false)]
                } else {
                    Vec::new()
                };
                Ok(wire_definitions_with_version(definitions, version))
            } else {
                member_tool_definitions_for(self, version, can_send)
            }
        }
        .await
        {
            Ok(definitions) => definitions,
            Err(error) => {
                return Err(MemberToolRunFailure {
                    error,
                    progress: MemberRunProgress::default(),
                });
            }
        };
        let model = match member_history_compatible_model(model, &messages, !definitions.is_empty())
        {
            Ok(model) => model,
            Err(error) => {
                return Err(MemberToolRunFailure {
                    error,
                    progress: MemberRunProgress::default(),
                });
            }
        };
        let engine = Engine {
            runtime: self.clone(),
            runs,
            session,
            run_id,
            member_id,
            model,
            messages,
            definitions,
            settings,
            token,
            process_epoch,
            started,
            steps: 0,
            requests: 0,
            tools_used: 0,
            message_wake,
            #[cfg(test)]
            expire_before_remaining: false,
        };
        let mut engine = engine;
        match engine.run().await {
            Ok(success) => Ok(success),
            Err(error) => {
                // The counters advanced by each successful durable admission are
                // mirrored locally; read-back in the progress finalizer rejects
                // any accidental regression instead of overwriting evidence.
                let progress = engine.progress();
                Err(MemberToolRunFailure { error, progress })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn member_tool_identities_are_nonempty_and_unique_per_step() {
        let message = json!({"role":"assistant","tool_calls":[
            {"id":"same","type":"function","function":{"name":"file_read","arguments":"{}"}},
            {"id":"same","type":"function","function":{"name":"file_list","arguments":"{}"}}
        ]});
        let error = match member_call_slots(&message) {
            Ok(_) => panic!("duplicate provider tool ids must fail"),
            Err(error) => error,
        };
        assert_eq!(error.data.unwrap()["code"], "member_tool_call_identity");
    }

    #[tokio::test]
    async fn member_tool_loop_settles_budget_when_deadline_expires_before_send() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let mut store = Storage::open(&temp.path().join("data"), &workspace).unwrap();
        let session = store
            .create_session(Uuid::new_v4(), "member timeout settlement")
            .unwrap()
            .id;
        store.ensure_team(session).unwrap();
        let selection = ModelSelection {
            provider_id: "legacy".into(),
            model_id: "default".into(),
        };
        let member = store
            .create_member(session, "worker", Some(&selection), "")
            .unwrap()
            .id;
        let run_id = Uuid::new_v4();
        let settings = RuntimeSettings {
            max_turn_seconds: 30,
            ..RuntimeSettings::default()
        }
        .unattended_limits();
        let limits = serde_json::to_value(&settings).unwrap();
        store
            .start_member_tool_run_with_id(
                session,
                run_id,
                member,
                Some(&selection),
                "run task",
                None,
                None,
                &limits,
            )
            .unwrap();
        // The two UTF-8 bodies fit in 32 KiB, but the two rendered envelopes do not.
        let text = "收".repeat(5400);
        let first = store
            .send_message(session, None, Some(member), &text)
            .unwrap()
            .id;
        let second = store
            .send_message(session, None, Some(member), &text)
            .unwrap()
            .id;
        let config = ProviderConfig {
            profile: chat::Profile::OpenAi,
            base_url: "http://127.0.0.1:9".into(),
            model: "test-model".into(),
            max_output_tokens: 64,
            api_key_env: "PA_MEMBER_TOOLS_TEST_UNUSED_KEY".into(),
            ..ProviderConfig::default()
        };
        let client = Arc::new(ChatClient::new(config.clone(), "fake-unit-test".into()).unwrap());
        let registry = Arc::new(ProviderRegistry::from_legacy(Some(config), Some(client)));
        let (events, _) = broadcast::channel(32);
        let runtime = RuntimeService::new_configured(
            Arc::new(Mutex::new(store)),
            Arc::new(ToolHost::new(&workspace, crate::tools::ToolSettings::default()).unwrap()),
            registry,
            PromptSettings::default(),
            settings.clone(),
            events,
        );
        runtime.recover().await.unwrap();
        let model = runtime.member_tool_model(&selection).unwrap();
        let definitions = member_tool_definitions(&runtime).unwrap();
        let runs = ActiveRunRegistry::new();
        let token = CancellationToken::new();
        assert!(runs.register(run_id, session, member, None, token.clone()));

        let mut engine = Engine {
            runtime: runtime.clone(),
            runs,
            session,
            run_id,
            member_id: member,
            model,
            messages: vec![
                json!({"role":"system","content":"member"}),
                json!({"role":"user","content":"run task"}),
            ],
            definitions,
            settings,
            token,
            process_epoch: None,
            started: Instant::now(),
            steps: 0,
            requests: 0,
            tools_used: 0,
            message_wake: false,
            expire_before_remaining: true,
        };
        let err = match engine.run().await {
            Ok(_) => panic!("deadline expiry right before send must fail"),
            Err(error) => error,
        };
        assert_eq!(err.data.unwrap()["code"], "member_time_budget");

        assert_eq!(engine.messages.len(), 3);
        assert!(
            engine.messages[2]["content"]
                .as_str()
                .unwrap()
                .contains(&first.to_string())
        );
        let progress = engine.progress();
        runtime
            .db(move |store| {
                assert_eq!(store.message_receipt(first)?, (None, None));
                assert_eq!(
                    store.member_wait_result(
                        session,
                        crate::team::MemberWaitTarget::Message(first)
                    )?["run_id"],
                    json!(run_id)
                );
                assert_eq!(store.message_receipt(second)?, (None, None));
                store.fail_member_run_progress(
                    session,
                    run_id,
                    member,
                    "budget",
                    "member_time_budget",
                    None,
                    &progress,
                )?;
                // Only the new, unbound message starts a wake. The refused one can
                // be picked up with that fresh work, even if its old run is gone.
                assert_eq!(
                    store
                        .pending_member_delivery(session, &Default::default())?
                        .unwrap()
                        .1,
                    second
                );
                let next_run = Uuid::new_v4();
                store.start_member_message_run(
                    session, next_run, member, &selection, &limits, second,
                )?;
                let pending = store.member_step_deliveries(session, member, next_run)?;
                assert_eq!(
                    pending.iter().map(|row| row.id).collect::<Vec<_>>(),
                    [second, first]
                );
                // Failing before prepare leaves the bound wake unmarked and eligible
                // to join the next intentional run. It cannot trigger a wake alone.
                store.fail_member_run_progress(
                    session,
                    next_run,
                    member,
                    "budget",
                    "member_context_budget",
                    None,
                    &MemberRunProgress::default(),
                )?;
                assert!(
                    store
                        .pending_member_delivery(session, &Default::default())?
                        .is_none()
                );
                let fresh = Uuid::new_v4();
                store.start_member_tool_run_with_id(
                    session,
                    fresh,
                    member,
                    Some(&selection),
                    "fresh task",
                    None,
                    None,
                    &limits,
                )?;
                let pending = store.member_step_deliveries(session, member, fresh)?;
                assert_eq!(pending.len(), 2);
                let ids = pending.iter().map(|row| row.id).collect::<Vec<_>>();
                let stamp = now();
                store.prepare_member_step_with_deliveries(
                    session,
                    fresh,
                    member,
                    1,
                    &json!({"messages":[]}),
                    &selection,
                    &json!([]),
                    None,
                    &ids,
                    &stamp,
                )?;
                store.release_unsent_member_deliveries(run_id, &[first], &stamp)?;
                assert_eq!(
                    store.message_receipt(first)?,
                    (Some(fresh), Some(stamp.clone()))
                );
                store.stop_member(session, member)?;
                store.release_unsent_member_deliveries(fresh, &ids, &stamp)?;
                assert!(
                    store
                        .pending_member_delivery(session, &Default::default())?
                        .is_none()
                );
                Ok(())
            })
            .await
            .unwrap();

        let history = runtime.history(session).await.unwrap();
        let admitted: Vec<_> = history
            .iter()
            .filter(|e| e.kind == "budget.admitted" && e.payload["purpose"] == "member")
            .collect();
        let settled: Vec<_> = history
            .iter()
            .filter(|e| e.kind == "budget.settled" && e.payload["status"] == "not_sent")
            .collect();
        assert_eq!(admitted.len(), 1);
        assert_eq!(settled.len(), 1);
        assert_eq!(
            admitted[0].payload["request_id"],
            settled[0].payload["request_id"]
        );
        let ledger = crate::budget::Ledger::from_events(&history).unwrap();
        assert_eq!(ledger.charged_tokens(), 0);
    }

    #[test]
    fn member_history_compatible_model_strips_deepseek_default_and_responses_flags() {
        let history = [
            json!({"role":"system","content":"member"}),
            json!({"role":"user","content":"run 1"}),
            json!({"role":"assistant","content":"plain answer"}),
            json!({"role":"user","content":"run 2"}),
        ];
        let sample_tool = vec![json!({
            "type": "function",
            "function": {
                "name": "file_read",
                "description": "read a file",
                "parameters": {"type":"object","properties":{}}
            }
        })];

        // 1) DeepSeek default (thinking: None -> thinking_enabled() == true) with tools.
        let ds_config = ProviderConfig {
            profile: chat::Profile::DeepSeek,
            base_url: "http://127.0.0.1:9".into(),
            model: "deepseek-chat".into(),
            thinking: None,
            reasoning_effort: None,
            max_output_tokens: 128,
            ..ProviderConfig::default()
        };
        assert!(ds_config.thinking_enabled());
        let ds_client = Arc::new(ChatClient::new(ds_config.clone(), "test-key".into()).unwrap());
        let ds_registry = ProviderRegistry::from_legacy(Some(ds_config), Some(ds_client));
        let ds_model = ds_registry
            .resolve(&ModelSelection {
                provider_id: "legacy".into(),
                model_id: "default".into(),
            })
            .unwrap();
        let adapted_ds = member_history_compatible_model(ds_model, &history, true).unwrap();
        assert_eq!(adapted_ds.config.thinking, Some(false));
        assert!(!adapted_ds.config.thinking_enabled());
        let ds_body = adapted_ds
            .client
            .build_request(&history, &sample_tool)
            .expect("adapted DeepSeek client must build tool request with plain assistant history");
        assert_eq!(ds_body["thinking"], json!({"type":"disabled"}));

        // 2) Responses reasoning + dynamic_tools + configuration_updates.
        let resp_config = ProviderConfig {
            profile: chat::Profile::OpenAiResponses,
            base_url: "http://127.0.0.1:9".into(),
            model: "gpt-5".into(),
            reasoning_effort: Some("medium".into()),
            responses_dynamic_tools: true,
            responses_configuration_updates: true,
            max_output_tokens: 128,
            ..ProviderConfig::default()
        };
        let resp_client =
            Arc::new(ChatClient::new(resp_config.clone(), "test-key".into()).unwrap());
        let resp_registry = ProviderRegistry::from_legacy(Some(resp_config), Some(resp_client));
        let resp_model = resp_registry
            .resolve(&ModelSelection {
                provider_id: "legacy".into(),
                model_id: "default".into(),
            })
            .unwrap();
        let adapted_resp = member_history_compatible_model(resp_model, &history, true).unwrap();
        assert_eq!(adapted_resp.config.reasoning_effort, None);
        assert!(!adapted_resp.config.responses_dynamic_tools);
        assert!(!adapted_resp.config.responses_configuration_updates);
        let resp_body = adapted_resp
            .client
            .build_request(&history, &sample_tool)
            .expect(
                "adapted Responses client must build tool request with plain assistant history",
            );
        assert!(resp_body.get("reasoning").is_none());
        assert!(resp_body.get("include").is_none());

        // 3) Catalog Responses model declaring `"none"` in `thinking_levels`
        //    must explicitly disable reasoning (`reasoning: {"effort": "none"}`)
        //    so default-reasoning gateways do not silently reason, whereas a
        //    catalog model without `"none"` omits `reasoning` to avoid 400s.
        let catalog: crate::providers::catalog::ProviderCatalog = toml::from_str(
            r#"
[default]
provider_id = "resp"
model_id = "with_none"
[providers.resp]
name = "Responses"
profile = "open_ai_responses"
base_url = "http://127.0.0.1:9"
api_key_env = "PA_TEST_MEMBER_RESP_OFF_UNUSED"
[providers.resp.models.with_none]
wire_model = "gpt-5-adaptive"
context_window = 128000
max_output_tokens = 256
thinking = true
thinking_levels = ["none", "medium", "high"]
default_thinking_level = "medium"
responses_dynamic_tools = true
responses_configuration_updates = true
[providers.resp.models.no_none]
wire_model = "o3-reasoning"
context_window = 128000
max_output_tokens = 256
thinking = true
thinking_levels = ["medium", "high"]
default_thinking_level = "medium"
"#,
        )
        .unwrap();
        let cat_registry =
            ProviderRegistry::with_test_lookup(catalog, Arc::new(|_| Some("test-key".into())))
                .unwrap();

        let with_none_model = cat_registry
            .resolve(&ModelSelection {
                provider_id: "resp".into(),
                model_id: "with_none".into(),
            })
            .unwrap();
        let adapted_with_none =
            member_history_compatible_model(with_none_model, &history, true).unwrap();
        assert_eq!(adapted_with_none.config.thinking, Some(false));
        assert_eq!(adapted_with_none.config.reasoning_effort, None);
        let with_none_body = adapted_with_none
            .client
            .build_request(&history, &sample_tool)
            .unwrap();
        assert_eq!(with_none_body["reasoning"], json!({"effort": "none"}));
        assert!(with_none_body.get("include").is_none());

        let no_none_model = cat_registry
            .resolve(&ModelSelection {
                provider_id: "resp".into(),
                model_id: "no_none".into(),
            })
            .unwrap();
        let adapted_no_none =
            member_history_compatible_model(no_none_model, &history, true).unwrap();
        assert_eq!(adapted_no_none.config.thinking, None);
        assert_eq!(adapted_no_none.config.reasoning_effort, None);
        let no_none_body = adapted_no_none
            .client
            .build_request(&history, &sample_tool)
            .unwrap();
        assert!(no_none_body.get("reasoning").is_none());
        assert!(no_none_body.get("include").is_none());
    }
}
