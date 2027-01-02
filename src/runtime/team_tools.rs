//! Explicitly enabled, bounded tool loops for team members.
//!
//! The single-request path in team.rs shares model selection and send limits.
//! Manual and automatic tool runs share this driver, its durable
//! evidence boundaries, frozen budgets, cancellation and final progress.
use super::approval::ApprovalRoute;
use super::*;
use crate::permission::PermissionMode;
use crate::team::{
    MAX_INBOX_BYTES_PER_STEP, MAX_MEMBER_TOOL_ARGUMENT_BYTES, MEMBER_MUTATING_TOOL_NAMES,
    MEMBER_READ_ONLY_TOOL_NAMES, MemberRunProgress, MemberStepError, MemberToolCall, TeamMember,
};

pub(super) const MAX_MEMBER_REQUEST_BYTES: usize = 6 * 1024 * 1024;
pub(super) const MAX_MEMBER_TOOL_RESULT_BYTES: usize = 1024 * 1024;
const MEMBER_COMPACTED_TOOL_KEEP_BYTES: usize = 2048;
const MEMBER_COMPACTED_TOOL_MARKER: &str =
    "\n[Harness: earlier member tool output compacted to stay within context budget]";

pub struct MemberToolRunSuccess {
    pub resolved: ModelSelection,
    pub completion: Completion,
    pub progress: MemberRunProgress,
}

pub struct MemberToolRunFailure {
    pub error: RpcError,
    pub progress: MemberRunProgress,
}

