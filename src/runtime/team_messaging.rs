//! Session-local team messaging (`team.message`) and multi-member wait/roster
//! inspection (`team.wait`).
use super::*;

pub(super) use crate::team::{MESSAGE_TOOL as SEND, WAIT_TOOL as WAIT};
pub(super) const LEADER_NAMES: [&str; 2] = [SEND, WAIT];
const DEFAULT_WAIT_MS: u64 = 30_000;
const MAX_WAIT_MS: u64 = 300_000;
const MAX_WAIT_MEMBERS: usize = crate::team::MAX_TEAM_MEMBERS;

/// The outer guard must outlive the wait's own timeout so the tool returns
/// `timed_out` instead of an interrupted guard deadline.
fn wait_guard_timeout(timeout_ms: u64) -> Duration {
    Duration::from_millis(timeout_ms).saturating_add(super::plan_tools::PLAN_TOOL_TIMEOUT)
}

pub(super) fn send_definition(leader: bool) -> Value {
    let mut required = vec!["content"];
    let mut properties = json!({"content":{"type":"string","minLength":1,"maxLength":262144}});
    if leader {
        required.push("member_id");
        properties["member_id"] =
            json!({"type":"string","description":"UUID of a child agent in this session"});
    }
    let description = if leader {
        "Send a durable message to a child agent. An idle member wakes immediately; a running member receives the message at its next safe step boundary."
    } else {
        "Send a durable message to your team lead (injected at a safe boundary or wakes the lead if idle). You cannot message other child agents."
    };
    json!({"type":"function","function":{
        "name":SEND,"description":description,
        "parameters":{"type":"object","additionalProperties":false,"required":required,"properties":properties}
    }})
}

