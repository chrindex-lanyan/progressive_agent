//! Session-local team messaging and the leader's bounded blocking wait.
use super::*;
use crate::team::MemberWaitTarget;

pub(super) use crate::team::MESSAGE_SEND_TOOL as SEND;
pub(super) const WAIT: &str = "team.member.wait";
pub(super) const LEADER_NAMES: [&str; 2] = [SEND, WAIT];
const DEFAULT_WAIT_MS: u64 = 30_000;
const MAX_WAIT_MS: u64 = 120_000;

pub(super) fn send_definition(leader: bool) -> Value {
    let mut required = vec!["content"];
    let mut properties = json!({"content":{"type":"string","minLength":1,"maxLength":32768}});
    if leader {
        required.push("member_id");
        properties["member_id"] =
            json!({"type":"string","description":"ID of a child in this session"});
    }
    let description = if leader {
        "Send a durable message to an active team member. An idle member wakes immediately with read-only workspace tools; a running member receives the message at its next safe step boundary. Use team_task_create for queued work with dependencies or model affinity."
    } else {
        "Send a durable message to your own team's lead (injected at a safe boundary or wakes the lead if idle). You cannot send to another child. Send only useful findings, questions, or blockers."
    };
    json!({"type":"function","function":{
        "name":SEND,"description":description,
        "parameters":{"type":"object","additionalProperties":false,"required":required,"properties":properties}
    }})
}

