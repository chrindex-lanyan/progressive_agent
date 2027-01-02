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

pub(super) fn member_send_definition(can_execute: bool) -> Value {
    let mut definition = send_definition(false);
    if can_execute {
        definition["function"]["parameters"]["properties"]["evidence"] = json!({
            "type":"string",
            "description":"Copy one command_execute evidence_ref from this run to share all executed scripts and output excerpts."
        });
    }
    definition
}

pub(super) fn wait_definition() -> Value {
    json!({"type":"function","function":{
        "name":WAIT,
        "description":"Wait for children. timeout_ms=0 polls status. With member_ids or a blocking wait, default to full untrusted reports. scope=current_run selects each child's latest assignment from this run. Timeout never cancels work.",
        "parameters":{"type":"object","additionalProperties":false,"properties":{
            "member_ids":{
                "type":"array",
                "minItems":1,
                "maxItems":MAX_WAIT_MEMBERS,
                "items":{"type":"string"},
                "description":"Active children by default. Specify IDs to include stopped or archived members."
            },
            "scope":{"type":"string","enum":["active","current_run"],"default":"active"},
            "detail":{"type":"string","enum":["status","full"]},
            "mode":{"type":"string","enum":["any","all"],"default":"any"},
            "timeout_ms":{
                "type":"integer",
                "minimum":0,
                "maximum":MAX_WAIT_MS,
                "default":DEFAULT_WAIT_MS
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
    member_ids: Option<Vec<Uuid>>,
    mode: Option<String>,
    scope: Option<String>,
    detail: Option<String>,
    timeout_ms: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct MemberSendArgs {
    pub(super) content: String,
    pub(super) evidence: Option<String>,
}

impl MemberSendArgs {
    pub(super) fn plan_hash(&self) -> Result<String, RpcError> {
        let plan = match &self.evidence {
            Some(reference) => encode(&(SEND, &self.content, reference))?,
            None => encode(&(SEND, &self.content))?,
        };
        Ok(digest(&plan))
    }
}

struct Wait {
    member_ids: Option<Vec<Uuid>>,
    wait_all: bool,
    timeout_ms: u64,
    current_run: bool,
    include_reports: bool,
}

enum Command {
    Send(SendArgs),
    Wait(Wait),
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
    let timeout_ms = args.timeout_ms.unwrap_or(DEFAULT_WAIT_MS).min(MAX_WAIT_MS);
    let current_run = match args.scope.as_deref() {
        None | Some("active") => false,
        Some("current_run") => true,
        _ => return None,
    };
    let include_reports = match args.detail.as_deref() {
        None => args.member_ids.is_some() || timeout_ms != 0,
        Some("status") => false,
        Some("full") => true,
        _ => return None,
    };
    Some(Command::Wait(Wait {
        member_ids: args.member_ids,
        wait_all,
        timeout_ms,
        current_run,
        include_reports,
    }))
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
        Command::Wait(wait) => wait_guard_timeout(wait.timeout_ms),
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
                    let sent = runtime
                        .db(move |store| {
                            store.send_leader_message_from_main(
                                session,
                                send.member_id,
                                &send.content,
                                operation,
                            )
                        })
                        .await?;
                    runtime.leader_message_committed(session, run, &sent.message, sent.inserted);
                    Ok(json!({
                        "message_id": sent.message.id,
                        "member_id": sent.message.recipient_member_id,
                        "status": "queued",
                    }))
                }
                Command::Wait(wait) => runtime.wait_for_members(session, run, wait).await,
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

    pub(super) fn leader_message_committed(
        &self,
        session: Uuid,
        run: Uuid,
        message: &crate::team::TeamMessage,
        inserted: bool,
    ) {
        if let Some(child) = message.recipient_member_id
            && let Some(owner) = self
                .lock()
                .sessions
                .get_mut(&session)
                .and_then(|s| s.owner.as_mut())
                .filter(|owner| owner.run == run)
        {
            owner.team_dispatches.insert(child, message.id);
        }
        self.member_message_committed(session, message, inserted);
        self.notify_member_inbox(session);
    }

    async fn wait_for_members(
        &self,
        session: Uuid,
        run: Uuid,
        wait: Wait,
    ) -> Result<Value, RpcError> {
        let max_members = (self.live_settings().max_team_members as usize)
            .clamp(1, crate::team::MAX_TEAM_MEMBERS);
        let current = if wait.current_run {
            let state = self.lock();
            let owner = state
                .sessions
                .get(&session)
                .and_then(|s| s.owner.as_ref())
                .filter(|owner| owner.run == run)
                .ok_or_else(|| problem("owner ended"))?;
            Some(owner.team_dispatches.clone())
        } else {
            None
        };
        let read = move |store: &Storage, full| {
            store.team_wait_snapshot_for(
                session,
                wait.member_ids.as_deref(),
                max_members,
                current.as_ref(),
                full,
            )
        };
        if wait.timeout_ms == 0 {
            let mut snapshot = self
                .db(move |store| read(store, wait.include_reports))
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
        let deadline = tokio::time::Instant::now() + Duration::from_millis(wait.timeout_ms);
        let mut initial_in_flight = None;
        let check_settled = move |list: &[Value], initial: &mut Option<HashSet<String>>| -> bool {
            let in_flight: HashSet<String> = list
                .iter()
                .filter(|m| member_in_flight(m))
                .filter_map(|m| m["member_id"].as_str().map(str::to_owned))
                .collect();
            if wait.wait_all {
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
        let mut timed_out = false;
        loop {
            // Subscribe before reading: a terminal commit may land while reading.
            let changed = runs.changed().notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            let read = read.clone();
            let (ready, tracked) = self
                .db(move |store| {
                    let mut snapshot = read(store, false)?;
                    let list = snapshot["members"]
                        .as_array()
                        .map(Vec::as_slice)
                        .unwrap_or(&[]);
                    let status = if list.is_empty() {
                        "idle"
                    } else if check_settled(list, &mut initial_in_flight) {
                        "settled"
                    } else if timed_out {
                        "timed_out"
                    } else {
                        return Ok((None, initial_in_flight));
                    };
                    // Fetch the final reports under the same store lock as their statuses.
                    if wait.include_reports && !list.is_empty() {
                        store.add_team_wait_reports(session, &mut snapshot)?;
                    }
                    snapshot["status"] = json!(status);
                    Ok((Some(snapshot), None))
                })
                .await?;
            if let Some(snapshot) = ready {
                return Ok(snapshot);
            }
            initial_in_flight = tracked;
            timed_out = tokio::time::timeout_at(deadline, changed).await.is_err();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_command_capable_members_can_offer_evidence_and_it_changes_the_plan() {
        for definition in [send_definition(true), member_send_definition(false)] {
            assert!(
                definition["function"]["parameters"]["properties"]
                    .get("evidence")
                    .is_none()
            );
        }
        let params = &member_send_definition(true)["function"]["parameters"];
        assert_eq!(params["required"], json!(["content"]));
        assert_eq!(params["properties"]["evidence"]["type"], "string");
        let mut args: MemberSendArgs = serde_json::from_value(json!({"content":"done"})).unwrap();
        let old = digest(&encode(&(SEND, "done")).unwrap());
        assert_eq!(args.plan_hash().unwrap(), old);
        args.evidence = Some("ev.0123456789ab".into());
        let first = args.plan_hash().unwrap();
        assert_ne!(first, old);
        args.evidence = Some("ev.0123456789ac".into());
        assert_ne!(first, args.plan_hash().unwrap());
    }

    #[test]
    fn wait_guard_outlives_the_requested_wait_within_the_tool_deadline() {
        assert_eq!(wait_guard_timeout(0), super::plan_tools::PLAN_TOOL_TIMEOUT);
        assert!(wait_guard_timeout(DEFAULT_WAIT_MS) > Duration::from_millis(DEFAULT_WAIT_MS));
        assert!(wait_guard_timeout(MAX_WAIT_MS) < Duration::from_secs(330));
    }

    #[test]
    fn wait_polls_only_status_unless_named_or_overridden() {
        let parse = |args| {
            let Some(Command::Wait(wait)) = command(WAIT, args) else {
                panic!("expected a wait");
            };
            wait
        };
        let poll = parse(json!({"timeout_ms":0}));
        assert!(!poll.include_reports && !poll.current_run);
        assert!(parse(json!({"timeout_ms":0,"member_ids":[Uuid::new_v4()]})).include_reports);
        assert!(parse(json!({"timeout_ms":0,"scope":"active","detail":"full"})).include_reports);
        assert!(parse(json!({})).include_reports);
        let current = parse(json!({"scope":"current_run","detail":"status","mode":"all"}));
        assert!(current.current_run && current.wait_all && !current.include_reports);
        for args in [json!({"detail":"summary"}), json!({"scope":"all"})] {
            assert!(command(WAIT, args).is_none());
        }
    }
}