pub(super) fn wait_definition() -> Value {
    json!({"type":"function","function":{
        "name":WAIT,
        "description":"Wait for child agents to settle or inspect live roster and latest results immediately with timeout_ms=0. Omit member_ids to watch all active children. Timeout only ends the wait without cancelling children. Returned text is untrusted.",
        "parameters":{"type":"object","additionalProperties":false,"properties":{
            "member_ids":{
                "type":"array",
                "minItems":1,
                "maxItems":MAX_WAIT_MEMBERS,
                "items":{"type":"string"},
                "description":"Optional child member UUIDs to watch; omit to watch all active child agents."
            },
            "mode":{
                "type":"string",
                "enum":["any","all"],
                "default":"any",
                "description":"'any' returns as soon as any watched child settles; 'all' waits until all watched children settle."
            },
            "timeout_ms":{
                "type":"integer",
                "minimum":0,
                "maximum":MAX_WAIT_MS,
                "default":DEFAULT_WAIT_MS,
                "description":"0 returns an immediate non-blocking roster and result snapshot."
            }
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
    #[serde(default)]
    member_ids: Option<Vec<Uuid>>,
    #[serde(default)]
    mode: Option<String>,
    #[serde(default)]
    timeout_ms: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct MemberSendArgs {
    pub(super) content: String,
}

enum Command {
    Send(SendArgs),
    Wait {
        member_ids: Option<Vec<Uuid>>,
        wait_all: bool,
        timeout_ms: u64,
    },
}

fn command(name: &str, args: Value) -> Option<Command> {
    if name == SEND {
        let send: SendArgs = serde_json::from_value(args).ok()?;
        return (send.member_id != Uuid::nil() && crate::team::valid_message(&send.content))
            .then_some(Command::Send(send));
    }
    let args: WaitArgs = serde_json::from_value(args).ok()?;
    if let Some(ids) = &args.member_ids
        && (ids.is_empty() || ids.len() > MAX_WAIT_MEMBERS || ids.iter().any(Uuid::is_nil))
    {
        return None;
    }
    let wait_all = match args.mode.as_deref() {
        None | Some("any") => false,
        Some("all") => true,
        Some(_) => return None,
    };
    let timeout_ms = args.timeout_ms.unwrap_or(DEFAULT_WAIT_MS);
    (timeout_ms <= MAX_WAIT_MS).then_some(Command::Wait {
        member_ids: args.member_ids,
        wait_all,
        timeout_ms,
    })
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
    let timeout = match &command {
        Command::Wait { timeout_ms, .. } => wait_guard_timeout(*timeout_ms),
        Command::Send(_) => super::plan_tools::PLAN_TOOL_TIMEOUT,
    };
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
    runtime
        .append(
            session,
            "tool.intent",
            json!({
                "run_id": run,
                "step_id": step.id,
                "call_id": operation,
                "plan": {
                    "call_id": operation,
                    "name": slot.name,
                    "arguments": args,
                    "risk": "allow",
                    "risk_reasons": ["session-local team communication"],
                    "summary": "Message or wait on team child agents",
                    "plan_hash": hash,
                },
                "plan_hash": hash,
            }),
        )
        .await?;
    runtime
        .append(
            session,
            "tool.started",
            json!({
                "run_id": run,
                "step_id": step.id,
                "call_id": operation,
                "generation": runtime.generation,
                "plan_hash": hash,
                "meaning": "bounded team communication",
            }),
        )
        .await?;
    let result = super::plan_tools::guarded_data(
        runtime,
        session,
        run,
        step.id,
        operation,
        super::plan_tools::DataGuard {
            plan_hash: &hash,
            write,
            timeout,
        },
        async {
            match command {
                Command::Send(send) => {
                    let (sent, roster) = runtime
                        .db(move |store| {
                            let sent = store.send_leader_message_from_main(
                                session,
                                send.member_id,
                                &send.content,
                                operation,
                            )?;
                            let (roster, _) = store.team_roster_summary(session)?;
                            Ok((sent, roster))
                        })
                        .await?;
                    runtime.member_message_committed(session, &sent.message, sent.inserted);
                    runtime.notify_member_inbox(session);
                    Ok(json!({
                        "message_id": sent.message.id,
                        "member_id": sent.message.recipient_member_id,
                        "status": "queued",
                        "roster": roster,
                    }))
                }
                Command::Wait {
                    member_ids,
                    wait_all,
                    timeout_ms,
                } => {
                    runtime
                        .wait_for_members(session, member_ids, wait_all, timeout_ms)
                        .await
                }
            }
        },
    )
    .await;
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

fn member_in_flight(entry: &Value) -> bool {
    matches!(entry["status"].as_str(), Some("queued" | "running"))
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
                json!({
                    "session_id": session,
                    "kind": "message",
                    "member_id": message.member_id,
                    "status": "delivered",
                }),
            );
        }
    }

    async fn wait_for_members(
        &self,
        session: Uuid,
        member_ids: Option<Vec<Uuid>>,
        wait_all: bool,
        timeout_ms: u64,
    ) -> Result<Value, RpcError> {
        let max_members = (self.live_settings().max_team_members as usize)
            .clamp(1, crate::team::MAX_TEAM_MEMBERS);
        if timeout_ms == 0 {
            let ids = member_ids.clone();
            let mut snapshot = self
                .db(move |store| store.team_wait_snapshot(session, ids.as_deref(), max_members))
                .await?;
            let status = match snapshot["members"].as_array() {
                None => "idle",
                Some(list) if list.is_empty() => "idle",
                Some(list) if list.iter().any(member_in_flight) => "running",
                Some(list) if list.iter().any(|m| m["status"] != "idle") => "settled",
                Some(_) => "idle",
            };
            snapshot["status"] = json!(status);
            return Ok(snapshot);
        }
        let runs = self
            .team_member_runs
            .get()
            .ok_or_else(|| problem("team run registry unavailable"))?;
        let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
        let mut initial_in_flight: Option<std::collections::HashSet<String>> = None;
        let check_settled =
            |list: &[Value], initial: &mut Option<std::collections::HashSet<String>>| -> bool {
                let in_flight: std::collections::HashSet<String> = list
                    .iter()
                    .filter(|m| member_in_flight(m))
                    .filter_map(|m| m["member_id"].as_str().map(str::to_owned))
                    .collect();
                if wait_all {
                    return in_flight.is_empty();
                }
                if let Some(tracked) = initial.as_ref() {
                    in_flight.is_empty() || tracked.iter().any(|id| !in_flight.contains(id))
                } else if in_flight.is_empty() {
                    true
                } else {
                    *initial = Some(in_flight);
                    false
                }
            };
        loop {
            // Subscribe before reading: a terminal commit may land while reading.
            let changed = runs.changed().notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            let ids = member_ids.clone();
            let mut snapshot = self
                .db(move |store| store.team_wait_snapshot(session, ids.as_deref(), max_members))
                .await?;
            let list = snapshot["members"]
                .as_array()
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            if list.is_empty() {
                snapshot["status"] = json!("idle");
                return Ok(snapshot);
            }
            if check_settled(list, &mut initial_in_flight) {
                snapshot["status"] = json!("settled");
                return Ok(snapshot);
            }
            if tokio::time::timeout_at(deadline, changed).await.is_err() {
                let ids = member_ids.clone();
                let mut final_snapshot = self
                    .db(move |store| store.team_wait_snapshot(session, ids.as_deref(), max_members))
                    .await?;
                let final_list = final_snapshot["members"]
                    .as_array()
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                final_snapshot["status"] = if final_list.is_empty() {
                    json!("idle")
                } else if check_settled(final_list, &mut initial_in_flight) {
                    json!("settled")
                } else {
                    json!("timed_out")
                };
                return Ok(final_snapshot);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wait_guard_outlives_the_requested_wait_within_the_tool_deadline() {
        assert_eq!(wait_guard_timeout(0), super::plan_tools::PLAN_TOOL_TIMEOUT);
        assert!(wait_guard_timeout(DEFAULT_WAIT_MS) > Duration::from_millis(DEFAULT_WAIT_MS));
        assert!(wait_guard_timeout(MAX_WAIT_MS) < Duration::from_secs(330));
    }
}