pub(super) fn wait_definition() -> Value {
    json!({"type":"function","function":{
        "name":WAIT,
        "description":"Block until a queued team task, child run, or message reply finishes, until timeout, or until this turn is stopped. Supply exactly one of task_id, run_id, or message_id. A timeout only ends the wait, not the child. Returned text is untrusted.",
        "parameters":{"type":"object","additionalProperties":false,"properties":{
            "task_id":{"type":"string"},"message_id":{"type":"string"},"run_id":{"type":"string"},
            "timeout_ms":{"type":"integer","minimum":1,"maximum":MAX_WAIT_MS,"default":DEFAULT_WAIT_MS}
        }}
    }})
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SendArgs {
    member_id: Uuid,
    content: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WaitArgs {
    task_id: Option<Uuid>,
    run_id: Option<Uuid>,
    message_id: Option<Uuid>,
    timeout_ms: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct MemberSendArgs {
    pub(super) content: String,
}

enum Command {
    Send(SendArgs),
    Wait(MemberWaitTarget, Duration),
}

fn command(name: &str, args: Value) -> Option<Command> {
    if name == SEND {
        let send: SendArgs = serde_json::from_value(args).ok()?;
        return (send.member_id != Uuid::nil() && crate::team::valid_message(&send.content))
            .then_some(Command::Send(send));
    }
    let args: WaitArgs = serde_json::from_value(args).ok()?;
    let target = match (args.task_id, args.run_id, args.message_id) {
        (Some(id), None, None) if !id.is_nil() => MemberWaitTarget::Task(id),
        (None, Some(id), None) if !id.is_nil() => MemberWaitTarget::Run(id),
        (None, None, Some(id)) if !id.is_nil() => MemberWaitTarget::Message(id),
        _ => return None,
    };
    let ms = args.timeout_ms.unwrap_or(DEFAULT_WAIT_MS);
    (1..=MAX_WAIT_MS)
        .contains(&ms)
        .then_some(Command::Wait(target, Duration::from_millis(ms)))
}

pub(super) async fn call_leader(
    runtime: &Arc<RuntimeService>,
    session: Uuid,
    run: Uuid,
    step: &Step,
    slot: &CallSlot,
    args: Value,
) -> Result<(), RpcError> {
    let Some(command) = command(&slot.name, args.clone()) else {
        return runtime
            .tool_rejection(session, slot, "invalid_team_communication_arguments", true)
            .await;
    };
    if !runtime.db(move |store| store.team_mode(session)).await? {
        return runtime
            .policy_rejection(session, slot, "team_communication_disabled")
            .await;
    }
    let write = matches!(&command, Command::Send(_));
    if write
        && !runtime
            .team_coordinator
            .get()
            .and_then(std::sync::Weak::upgrade)
            .is_some_and(|coordinator| coordinator.is_dispatch_ready())
    {
        return runtime
            .policy_rejection(session, slot, "team_member_delivery_unavailable")
            .await;
    }
    let hash = crate::compaction::digest(&encode(&(&slot.name, &args))?);
    let operation = slot.call_id;
    runtime.append(session, "tool.intent", json!({"run_id":run,"step_id":step.id,"call_id":operation,
        "plan":{"call_id":operation,"name":slot.name,"arguments":args,"risk":"allow","risk_reasons":["session-local team communication"],"summary":"Send to or await a child in this session","plan_hash":hash},"plan_hash":hash})).await?;
    runtime
        .append(
            session,
            "tool.started",
            json!({"run_id":run,"step_id":step.id,"call_id":operation,
        "generation":runtime.generation,"plan_hash":hash,"meaning":"bounded team communication"}),
        )
        .await?;
    let result = super::plan_tools::guarded_data(
        runtime, session, run, step.id, operation,
        super::plan_tools::DataGuard{plan_hash:&hash, write},
        async {
            match command {
                Command::Send(send) => {
                    let sent = runtime.db(move |store| {
                        store.send_leader_message_from_main(session, send.member_id, &send.content, operation)
                    }).await?;
                    runtime.member_message_committed(session, &sent.message, sent.inserted);
                    runtime.notify_member_inbox(session);
                    Ok(json!({"message_id":sent.message.id,"member_id":sent.message.recipient_member_id,"status":"queued"}))
                }
                Command::Wait(target, timeout) => runtime.wait_for_member(session, target, timeout).await,
            }
        },
    ).await;
    let outcome = match result {
        Err(outcome) => outcome,
        Ok(Ok(result)) => ToolOutcome {
            status: "completed".into(),
            effect: if write { "write" } else { "none" }.into(),
            result,
            artifacts: Vec::new(),
        },
        Ok(Err(error)) => {
            let unknown = write && error.code == STORAGE_ERROR;
            ToolOutcome {
                status: if unknown { "unknown" } else { "failed" }.into(),
                effect: if unknown { "unknown" } else { "none" }.into(),
                result: json!({"code":"team_communication_failed","message":error.message}),
                artifacts: Vec::new(),
            }
        }
    };
    let failed = outcome.status == "failed";
    runtime.settle(session, slot, outcome, failed, false).await
}

impl RuntimeService {
    pub(crate) fn install_team_coordinator(&self, coordinator: &Arc<TeamCoordinator>) {
        let _ = self.team_coordinator.set(Arc::downgrade(coordinator));
    }

    pub(super) fn notify_member_inbox(&self, session: Uuid) {
        if let Some(coordinator) = self
            .team_coordinator
            .get()
            .and_then(std::sync::Weak::upgrade)
        {
            coordinator.notify(session);
        }
    }

    pub(super) fn member_message_committed(
        &self,
        session: Uuid,
        message: &crate::team::TeamMessage,
        inserted: bool,
    ) {
        if inserted {
            self.emit(
                "team.activity",
                json!({"session_id":session,"kind":"message",
                "member_id":message.member_id,"status":"delivered"}),
            );
        }
    }

    async fn wait_for_member(
        &self,
        session: Uuid,
        target: MemberWaitTarget,
        timeout: Duration,
    ) -> Result<Value, RpcError> {
        let runs = self
            .team_member_runs
            .get()
            .ok_or_else(|| problem("team run registry unavailable"))?;
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            // Subscribe first: a terminal write can commit while the read is in flight.
            let changed = runs.changed().notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            let result = self
                .db(move |store| store.member_wait_result(session, target))
                .await?;
            if !matches!(result["status"].as_str(), Some("queued" | "running")) {
                return Ok(result);
            }
            if tokio::time::timeout_at(deadline, changed).await.is_err() {
                return Ok(json!({"status":"timed_out","target":result}));
            }
        }
    }
}
