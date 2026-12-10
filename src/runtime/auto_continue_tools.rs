//! Model-initiated automatic multi-round continuation with human pause/resume/off controls.
use super::plan_tools::plan_hash;
use super::state::{AutoContinueState, AutoContinueStatus};
use super::*;
use crate::wire::CONFLICT;

pub(super) const TOOL_NAME: &str = "auto.continue";
pub(crate) const WIRE_NAME: &str = "auto_continue";
pub(crate) const DEFAULT_ROUNDS: u32 = 32;
pub(crate) const MAX_ROUNDS: u32 = 256;
pub(crate) const NO_PROGRESS_LIMIT: u32 = 3;
const MAX_REASON_BYTES: usize = 512;

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ControlAction {
    Pause,
    Resume,
    Off,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ToolArgs {
    action: String,
    #[serde(default)]
    max_rounds: Option<u32>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    reason: Option<String>,
}

pub(super) fn definition() -> Value {
    json!({
        "type": "function",
        "function": {
            "name": TOOL_NAME,
            "description": "Start or stop automatic multi-round continuation for long tasks that need iterative execution and verification. Call with action=\"start\" (default max_rounds=32, max 256) when you judge the task needs autonomous continuation across rounds; call with action=\"stop\" and status=\"completed\" or \"blocked\" once verified complete or genuinely stuck. Keep durable goals, constraints, and key paths in @blackboard.md (if enabled) or workspace docs.",
            "parameters": {
                "type": "object",
                "additionalProperties": false,
                "required": ["action"],
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["start", "stop"]
                    },
                    "max_rounds": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": MAX_ROUNDS
                    },
                    "status": {
                        "type": "string",
                        "enum": ["completed", "blocked"]
                    },
                    "reason": {
                        "type": "string",
                        "maxLength": MAX_REASON_BYTES
                    }
                }
            }
        }
    })
}

pub(super) fn continuation_prompt(round: u32, max_rounds: u32, blackboard_enabled: bool) -> String {
    let mut text = format!(
        "Auto-continue round {round}/{max_rounds}. Continue advancing and verifying the task. If verified complete or genuinely blocked, call {WIRE_NAME} with action=\"stop\"."
    );
    if blackboard_enabled {
        text.push_str(" Check @blackboard.md if you need pinned goals, constraints, or paths.");
    }
    text
}

fn validate_reason(reason: Option<String>) -> Result<Option<String>, &'static str> {
    let Some(raw) = reason else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.len() > MAX_REASON_BYTES
        || trimmed
            .chars()
            .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
    {
        return Err("invalid_auto_continue_reason");
    }
    Ok(Some(trimmed.to_owned()))
}

pub(super) async fn call(
    runtime: &Arc<RuntimeService>,
    session: Uuid,
    run: Uuid,
    step: &Step,
    slot: &CallSlot,
    args: Value,
) -> Result<(), RpcError> {
    let unavailable = {
        let c = runtime.lock();
        !step.model.capabilities.tools
            || c.sessions
                .get(&session)
                .is_some_and(|s| s.team_read_only || s.noninteractive)
    };
    if unavailable {
        return runtime
            .policy_rejection(session, slot, "auto_continue_unavailable")
            .await;
    }
    let parsed: ToolArgs = match serde_json::from_value(args.clone()) {
        Ok(parsed) => parsed,
        Err(_) => {
            return runtime
                .tool_rejection(session, slot, "invalid_auto_continue_arguments", true)
                .await;
        }
    };
    if !matches!(parsed.action.as_str(), "start" | "stop") {
        return runtime
            .tool_rejection(session, slot, "invalid_auto_continue_action", true)
            .await;
    }
    if let Some(cap) = parsed.max_rounds
        && !(1..=MAX_ROUNDS).contains(&cap)
    {
        return runtime
            .tool_rejection(session, slot, "invalid_auto_continue_max_rounds", true)
            .await;
    }
    if let Some(status) = parsed.status.as_deref()
        && !matches!(status, "completed" | "blocked")
    {
        return runtime
            .tool_rejection(session, slot, "invalid_auto_continue_status", true)
            .await;
    }
    let reason = match validate_reason(parsed.reason) {
        Ok(reason) => reason,
        Err(code) => return runtime.tool_rejection(session, slot, code, true).await,
    };

    let call_id = slot.call_id;
    let summary = match parsed.action.as_str() {
        "start" => format!(
            "Enable automatic continuation (up to {} rounds)",
            parsed.max_rounds.unwrap_or(DEFAULT_ROUNDS)
        ),
        _ => "Stop automatic continuation".into(),
    };
    let hash = plan_hash(&slot.name, &args);
    runtime
        .append(
            session,
            "tool.intent",
            json!({
                "run_id": run,
                "step_id": step.id,
                "call_id": call_id,
                "plan_hash": hash,
                "plan": {
                    "call_id": call_id,
                    "name": slot.name,
                    "arguments": args,
                    "risk": "allow",
                    "risk_reasons": ["session-local auto-continue control"],
                    "summary": summary,
                    "plan_hash": hash,
                },
            }),
        )
        .await?;
    runtime.wait_control(session, run, step.id).await?;
    runtime
        .append(
            session,
            "tool.started",
            json!({
                "run_id": run,
                "step_id": step.id,
                "call_id": call_id,
                "generation": runtime.generation,
                "plan_hash": hash,
                "meaning": "durable_admission_may_start_not_effect_proof",
            }),
        )
        .await?;
    runtime.wait_control(session, run, step.id).await?;

    let (result, changed) = {
        let mut c = runtime.lock();
        let s = c.sessions.entry(session).or_default();
        match parsed.action.as_str() {
            "start" => {
                if s.auto_continue.status == AutoContinueStatus::Paused {
                    (
                        json!({
                            "ok": false,
                            "code": "auto_continue_paused_by_user",
                            "message": "Automatic continuation was paused by the user; wait for the user to resume or turn it off.",
                            "auto_continue": s.auto_continue,
                        }),
                        false,
                    )
                } else {
                    if s.auto_continue.status == AutoContinueStatus::Active {
                        if let Some(cap) = parsed.max_rounds {
                            s.auto_continue.max_rounds =
                                cap.max(s.auto_continue.rounds_used.max(1));
                        }
                        s.auto_continue.no_progress_streak = 0;
                        s.auto_continue.reason = None;
                    } else {
                        s.auto_continue = AutoContinueState {
                            status: AutoContinueStatus::Active,
                            rounds_used: 0,
                            max_rounds: parsed.max_rounds.unwrap_or(DEFAULT_ROUNDS),
                            no_progress_streak: 0,
                            reason: None,
                        };
                    }
                    if let Some(owner) = s.owner.as_mut().filter(|o| o.run == run) {
                        owner.auto_continue_started_in_run = true;
                    }
                    (
                        json!({
                            "ok": true,
                            "auto_continue": s.auto_continue,
                        }),
                        true,
                    )
                }
            }
            _ => {
                let target_status = if parsed.status.as_deref() == Some("blocked") {
                    AutoContinueStatus::Blocked
                } else {
                    AutoContinueStatus::Completed
                };
                s.auto_continue.status = target_status;
                s.auto_continue.no_progress_streak = 0;
                s.auto_continue.reason = reason;
                s.pending_auto_continue_round = None;
                (
                    json!({
                        "ok": true,
                        "auto_continue": s.auto_continue,
                    }),
                    true,
                )
            }
        }
    };

    let outcome = ToolOutcome {
        status: "completed".into(),
        effect: if changed { "confirmed" } else { "none" }.into(),
        result,
        artifacts: Vec::new(),
    };
    runtime.settle(session, slot, outcome, false, false).await?;
    if changed && let Ok(state) = runtime.state_window(session).await {
        runtime.emit("session.state", state);
    }
    Ok(())
}