pub(super) fn check_member_request_size(
    bytes: usize,
    input_tokens: u64,
    budget: crate::compaction::ContextBudget,
) -> Result<(), RpcError> {
    if bytes > MAX_MEMBER_REQUEST_BYTES || input_tokens > budget.send_limit() {
        return Err(member_error(
            "member_context_budget",
            "budget",
            "member context budget exhausted",
        ));
    }
    Ok(())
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
    let Some(mut config) =
        crate::providers::continuation::plain_history_fallback(&model.config, messages, has_tools)
    else {
        return Ok(model);
    };
    if super::turn::responses_supports_explicit_off(&model) {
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

fn member_can_escalate(session: &state::Session, scope: &str) -> bool {
    let Some(mode) = session.member_workspace_mode() else {
        return false;
    };
    match scope {
        "network" => mode.is_workspace_write() && !session.force_manual,
        "host_once" => mode != PermissionMode::ReadOnly && session.can_approve_member(mode),
        _ => false,
    }
}

/// One frozen registry controls the request, help and execution. A read-only
/// member never receives a command tool, even on a host with manual approval.
fn member_tool_definitions_for(
    runtime: &RuntimeService,
    version: tool_description::Version,
    team_send: bool,
    session: Uuid,
    read_only: bool,
) -> Result<Vec<Value>, RpcError> {
    let host = runtime.backend.definitions();
    let is_remote = !runtime.backend.location().is_local();
    let mut names = MEMBER_READ_ONLY_TOOL_NAMES.to_vec();
    if !read_only {
        names.extend(MEMBER_MUTATING_TOOL_NAMES);
        // Remote workspaces without bwrap cannot offer commands (ADR-094).
        if is_remote
            && !host
                .iter()
                .any(|def| def["function"]["name"] == "command.execute")
        {
            names.retain(|name| *name != "command.execute");
        }
    }
    if team_send {
        names.push(super::team_messaging::SEND);
    }
    let mut registry = Vec::with_capacity(names.len());
    for allowed in &names {
        let mut definition = if *allowed == super::team_messaging::SEND {
            Some(super::team_messaging::member_send_definition(
                names.contains(&"command.execute"),
            ))
        } else {
            host.iter()
                .find(|definition| definition["function"]["name"] == *allowed)
                .cloned()
        }
        .ok_or_else(|| match runtime.backend.remote_unavailability() {
            Some(code) => member_error(code, "tool", "remote workspace is unavailable"),
            None => problem("member tool definitions are unavailable"),
        })?;
        if *allowed == "command.execute" {
            // Members share the leader's environment but cannot promote a command.
            if !is_remote
                && let Value::String(text) = &mut definition["function"]["description"]
                && let Some(base) = text.strip_suffix(crate::tools::FOREGROUND_JOB_HINT)
            {
                text.truncate(base.len());
            }
            let coord = runtime.lock();
            let state = coord.sessions.get(&session);
            crate::tools::restrict_command_escalation(&mut definition, |scope| {
                state.is_some_and(|s| member_can_escalate(s, scope))
            });
        }
        registry.push(definition);
    }
    super::sync_visible_help(&mut registry, false);
    Ok(wire_definitions_with_version(registry, version))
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
    version: tool_description::Version,
    instructions: crate::instructions::InstructionLoad,
    settings: RuntimeSettings,
    token: CancellationToken,
    process_epoch: Option<String>,
    started: Instant,
    steps: u64,
    requests: u64,
    tools_used: u64,
    message_wake: bool,
}

/// Only write and command plans depend on the leader's workspace authority.
struct MemberAuthority {
    mode: PermissionMode,
    grant: Option<Vec<state::SessionGrantKey>>,
    approval_epoch: Option<u64>,
}

#[cfg(all(test, target_os = "linux"))]
tokio::task_local! {
    pub(super) static MEMBER_START_GATE: Arc<(tokio::sync::Notify, tokio::sync::Notify)>;
}

impl MemberAuthority {
    fn still_allowed(&self, session: &state::Session) -> bool {
        session.member_workspace_mode() == Some(self.mode)
            && !session.force_manual
            && self
                .approval_epoch
                .is_none_or(|epoch| epoch == session.member_approval_epoch)
            && self
                .grant
                .as_ref()
                .is_none_or(|keys| session.has_grants(keys))
    }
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
    slot_name: &str,
) -> Option<&'static str> {
    match status {
        "intent" | "prepared" => Some("interrupted"),
        "started"
            if MEMBER_READ_ONLY_TOOL_NAMES.contains(&durable_tool_name)
                && MEMBER_READ_ONLY_TOOL_NAMES.contains(&slot_name) =>
        {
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
        Ok(())
    }

    fn compact_oldest_tool_result(messages: &mut [Value]) -> bool {
        // Keep the latest trailing tool-result batch intact even when a
        // tentative trailing user inbox message has been pushed for fitting.
        let mut protected_from = messages.len();
        while protected_from > 0 && messages[protected_from - 1]["role"] == "user" {
            protected_from -= 1;
        }
        while protected_from > 0 && messages[protected_from - 1]["role"] == "tool" {
            protected_from -= 1;
        }
        for message in messages[..protected_from].iter_mut() {
            if message["role"] != "tool" {
                continue;
            }
            let Some(content) = message["content"].as_str() else {
                continue;
            };
            if content.len() <= MEMBER_COMPACTED_TOOL_KEEP_BYTES
                || content.ends_with(MEMBER_COMPACTED_TOOL_MARKER)
            {
                continue;
            }
            let mut end = MEMBER_COMPACTED_TOOL_KEEP_BYTES
                .saturating_sub(MEMBER_COMPACTED_TOOL_MARKER.len())
                .min(content.len());
            while end > 0 && !content.is_char_boundary(end) {
                end -= 1;
            }
            let mut compacted = content[..end].to_owned();
            compacted.push_str(MEMBER_COMPACTED_TOOL_MARKER);
            message["content"] = Value::String(compacted);
            return true;
        }
        false
    }

    fn fitting_request(
        messages: &mut Vec<Value>,
        config: &ProviderConfig,
        definitions: &[Value],
        budget: crate::compaction::ContextBudget,
        wake_keep: Option<usize>,
    ) -> Result<Value, RpcError> {
        loop {
            let request = chat::build_request_for_snapshot(
                config,
                messages,
                definitions,
                true,
                crate::providers::responses::ProjectionOptions {
                    rejections: crate::providers::rejections::RejectionHistory::live(config),
                    ..Default::default()
                },
            )
            .map_err(|error| {
                member_error(
                    error.code(),
                    "protocol",
                    "member tool request configuration is unsupported",
                )
            })?;
            let encoded = encode(&request)?;
            let input_tokens = crate::compaction::estimate_tokens(&encoded);
            let oversized = encoded.len() > MAX_MEMBER_REQUEST_BYTES;
            if oversized || input_tokens > budget.hard_trigger_limit() {
                // Only the first, not-yet-sent wake request may drop old history.
                if wake_keep.is_some_and(|keep| messages.len() > keep) {
                    messages.remove(1);
                    continue;
                }
                if Self::compact_oldest_tool_result(messages) {
                    continue;
                }
            }
            check_member_request_size(encoded.len(), input_tokens, budget)?;
            return Ok(request);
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
        let budget = crate::compaction::ContextBudget::new(
            self.model.capabilities.context_window,
            self.model.config.max_output_tokens,
            self.settings.context_budget_tokens,
        );
        let fit = |messages: &mut Vec<Value>, wake_keep| {
            Self::fitting_request(
                messages,
                &self.model.config,
                &self.definitions,
                budget,
                wake_keep,
            )
        };
        let mut request = fit(&mut self.messages, first_wake.then_some(2))?;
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
            let deferrable = !(first_wake && batch.ids.is_empty());
            let saved_messages = deferrable.then(|| self.messages.clone());
            self.messages
                .push(json!({"role":"user","content":rendered}));
            match fit(&mut self.messages, (!deferrable).then_some(3)) {
                Ok(fitted) => {
                    request = fitted;
                    batch.ids.push(message.id);
                    bytes = next;
                }
                Err(error) if error_parts(&error).1 == "member_context_budget" && deferrable => {
                    // Deferred messages stay pending for a later boundary or wake;
                    // restore pre-probe messages so failed probes never leave
                    // behind unnecessary tool-result compactions.
                    if let Some(previous) = saved_messages {
                        self.messages = previous;
                    } else {
                        self.messages.pop();
                    }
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
        // The durable intent keeps a bounded diagnostic instead of a huge
        // argument blob. Execution still denies the original oversized call
        // before prepare, so this placeholder is evidence, not a rewritten
        // tool invocation.
        let arguments_raw = if slot.raw_arguments.len() > MAX_MEMBER_TOOL_ARGUMENT_BYTES {
            json!({
                "code":"member_tool_arguments_redacted",
                "original_bytes":slot.raw_arguments.len(),
            })
            .to_string()
        } else {
            slot.raw_arguments.clone()
        };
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
        #[cfg(all(test, target_os = "linux"))]
        if let Ok(gate) = MEMBER_START_GATE.try_with(Arc::clone) {
            gate.0.notify_one();
            gate.1.notified().await;
        }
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

    async fn record_interrupted_evidence(
        &self,
        step_index: u32,
        slot: &CallSlot,
        code: &str,
    ) -> Result<Value, RpcError> {
        let normalized = json!({
            "status":"interrupted",
            "effect":"none",
            "result":{"code":code,"not_executed":true},
            "artifacts":[],
        });
        let evidence = normalized.clone();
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
                    &evidence,
                    false,
                    process_epoch.as_deref(),
                )
            })
            .await?;
        self.activity(&call);
        Ok(normalized)
    }

    async fn denied(
        &self,
        step_index: u32,
        slot: &CallSlot,
        code: &'static str,
        format_error: bool,
    ) -> Result<Value, RpcError> {
        self.reject_preparation(step_index, slot, ToolError::new(code, format_error))
            .await
    }

    async fn reject_preparation(
        &self,
        step_index: u32,
        slot: &CallSlot,
        error: ToolError,
    ) -> Result<Value, RpcError> {
        let mut result =
            super::tool_loop::preparation_result(slot, &error, Some(&self.definitions));
        result["not_executed"] = json!(true);
        if error.code == "invalid_team_message_arguments" {
            result["hint"] = json!(if self.offers_evidence() {
                "Send content to the leader. Optional evidence is one evidence_ref string."
            } else {
                "Send only content to the leader."
            });
        } else if error.code == "member_note_unavailable" {
            result["hint"] = json!("Ask the leader to access PA notes.");
        } else if error.code == "member_tool_requires_approval" {
            result["hint"] = json!(
                "Needs operator approval. Report the blocked operation to the leader and continue other work."
            );
        } else if error.code == "approval_denied" {
            result["hint"] = json!(
                "Approval was not granted. The command did not run. Report this to the leader and do not retry."
            );
        }
        self.member_feedback(slot, &mut result);
        let normalized = json!({"status":"failed","effect":"none","result":result,"artifacts":[]});
        self.record_result(
            step_index,
            slot,
            &normalized,
            "none",
            error.format_error,
            true,
        )
        .await?;
        Ok(normalized)
    }

    // A running member keeps its original command schema. Check both the
    // offered scope and current authority before suggesting or requesting it.
    fn offered_escalation(&self, scope: &str) -> bool {
        self.definitions.iter().any(|entry| {
            entry["function"]["name"] == "command_execute"
                && entry["function"]["parameters"]["properties"]["escalate"]["enum"]
                    .as_array()
                    .is_some_and(|scopes| scopes.iter().any(|value| value == scope))
        })
    }

    fn member_feedback(&self, slot: &CallSlot, result: &mut Value) {
        let can_request_host = || {
            self.offered_escalation("host_once")
                && self
                    .runtime
                    .lock()
                    .sessions
                    .get(&self.session)
                    .is_some_and(|s| member_can_escalate(s, "host_once"))
        };
        self.runtime.tool_feedback(slot, result, can_request_host);
        if slot.name != "command.execute" {
            return;
        }
        // The local masked host option is still leader-only.
        if result["preflight"].is_object() {
            result["preflight"]["hint"] = json!(if can_request_host() {
                "No command ran. Check cwd or use file tools. If host access is necessary, request escalate=\"host_once\" with justification."
            } else {
                "Workspace preflight failed. No command ran. Use file tools for ordinary reads or report the blocked scope to the leader."
            });
        }
        if let Some(rows) = result.get_mut("scripts").and_then(Value::as_array_mut) {
            for row in rows {
                if row.get("workspace_root_rejection").is_some() && row.get("hint").is_some() {
                    row["hint"] = json!(if can_request_host() {
                        "Only cwd is mounted, without the root .git. Check prior effects. If necessary, request escalate=\"host_once\" with justification for the remaining operation."
                    } else {
                        "Only the requested cwd is mounted. The project root and its .git are absent. Report the limitation to the leader."
                    });
                }
            }
        }
    }

    async fn instruction_denial(
        &self,
        step_index: u32,
        slot: &CallSlot,
        scopes: &[crate::tools::InstructionScope],
    ) -> Result<Option<Value>, RpcError> {
        if let Some(mut outcome) = super::instructions::write_rejection_for_shown(
            &self.runtime,
            &[],
            &self.instructions.snapshot().shown,
            scopes,
        )
        .await?
        {
            outcome.result["not_executed"] = json!(true);
            if outcome.result["code"] == "project_instructions_required" {
                outcome.result["retryable"] = json!(false);
                outcome.result["retry_after"] = json!("leader_takeover");
                outcome.result["message"] = json!(
                    "The member's fixed prompt lacks the current target rules. Ask the leader to perform this operation directly."
                );
            }
            let normalized = json!({
                "status":"failed",
                "effect":"none",
                "result":outcome.result,
                "artifacts":[],
            });
            self.record_result(step_index, slot, &normalized, "none", false, true)
                .await?;
            return Ok(Some(normalized));
        }
        Ok(None)
    }

    /// The approval references the same prepared command the member will
    /// consume. Only the member waits; the leader may be idle or doing work.
    async fn approve_command(
        &self,
        step_index: u32,
        slot: &CallSlot,
        authority: &mut MemberAuthority,
        plan: Value,
        reason: &'static str,
        scopes: &[crate::tools::InstructionScope],
    ) -> Result<Option<Value>, RpcError> {
        let session = self.session;
        let member_id = self.member_id;
        let mode = authority.mode;
        let call_id = slot.call_id;
        if slot.name != "command.execute"
            || (plan.get("command_escalation").is_some()
                && plan["command_escalation"]["scope"] != "host_once"
                && plan["workspace_network_grant"] != true)
        {
            return self
                .denied(step_index, slot, "member_tool_requires_approval", false)
                .await
                .map(Some);
        }
        let (route, grant) =
            self.runtime
                .resolve_session_grant(session, &plan, ApprovalRoute::Human(reason));
        if let ApprovalRoute::Rule { category, reason } = route {
            authority.grant = grant;
            self.runtime
                .append(
                    session,
                    "audit.note",
                    json!({
                        "action":"member_session_grant", "member_id":member_id,
                        "run_id":self.run_id, "member_step":step_index, "call_id":call_id,
                        "tool":slot.name, "plan_hash":plan["plan_hash"], "grant_scope":"session",
                        "category":category, "reason":reason
                    }),
                )
                .await?;
            return Ok(None);
        }
        let epoch = self
            .runtime
            .lock()
            .sessions
            .get(&session)
            .filter(|s| s.can_approve_member(mode))
            .map(|s| s.member_approval_epoch);
        let Some(epoch) = epoch else {
            return self
                .denied(step_index, slot, "member_tool_requires_approval", false)
                .await
                .map(Some);
        };
        authority.approval_epoch = Some(epoch);
        let id = Uuid::new_v4();
        self.control()?;
        let seconds = self.settings.approval_timeout_seconds;
        let deadline = Instant::now() + Duration::from_secs(seconds);
        let mut request = json!({
            "member_id":member_id, "run_id":self.run_id, "member_step":step_index,
            "generation":self.runtime.generation, "plan":plan, "phase":"human",
            "display_description":super::approval::approval_purpose(slot, self.version),
            "fallback_reason":reason, "risk_reasons":plan["risk_reasons"],
            "deadline_utc":(Utc::now()+chrono::Duration::seconds(seconds as i64)).to_rfc3339()
        });
        if self.version == tool_description::Version::OptionalV2 {
            request[tool_description::VERSION_FIELD] = json!(self.version as u8);
        }
        let record = self
            .runtime
            .db(move |s| {
                request["member_name"] = json!(s.member(session, member_id)?.name);
                s.create_approval(id, session, call_id, request)
            })
            .await?;
        self.runtime
            .append(
                session,
                "approval.requested",
                json!({
                    "approval":record,"approval_id":id,"run_id":self.run_id,
                    "member_id":member_id,"call_id":call_id
                }),
            )
            .await?;
        if let Some(s) = self.runtime.lock().sessions.get_mut(&session)
            && s.member_approval_epoch == epoch
        {
            s.member_approvals.push(state::MemberApproval {
                waiting: Waiting::new(id, self.run_id, deadline),
                token: self.token.clone(),
                mode,
            });
        }
        self.emit_approval_state().await;
        let approved = self
            .runtime
            .wait_approval_decision(session, id, deadline, &self.token)
            .await;
        if let Some(s) = self.runtime.lock().sessions.get_mut(&session) {
            s.member_approvals.retain(|m| m.waiting.id != id);
        }
        if !approved {
            self.runtime
                .expire_approval(session, id, Some(member_id))
                .await?;
        }
        self.emit_approval_state().await;
        self.control()?;
        if approved {
            // The sealed command has not changed, but the instructions
            // included in the member's fixed prompt may now be stale.
            self.instruction_denial(step_index, slot, scopes).await
        } else {
            self.denied(step_index, slot, "approval_denied", false)
                .await
                .map(Some)
        }
    }

    async fn emit_approval_state(&self) {
        if let Ok(state) = self.runtime.state_window(self.session).await {
            self.runtime.emit("session.state", state);
        }
    }

    fn start_fn(
        &self,
        step_index: u32,
        slot: &CallSlot,
        plan_hash: String,
        authority: Option<MemberAuthority>,
    ) -> crate::tools::StartFn {
        let runtime = self.runtime.clone();
        let runs = self.runs.clone();
        let session = self.session;
        let run_id = self.run_id;
        let member_id = self.member_id;
        let call_id = slot.call_id;
        let process_epoch = self.process_epoch.clone();
        Box::new(move || {
            // Revalidate the durable run/dispatch at the actual execution
            // boundary. The started method is idempotent for this second check.
            let mut store = runtime
                .store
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
            // Admission is the last point where a change can stop a prepared
            // operation. Keep the session lock through one-shot permit consumption.
            let consume = || runs.consume_tool_permit(run_id, call_id, &plan_hash);
            let admitted = if let Some(expected) = authority {
                let coord = runtime.lock();
                let allowed = coord
                    .sessions
                    .get(&session)
                    .is_some_and(|s| expected.still_allowed(s));
                consume() && allowed
            } else {
                consume()
            };
            if admitted {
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
            if outcome_effect == "confirmed" {
                // The exact result is too large to persist. A successful
                // mutation must stay unknown rather than be recorded as a
                // contradictory failed/confirmed pair.
                return self.mark_write_unknown(step_index, slot).await;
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
            slot,
            &normalized,
            &outcome_effect,
            format_error,
            false,
        )
        .await?;
        Ok(normalized)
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

    fn offers_evidence(&self) -> bool {
        self.definitions.iter().any(|entry| {
            let tool = &entry["function"];
            tool["name"] == "team_message"
                && tool["parameters"]["properties"].get("evidence").is_some()
        })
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
        if !crate::team::valid_message(&args.content)
            || (args.evidence.is_some() && !self.offers_evidence())
        {
            return self
                .denied(step_index, slot, "invalid_team_message_arguments", true)
                .await;
        }
        let hash = args.plan_hash()?;
        self.record_prepared(step_index, slot, &hash, "allow", "unknown")
            .await?;
        self.control()?;
        self.record_started(step_index, slot).await?;
        if !self
            .runs
            .issue_tool_permit(self.run_id, slot.call_id, hash.clone())
            || self.start_fn(step_index, slot, hash, None)().is_err()
        {
            return self
                .record_small_outcome(
                    step_index,
                    slot,
                    ToolOutcome {
                        status: "interrupted".into(),
                        effect: "none".into(),
                        result: json!({"code":"admission_revoked"}),
                        artifacts: Vec::new(),
                    },
                )
                .await;
        }
        let (session, run, member, operation) =
            (self.session, self.run_id, self.member_id, slot.call_id);
        let token = self.token.clone();
        let runs = self.runs.clone();
        let deadline = Instant::now() + super::tool_loop::TOOL_PREPARE_TIMEOUT;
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
                        args.evidence.as_deref(),
                    )
                })
            })
            .await;
        let outcome = match result {
            Ok(sent) => {
                if let Some(call) = &sent.committed_call {
                    self.activity(call);
                }
                self.runtime
                    .member_message_committed(session, &sent.message, sent.inserted);
                if sent.inserted
                    && let Err(error) = self.runtime.notify_team_message(session).await
                {
                    log::warn!("member message committed but leader notify failed: {error}");
                }
                return Ok(crate::team::member_message_result(sent.message.id));
            }
            Err(error) if error.code == STORAGE_ERROR => {
                return self.mark_write_unknown(step_index, slot).await;
            }
            Err(error) => ToolOutcome {
                status: "failed".into(),
                effect: "none".into(),
                result: match error.message.as_str() {
                    "invalid_team_evidence" => json!({
                        "code":"invalid_team_evidence","format_error":true,
                        "hint":"Copy one command_execute evidence_ref from this run or omit evidence."
                    }),
                    "team_evidence_too_large" => json!({
                        "code":"team_evidence_too_large","format_error":true,
                        "hint":"Shorten content or omit evidence."
                    }),
                    _ => json!({"code":"team_message_rejected"}),
                },
                artifacts: Vec::new(),
            },
        };
        self.record_small_outcome(step_index, slot, outcome).await
    }

    async fn execute_slot(
        &self,
        step_index: u32,
        slot: &CallSlot,
        replan: &mut bool,
    ) -> Result<Value, RpcError> {
        self.control()?;
        let Some(definition) = self.definitions.iter().find(|entry| {
            entry["function"]["name"]
                .as_str()
                .is_some_and(|wire| core_tool_name(wire) == slot.name)
        }) else {
            return self
                .denied(step_index, slot, "member_tool_unsupported", true)
                .await;
        };
        if slot.raw_arguments.len() > MAX_MEMBER_TOOL_ARGUMENT_BYTES {
            return self
                .denied(step_index, slot, "member_tool_arguments_too_large", false)
                .await;
        }
        let (business, description) = tool_description::split(&slot.raw_arguments);
        let mut arguments = match serde_json::from_str::<Value>(&business) {
            Ok(arguments) => arguments,
            Err(_) => {
                return self
                    .denied(step_index, slot, "invalid_arguments_json", true)
                    .await;
            }
        };
        if description.is_none() && tool_description::required_for(definition, &slot.name) {
            return self
                .denied(step_index, slot, "invalid_tool_description", true)
                .await;
        }
        // Virtual note paths belong to the leader. Never dispatch them as
        // ordinary files in either a local checkout or an SSH workspace.
        if crate::tools::NoteFile::for_tool(&slot.name, &arguments).is_some() {
            return self
                .denied(step_index, slot, "member_note_unavailable", false)
                .await;
        }
        if matches!(slot.name.as_str(), "file.edit" | "file.write") {
            // Results from sibling calls in this batch have not reached the model.
            let end = self
                .messages
                .iter()
                .rposition(|m| m["role"] == "assistant")
                .unwrap_or(0);
            let versions = super::tool_loop::visible_versions(&self.messages[..end], self.session);
            super::tool_loop::supply_file_defaults(&slot.name, &mut arguments, &versions.files);
        }
        if encode(&arguments)?.len() > MAX_MEMBER_TOOL_ARGUMENT_BYTES {
            return self
                .denied(step_index, slot, "member_tool_arguments_too_large", false)
                .await;
        }
        if slot.name == super::team_messaging::SEND {
            return self.execute_message(step_index, slot, arguments).await;
        }
        let mutating = MEMBER_MUTATING_TOOL_NAMES.contains(&slot.name.as_str());
        let (authority, force_manual, escalation_allowed) = {
            let c = self.runtime.lock();
            let state = c.sessions.get(&self.session);
            let escalation_allowed = slot.name != "command.execute"
                || arguments["escalate"].is_null()
                || arguments["escalate"].as_str().is_some_and(|scope| {
                    self.offered_escalation(scope)
                        && state.is_some_and(|s| member_can_escalate(s, scope))
                });
            (
                state.and_then(state::Session::member_workspace_mode),
                state.is_some_and(|s| s.force_manual),
                escalation_allowed,
            )
        };
        let mode = authority.unwrap_or(PermissionMode::ReadOnly);
        if !escalation_allowed {
            return self
                .denied(step_index, slot, "member_tool_requires_approval", false)
                .await;
        }
        let mut member_authority = MemberAuthority {
            mode,
            grant: None,
            approval_epoch: None,
        };
        let (arguments, help) = if slot.name == "help" {
            // Members can query exactly the wire names in their own request.
            // Runtime tools such as team_message are not ToolHost entries.
            let mapping = RuntimeService::tool_name_mapping(&self.definitions);
            if arguments["names"].as_array().is_some_and(|names| {
                names
                    .iter()
                    .any(|name| name.as_str().is_none_or(|n| mapping.get(n).is_none()))
            }) {
                return self
                    .denied(step_index, slot, "member_tool_unsupported", true)
                    .await;
            }
            let selected = match super::plan_tools::select_frozen_help(
                self.definitions.clone(),
                &mapping,
                &arguments,
                &self.runtime.backend.definitions(),
            ) {
                Ok(help) => help,
                Err(code) => return self.denied(step_index, slot, code, true).await,
            };
            // Retain normal help admission for runtime-owned lookups too.
            (
                selected.host_args.unwrap_or_else(|| json!({})),
                Some(selected.outcome),
            )
        } else {
            (arguments, None)
        };
        if !self.runtime.backend.location().is_local() && slot.name != "help" {
            let prepared = match self
                .runtime
                .backend
                .prepare_remote_tool(slot.call_id, &slot.name, arguments, mode, Some(&self.token))
                .await
            {
                Ok(plan) => plan,
                Err(error) => return self.reject_preparation(step_index, slot, error).await,
            };
            if mutating
                && let Some(denied) = self
                    .instruction_denial(step_index, slot, &prepared.instruction_scopes)
                    .await?
            {
                return Ok(denied);
            }
            let risk = match prepared.risk {
                Risk::Allow => "allow",
                Risk::Ask => "ask",
                Risk::Manual => "manual",
            };
            let effect = if mutating { "unknown" } else { "read" };
            let plan_hash = prepared.digest.clone();
            self.record_prepared(step_index, slot, &plan_hash, risk, effect)
                .await?;
            let policy =
                super::tool_loop::WorkspacePolicy::remote(&prepared, mode, authority.is_some());
            let route = policy.route(force_manual && mutating, || {
                self.runtime.eligible_review(self.session)
            });
            if let ApprovalRoute::Human(reason) = route {
                let plan = self.runtime.remote_approval_plan(slot, &prepared, policy);
                if let Some(denied) = self
                    .approve_command(
                        step_index,
                        slot,
                        &mut member_authority,
                        plan,
                        reason,
                        &prepared.instruction_scopes,
                    )
                    .await?
                {
                    return Ok(denied);
                }
            }
            self.control()?;
            let queued = Instant::now();
            self.record_started(step_index, slot).await?;
            if !self
                .runs
                .issue_tool_permit(self.run_id, slot.call_id, plan_hash.clone())
            {
                let normalized = json!({"status":"interrupted","effect":"none","result":{"code":"admission_revoked","not_executed":true},"artifacts":[]});
                self.record_result(step_index, slot, &normalized, "none", false, false)
                    .await?;
                return Ok(normalized);
            }
            let start = self.start_fn(
                step_index,
                slot,
                plan_hash,
                mutating.then_some(member_authority),
            );
            let not_after = Instant::now() + super::tool_loop::TOOL_EXECUTION_TIMEOUT;
            let started = Instant::now();
            let mut prepared = prepared;
            prepared.bind_scratch(self.member_id);
            let outcome = match self.runtime.backend.execute_remote_tool(
                prepared,
                self.token.clone(),
                start,
                not_after,
            ) {
                Some(fut) => fut.await,
                None => ToolOutcome {
                    status: "failed".into(),
                    effect: "none".into(),
                    result: json!({"code":"remote_workspace_not_ready","format_error":false}),
                    artifacts: Vec::new(),
                },
            };
            let timing = super::tool_loop::ToolTiming::finish(queued, started);
            let persisting = Instant::now();
            let result = self
                .settle_member_outcome(step_index, slot, outcome, Vec::new(), replan)
                .await?;
            timing.log(slot.call_id, persisting);
            return Ok(result);
        }
        let tools = self.runtime.tools.clone();
        let call_id = slot.call_id;
        let name = slot.name.clone();
        let prepared = if matches!(name.as_str(), "command.execute" | "job.start") {
            let deadline = Instant::now() + super::tool_loop::TOOL_PREPARE_TIMEOUT;
            super::tool_loop::prepare_command_on_worker(&self.token, deadline, move |cancel| {
                tools.prepare_with_mode(call_id, &name, arguments, mode, &cancel, deadline)
            })
            .await
        } else {
            tokio::task::spawn_blocking(move || tools.prepare(call_id, &name, arguments)).await
        }
        .map_err(|_| problem("member tool prepare worker failed"))?;
        let prepared = match prepared {
            Ok(prepared) => prepared,
            Err(error) => {
                return self.reject_preparation(step_index, slot, error).await;
            }
        };
        if prepared.name != slot.name {
            return self
                .denied(step_index, slot, "member_tool_unsupported", true)
                .await;
        }
        if mutating
            && let Some(denied) = self
                .instruction_denial(step_index, slot, &prepared.instruction_scopes)
                .await?
        {
            return Ok(denied);
        }
        let risk = match prepared.risk {
            Risk::Allow => "allow",
            Risk::Ask => "ask",
            Risk::Manual => "manual",
        };
        let effect = if slot.name == "help" {
            "none"
        } else if mutating {
            // A started mutation remains unknown until a completed result
            // proves its effect. Read-only calls keep their existing evidence.
            "unknown"
        } else {
            "read"
        };
        let plan_hash = prepared.digest.clone();
        self.record_prepared(step_index, slot, &plan_hash, risk, effect)
            .await?;
        let policy = super::tool_loop::WorkspacePolicy::local(&prepared, mode, authority.is_some());
        let route = policy.route(force_manual && mutating, || {
            self.runtime.eligible_review(self.session)
        });
        if let ApprovalRoute::Human(reason) = route {
            let plan =
                super::tool_loop::local_approval_plan(slot, &self.runtime.tools, &prepared, policy);
            if let Some(denied) = self
                .approve_command(
                    step_index,
                    slot,
                    &mut member_authority,
                    plan,
                    reason,
                    &prepared.instruction_scopes,
                )
                .await?
            {
                return Ok(denied);
            }
        }
        self.control()?;
        let queued = Instant::now();
        self.record_started(step_index, slot).await?;
        if !self
            .runs
            .issue_tool_permit(self.run_id, slot.call_id, plan_hash.clone())
        {
            let normalized = json!({"status":"interrupted","effect":"none","result":{"code":"admission_revoked","not_executed":true},"artifacts":[]});
            self.record_result(step_index, slot, &normalized, "none", false, false)
                .await?;
            return Ok(normalized);
        }

        let start = self.start_fn(
            step_index,
            slot,
            plan_hash,
            mutating.then_some(member_authority),
        );
        let not_after = Instant::now() + super::tool_loop::TOOL_EXECUTION_TIMEOUT;
        let started = Instant::now();
        let outcome = if let Some(help) = help {
            match start() {
                Ok(()) => help,
                Err(error) => ToolOutcome {
                    status: "failed".into(),
                    effect: "none".into(),
                    result: json!({"code":error.code,"format_error":error.format_error,"not_executed":true}),
                    artifacts: Vec::new(),
                },
            }
        } else {
            let mut prepared = prepared;
            self.runtime
                .bind_local_scratch(self.session, self.member_id, &mut prepared);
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
        let timing = super::tool_loop::ToolTiming::finish(queued, started);
        let persisting = Instant::now();
        let mut outcome = outcome;
        let mut artifacts = Vec::new();
        for artifact in std::mem::take(&mut outcome.artifacts) {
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
        let result = self
            .settle_member_outcome(step_index, slot, outcome, artifacts, replan)
            .await?;
        timing.log(slot.call_id, persisting);
        Ok(result)
    }

    async fn settle_member_outcome(
        &self,
        step_index: u32,
        slot: &CallSlot,
        outcome: ToolOutcome,
        artifacts: Vec<Value>,
        replan: &mut bool,
    ) -> Result<Value, RpcError> {
        let format_error = outcome.result["format_error"] == true;
        let mut normalized = json!({
            "status":outcome.status,
            "effect":outcome.effect,
            "artifacts":artifacts,
        });
        normalized["result"] = outcome.result;
        if outcome.effect == "none" && normalized["result"]["code"] == "admission_revoked" {
            normalized["result"]["not_executed"] = json!(true);
        }
        self.member_feedback(slot, &mut normalized["result"]);
        let annotate = |result: &mut Value| {
            crate::tools::annotate_command_result(
                &slot.name,
                &outcome.status,
                &outcome.effect,
                result,
            )
        };
        *replan = annotate(&mut normalized["result"]);
        if outcome.effect == "unknown" && !*replan {
            return self.mark_write_unknown(step_index, slot).await;
        }
        let mut oversized = encode(&normalized)?.len() > MAX_MEMBER_TOOL_RESULT_BYTES;
        if oversized && slot.name == "command.execute" {
            crate::tools::trim_command_output(&mut normalized["result"]);
            annotate(&mut normalized["result"]);
            oversized = encode(&normalized)?.len() > MAX_MEMBER_TOOL_RESULT_BYTES;
        }
        if oversized {
            if matches!(outcome.effect.as_str(), "confirmed" | "unknown") {
                return self.mark_write_unknown(step_index, slot).await;
            }
            normalized = json!({
                "status":"failed",
                "effect":outcome.effect,
                "result":{"code":"member_tool_result_too_large"},
                "artifacts":[],
            });
        }
        self.record_result(
            step_index,
            slot,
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
                if self.record_intent(step_index, slot).await.is_ok() {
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
                    self.record_interrupted_evidence(step_index, slot, "member_tool_interrupted")
                        .await?;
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

    async fn execute_batch(
        &mut self,
        step_index: u32,
        batch: &[CallSlot],
        skip: bool,
    ) -> Result<bool, RpcError> {
        // Intent order defines the durable member transcript. Each call still
        // checks its own admission and consumes its own one-shot permit.
        if !skip {
            for slot in batch {
                self.control()?;
                self.record_intent(step_index, slot).await?;
                self.tools_used = self.tools_used.saturating_add(1);
            }
        }
        // Drain all started reads even if a sibling fails. join_all keeps
        // provider order while allowing independent results to finish early.
        let engine = &*self;
        let outcomes = futures_util::future::join_all(batch.iter().map(|slot| async move {
            let mut replan = skip;
            let outcome = if skip {
                engine
                    .record_interrupted_evidence(step_index, slot, "previous_command_uncertain")
                    .await
            } else {
                engine.execute_slot(step_index, slot, &mut replan).await
            };
            (outcome, replan)
        }))
        .await;
        let mut replan = false;
        for (slot, (outcome, uncertain)) in batch.iter().zip(outcomes) {
            replan |= uncertain;
            let outcome = outcome?;
            let evidence_ref = (slot.name == "command.execute"
                && crate::team::evidence::eligible(&outcome)
                && self.offers_evidence())
            .then(|| crate::team::evidence::reference(slot.call_id));
            let content = match crate::tool_receipts::model_content_with_evidence(
                &slot.name,
                &outcome,
                evidence_ref,
            ) {
                Some(text) => text,
                None => serde_json::to_string(&outcome)
                    .map_err(|_| problem("member tool result encoding failed"))?,
            };
            self.messages.push(json!({
                "role":"tool",
                "tool_call_id":slot.provider_tool_id,
                "content":content,
            }));
        }
        Ok(replan)
    }

    async fn run(&mut self) -> Result<MemberToolRunSuccess, RpcError> {
        let mut step_index = 0u32;
        let mut empty_replies = 0u32;
        loop {
            self.control()?;
            let (request, inbox) = self.request_with_deliveries().await?;
            let attempts = self.settings.model_retry_limit.saturating_add(1);
            let mut protocol_retry_used = false;
            let mut attempt = 0u32;
            let completion = loop {
                self.control()?;
                // Wait for send eligibility and a member concurrency slot BEFORE
                // admitting budget or preparing a durable step row so queued
                // cancellations never leave unsettled `team_member_steps` rows.
                let permit = match self
                    .runtime
                    .acquire_member_send_permit(self.session, &self.token)
                    .await
                {
                    Ok(permit) => permit,
                    Err(cancelled) => {
                        return Err(if cancelled {
                            member_error("member_stopped", "cancelled", "member run was stopped")
                        } else {
                            problem("session stopped before member send")
                        });
                    }
                };
                if self.control().is_err() {
                    drop(permit);
                    return Err(if self.token.is_cancelled() {
                        member_error("member_stopped", "cancelled", "member run was stopped")
                    } else {
                        problem("session stopped before member send")
                    });
                }
                step_index = step_index.checked_add(1).ok_or_else(|| {
                    member_error("member_step_overflow", "internal", "member step overflow")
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
                // The first attempt owns the durable delivery receipts. Retry
                // attempts reuse the exact frozen request, so the delivered
                // messages remain attached to the first attempt's evidence.
                let attempt_inbox = if attempt == 0 {
                    inbox.clone()
                } else {
                    InboxBatch {
                        ids: Vec::new(),
                        injected_at: inbox.injected_at.clone(),
                    }
                };
                if let Err(error) = self
                    .prepare_step(step_index, &request, attempt_inbox.clone())
                    .await
                {
                    drop(permit);
                    self.settle_unsent_step(request_id, attempt_inbox).await?;
                    return Err(error);
                }
                self.steps = self.steps.saturating_add(1);
                self.requests = self.requests.saturating_add(1);
                let admission = || {
                    if self.control().is_err() || !self.runtime.member_send_allowed(self.session) {
                        return Err(chat::ProviderError::admission_refused());
                    }
                    Ok(())
                };
                let outcome = self
                    .model
                    .client
                    .complete_for(
                        chat::CompletionMode::Conversation,
                        Some(self.member_id),
                        request.clone(),
                        self.token.clone(),
                        None,
                        Some(&admission),
                    )
                    .await;
                drop(permit);
                match outcome {
                    Ok(completion) => {
                        self.runtime
                            .settle_budget(
                                self.session,
                                request_id,
                                "completed",
                                completion.usage.clone(),
                            )
                            .await?;
                        break completion;
                    }
                    Err(error) => {
                        if error.code() == "model_admission_refused" {
                            self.settle_unsent_step(request_id, attempt_inbox).await?;
                        } else {
                            let usage = error
                                .partial()
                                .and_then(|value| value.get("usage"))
                                .filter(|value| value.is_object())
                                .cloned();
                            self.runtime
                                .settle_budget(self.session, request_id, "failed", usage)
                                .await?;
                        }
                        let delay = super::retry::provider_retry_delay(
                            &error,
                            attempt,
                            attempts,
                            &mut protocol_retry_used,
                            &mut empty_replies,
                            self.settings.empty_reply_limit,
                        );
                        let error = provider_error(error);
                        self.record_step(step_index, None, Some(&error)).await?;
                        let Some(delay) = delay else {
                            return Err(error);
                        };
                        if super::retry::wait_retry_backoff(&self.token, delay)
                            .await
                            .is_err()
                        {
                            return Err(member_error(
                                "member_stopped",
                                "cancelled",
                                "member run was stopped",
                            ));
                        }
                        attempt = attempt.saturating_add(1);
                    }
                }
            };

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
                let content = completion.message["content"].as_str();
                let is_empty = content.is_none_or(|text| text.trim().is_empty());
                let is_oversized =
                    content.is_some_and(|text| text.len() > crate::team::MAX_MEMBER_OUTPUT_BYTES);
                if is_empty {
                    empty_replies = empty_replies.saturating_add(1);
                    if empty_replies < self.settings.empty_reply_limit {
                        self.record_step(step_index, Some(&completion), None)
                            .await?;
                        if super::retry::wait_retry_backoff(
                            &self.token,
                            super::retry::empty_reply_delay(empty_replies, None),
                        )
                        .await
                        .is_err()
                        {
                            return Err(member_error(
                                "member_stopped",
                                "cancelled",
                                "member run was stopped",
                            ));
                        }
                        continue;
                    }
                }
                if is_empty || is_oversized {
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
            empty_replies = 0;
            self.record_step(step_index, Some(&completion), None)
                .await?;
            self.messages.push(completion.message.clone());
            let mut replan = false;
            let mut pending = slots.as_slice();
            while !pending.is_empty() {
                let count = if replan {
                    1
                } else {
                    super::tool_loop::read_batch_len(pending)
                };
                let (batch, remaining) = pending.split_at(count);
                match self.execute_batch(step_index, batch, replan).await {
                    Ok(uncertain) => replan = uncertain,
                    Err(error) => {
                        self.settle_unfinished(step_index, pending).await?;
                        return Err(error);
                    }
                }
                pending = remaining;
            }
        }
    }
}

impl RuntimeService {
    pub fn member_tool_model(&self, selection: &ModelSelection) -> Result<ActiveModel, RpcError> {
        self.member_tool_model_with_thinking(selection, None)
    }

    pub fn member_tool_model_with_thinking(
        &self,
        selection: &ModelSelection,
        thinking_level: Option<&str>,
    ) -> Result<ActiveModel, RpcError> {
        self.resolve_member_model(selection, thinking_level, true)
    }

    pub(crate) fn resolve_member_model(
        &self,
        selection: &ModelSelection,
        thinking_level: Option<&str>,
        tools: bool,
    ) -> Result<ActiveModel, RpcError> {
        let model = self
            .registry()
            .resolve_with_thinking(selection, thinking_level)?;
        if tools && !model.capabilities.tools {
            return Err(member_error(
                "member_tools_unsupported",
                "protocol",
                "the selected member model does not support tools",
            ));
        }
        Ok(model)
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
        member: &TeamMember,
        model: ActiveModel,
        settings: RuntimeSettings,
        messages: Vec<Value>,
        instructions: crate::instructions::InstructionLoad,
        token: CancellationToken,
        process_epoch: Option<String>,
    ) -> Result<MemberToolRunSuccess, MemberToolRunFailure> {
        self.member_loop(
            runs,
            session,
            run_id,
            member,
            model,
            settings,
            messages,
            instructions,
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
        member: &TeamMember,
        model: ActiveModel,
        settings: RuntimeSettings,
        messages: Vec<Value>,
        instructions: crate::instructions::InstructionLoad,
        token: CancellationToken,
        process_epoch: Option<String>,
        message_wake: bool,
    ) -> Result<MemberToolRunSuccess, MemberToolRunFailure> {
        let started = Instant::now();
        // Select once, before the first member step. Every subsequent request,
        // validation and help response uses the immutable engine definitions.
        let (definitions, version) = match async {
            settings.validate()?;
            let version = self.tool_description_version(session).await?;
            if model.capabilities.tools {
                if let Some(open) = self.backend.pending_open() {
                    tokio::select! {
                        biased;
                        _ = token.cancelled() => return Err(member_error(
                            "member_stopped", "cancelled", "member run was stopped"
                        )),
                        _ = open => {}
                    }
                }
                let can_send = self.db(move |store| store.team_mode(session)).await?;
                member_tool_definitions_for(self, version, can_send, session, member.read_only)
                    .map(|defs| (defs, version))
            } else {
                Ok((Vec::new(), version))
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
            member_id: member.id,
            model,
            messages,
            definitions,
            version,
            instructions,
            settings,
            token,
            process_epoch,
            started,
            steps: 0,
            requests: 0,
            tools_used: 0,
            message_wake,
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
    fn evidence_ref_survives_compacting_a_large_command_receipt() {
        let call = Uuid::new_v4();
        let evidence = crate::team::evidence::reference(call);
        let artifact =
            json!({"asset":{"sha256":"a".repeat(64),"bytes":8192},"media_type":"text/plain"});
        let original = json!({"status":"completed","effect":"confirmed","artifacts":vec![artifact;32],
            "result":{"business_success":false,"scripts":[{"ordinal":0,"exit_code":7,"stderr":"failed","reaped":true}]}});
        let plain = crate::tool_receipts::model_content("command.execute", &original).unwrap();
        assert!(plain.len() > MEMBER_COMPACTED_TOOL_KEEP_BYTES);
        let shown = crate::tool_receipts::model_content_with_evidence(
            "command.execute",
            &original,
            Some(evidence.clone()),
        )
        .unwrap();
        let mut parsed: Value = serde_json::from_str(&shown).unwrap();
        assert_eq!(
            parsed.as_object_mut().unwrap().remove("evidence_ref"),
            Some(json!(evidence))
        );
        assert_eq!(parsed, serde_json::from_str::<Value>(&plain).unwrap());
        assert!(original.get("evidence_ref").is_none());
        let mut history = vec![
            json!({"role":"tool","content":shown}),
            json!({"role":"assistant","content":"later step"}),
        ];
        assert!(Engine::compact_oldest_tool_result(&mut history));
        let compacted = history[0]["content"].as_str().unwrap();
        assert!(compacted.contains(&evidence));
        assert!(compacted.ends_with(MEMBER_COMPACTED_TOOL_MARKER));
    }

    #[test]
    fn member_shortens_inline_ssh_output_without_losing_process_evidence() {
        let mut result = json!({
            "output_complete":true,
            "scripts":[{
                "stdout":format!("head{}tail","中".repeat(400_000)),
                "stderr":"build failed","exit_code":7,"reaped":true,
                "stdout_truncated":false,"stderr_truncated":false
            }]
        });
        crate::tools::trim_command_output(&mut result);
        let row = &result["scripts"][0];
        let output = row["stdout"].as_str().unwrap();
        assert!(output.starts_with("head") && output.ends_with("tail"));
        assert!(output.len() <= MEMBER_COMPACTED_TOOL_KEEP_BYTES);
        assert_eq!(row["stdout_truncated"], true);
        assert_eq!(row["stderr"], "build failed");
        assert_eq!(row["exit_code"], 7);
        assert_eq!(row["reaped"], true);
        assert_eq!(result["output_complete"], false);
    }

    #[test]
    fn member_keeps_only_unobserved_format_feedback_without_changing_history() {
        let config = ProviderConfig {
            profile: chat::Profile::OpenAi,
            ..Default::default()
        };
        let mut history = vec![json!({"role":"user","content":"inspect"})];
        for id in ["first", "same", "current"] {
            history.push(json!({"role":"assistant","tool_calls":[
                {"id":id,"type":"function","function":{"name":"execute","arguments":r#"{"scripts":["-lc"]}"#}}
            ]}));
            history.push(json!({"role":"tool","tool_call_id":id,
                "content":json!({"effect":"none","status":"failed","result":{"format_error":true,"code":"member_tool_unsupported"}}).to_string()}));
        }
        let original = history.clone();
        let budget = crate::compaction::ContextBudget::new(100_000, 128, None);
        let request = Engine::fitting_request(&mut history, &config, &[], budget, None).unwrap();
        assert_eq!(history, original);
        assert_eq!(request["messages"].as_array().unwrap().len(), 3);
        assert_eq!(request["messages"][2]["tool_call_id"], "current");
    }

    #[test]
    fn member_trims_at_pressure_but_can_send_protected_results_above_it() {
        let config = ProviderConfig {
            profile: chat::Profile::OpenAi,
            max_output_tokens: 128,
            ..Default::default()
        };
        let budget = crate::compaction::ContextBudget::new(18_000, 128, None);
        let call = |id: &str| {
            json!({"role":"assistant","tool_calls":[
                {"id":id,"type":"function","function":{"name":"file_read","arguments":"{}"}}
            ]})
        };
        let mut messages = vec![
            json!({"role":"user","content":"read both"}),
            call("old"),
            json!({"role":"tool","tool_call_id":"old","content":"a".repeat(5_400)}),
            call("latest"),
            json!({"role":"tool","tool_call_id":"latest","content":"b".repeat(51_000)}),
            json!({"role":"user","content":"inbox update"}),
        ];
        let raw = chat::build_request_with_fallback(&config, &messages, &[], true).unwrap();
        let tokens =
            |request: &Value| crate::compaction::estimate_tokens(&encode(request).unwrap());
        assert!(tokens(&raw) <= budget.send_limit());
        let fitted = Engine::fitting_request(&mut messages, &config, &[], budget, None).unwrap();
        assert!(tokens(&fitted) > budget.hard_trigger_limit());
        assert!(
            fitted["messages"][2]["content"]
                .as_str()
                .unwrap()
                .ends_with(MEMBER_COMPACTED_TOOL_MARKER)
        );
        assert_eq!(fitted["messages"][4], raw["messages"][4]);
        messages[5]["content"] = json!("c".repeat(12_000));
        let error = Engine::fitting_request(&mut messages, &config, &[], budget, None).unwrap_err();
        assert_eq!(error_parts(&error).1, "member_context_budget");
    }

    #[test]
    fn unfinished_tool_target_distinguishes_read_only_from_effectful() {
        for name in MEMBER_READ_ONLY_TOOL_NAMES {
            assert_eq!(
                unfinished_target("started", name, name),
                Some("interrupted"),
                "{name}"
            );
        }
        assert_eq!(
            unfinished_target("started", "team.message", "team.message"),
            Some("unknown")
        );
        assert_eq!(
            unfinished_target("started", "file.read", "team.message"),
            Some("unknown")
        );
        assert_eq!(
            unfinished_target("started", "team.message", "file.read"),
            Some("unknown")
        );
        assert_eq!(
            unfinished_target("intent", "team.message", "team.message"),
            Some("interrupted")
        );
        assert_eq!(
            unfinished_target("prepared", "file.read", "file.read"),
            Some("interrupted")
        );
        assert_eq!(
            unfinished_target("completed", "file.read", "file.read"),
            None
        );
    }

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
        assert!(ds_config.deepseek_projection().unwrap().thinking_enabled());
        let ds_client = Arc::new(ChatClient::new(ds_config.clone(), "test-key".into()).unwrap());
        let ds_registry = ProviderRegistry::from_legacy(Some(ds_config), Some(ds_client));
        let ds_model = ds_registry
            .resolve(&ModelSelection {
                provider_id: "legacy".into(),
                model_id: "default".into(),
            })
            .unwrap();
        let mut with_reasoning = history.clone();
        with_reasoning[2]["reasoning_content"] = json!("");
        for (messages, tools) in [
            (&history[..2], true),
            (&history[..], false),
            (&with_reasoning[..], true),
        ] {
            let unchanged =
                member_history_compatible_model(ds_model.clone(), messages, tools).unwrap();
            assert!(Arc::ptr_eq(&ds_model.client, &unchanged.client));
        }
        let adapted_ds = member_history_compatible_model(ds_model, &history, true).unwrap();
        assert_eq!(adapted_ds.config.thinking, Some(false));
        assert!(
            !adapted_ds
                .config
                .deepseek_projection()
                .unwrap()
                .thinking_enabled()
        );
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