impl RuntimeService {
    /// Operator pause / resume / off control for a model-started auto-continue session.
    pub(crate) async fn set_auto_continue(
        self: &Arc<Self>,
        session: Uuid,
        action: ControlAction,
    ) -> Result<Value, RpcError> {
        let _workspace = self.workspace_gate.observe()?;
        self.hydrate(session).await?;

        if action == ControlAction::Resume {
            let needs_resume = {
                let c = self.lock();
                let Some(s) = c.sessions.get(&session) else {
                    return Err(RpcError::new(CONFLICT, "session unavailable"));
                };
                if !s.is_active() {
                    return Err(RpcError::new(CONFLICT, "session is not active"));
                }
                if s.auto_continue.status != AutoContinueStatus::Paused {
                    return Err(RpcError::new(CONFLICT, "auto_continue is not paused"));
                }
                if s.auto_continue.rounds_used >= s.auto_continue.max_rounds {
                    return Err(RpcError::new(CONFLICT, "auto_continue round limit reached"));
                }
                if s.controls.budget_exhausted || s.controls.needs_review {
                    return Err(RpcError::new(
                        CONFLICT,
                        "session requires explicit recovery before resuming auto_continue",
                    ));
                }
                s.controls.user_stopped && s.owner.is_none()
            };
            if needs_resume {
                let _ = self.resume(session, false).await?;
            }
        }

        let pending_inputs_empty = if action == ControlAction::Resume {
            self.db(move |store| Ok(store.pending_inputs(session)?.is_empty()))
                .await?
        } else {
            false
        };

        let (snapshot, should_kick) = {
            let mut c = self.lock();
            let s = c.sessions.entry(session).or_default();
            if !s.is_active() && action != ControlAction::Off {
                return Err(RpcError::new(CONFLICT, "session is not active"));
            }
            let mut kick = false;
            match action {
                ControlAction::Pause => {
                    if s.auto_continue.status == AutoContinueStatus::Active {
                        s.auto_continue.status = AutoContinueStatus::Paused;
                        s.pending_auto_continue_round = None;
                    }
                }
                ControlAction::Resume => {
                    if s.auto_continue.status != AutoContinueStatus::Paused {
                        return Err(RpcError::new(CONFLICT, "auto_continue is not paused"));
                    }
                    if s.auto_continue.rounds_used >= s.auto_continue.max_rounds {
                        return Err(RpcError::new(CONFLICT, "auto_continue round limit reached"));
                    }
                    s.auto_continue.status = AutoContinueStatus::Active;
                    s.auto_continue.no_progress_streak = 0;
                    s.auto_continue.reason = None;
                    if s.owner.is_none()
                        && !s.controls.user_stopped
                        && !s.controls.budget_exhausted
                        && !s.controls.needs_review
                        && !s.control_pending
                        && s.management.is_none()
                    {
                        if pending_inputs_empty {
                            s.auto_continue.rounds_used += 1;
                            s.pending_auto_continue_round =
                                Some((s.auto_continue.rounds_used, s.auto_continue.max_rounds));
                        }
                        kick = true;
                    }
                }
                ControlAction::Off => {
                    s.auto_continue = AutoContinueState::default();
                    s.pending_auto_continue_round = None;
                }
            }
            (s.auto_continue.clone(), kick)
        };

        if let Ok(state) = self.state_window(session).await {
            self.emit("session.state", state);
        }
        if should_kick {
            self.kick(session);
        }
        Ok(json!({
            "session_id": session,
            "auto_continue": snapshot,
        }))
    }
}
