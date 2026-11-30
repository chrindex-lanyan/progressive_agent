//! Main-session SSH routing. Transport owns credentials/children; authority is explicit.
use super::*;
use crate::history_access::{AUDIT_ACTION, AccessAudit};
use crate::remote_ssh::CapturedRemoteSsh;
use crate::tools::CheckRemoteSsh;
use std::collections::BTreeSet;

pub(super) const READ_NAMES: [&str; 3] = ["ssh.sources", "ssh.read", "ssh.list"];
pub(super) const EXEC_NAME: &str = "ssh.exec";
pub(super) const WRITE_NAME: &str = "ssh.write";
pub(super) fn visible_names(execute: bool, write: bool) -> Vec<&'static str> {
    let mut names = READ_NAMES.to_vec();
    if execute {
        names.push(EXEC_NAME);
    }
    if write {
        names.push(WRITE_NAME);
    }
    names
}
pub(super) fn definitions(runtime: &RuntimeService, execute: bool, write: bool) -> Vec<Value> {
    let mut definitions = runtime.tools.ssh_definitions(execute, write);
    definitions.push(json!({"type":"function","function":{"name":"ssh.sources",
        "description":"List only currently explicitly SSH-read-authorized targets for this main session. Grant covers the remote account's entire readable scope, not a client directory sandbox. No credentials are returned.",
        "parameters":{"type":"object","additionalProperties":false,"properties":{}}}}));
    definitions
}
pub(super) fn available_for_step(runtime: &RuntimeService, session: Uuid, step: &Step) -> bool {
    cfg!(target_os = "linux")
        && step.ssh_read
        && !step.approval_only
        && step.model.capabilities.tools
        && !runtime.session_team_read_only(session)
        && runtime
            .history_access
            .get()
            .is_some_and(|a| a.remote_ssh_available(session))
}
pub(super) fn help_selected(args: &Value) -> bool {
    args["names"].as_array().is_some_and(|names| {
        names.iter().any(|v| {
            v.as_str()
                .is_some_and(|name| visible_names(true, true).contains(&core_tool_name(name)))
        })
    })
}
pub(super) fn is_ssh_tool(name: &str) -> bool {
    matches!(
        name,
        "ssh.sources" | "ssh.read" | "ssh.list" | "ssh.exec" | "ssh.write"
    )
}
pub(super) fn start(
    runtime: &RuntimeService,
    session: Uuid,
    capture: CapturedRemoteSsh,
    start: crate::tools::StartFn,
) -> Result<crate::tools::StartFn, RpcError> {
    let access = runtime
        .history_access
        .get()
        .cloned()
        .ok_or_else(|| problem("SSH authority unavailable"))?;
    Ok(Box::new(move || {
        start()?;
        access
            .admit_bound_remote_ssh(capture.source.workspace_id, session, &capture)
            .map_err(|_| ToolError::new("ssh_authority_expired", false))?;
        Ok(())
    }))
}
pub(super) fn check(
    runtime: &Arc<RuntimeService>,
    session: Uuid,
    run: Uuid,
    step: Uuid,
    capture: CapturedRemoteSsh,
    cancel: CancellationToken,
    deadline: Instant,
) -> Result<CheckRemoteSsh, RpcError> {
    let access = runtime
        .history_access
        .get()
        .cloned()
        .ok_or_else(|| problem("SSH authority unavailable"))?;
    let gate = runtime.workspace_gate.clone();
    let owner = Arc::downgrade(runtime);
    Ok(Arc::new(move || {
        let owner = owner
            .upgrade()
            .ok_or_else(|| ToolError::new("admission_revoked", false))?;
        let current = {
            let state = owner.lock();
            state
                .sessions
                .get(&session)
                .and_then(|s| s.owner.as_ref())
                .is_some_and(|o| o.run == run && o.step == Some(step) && !o.cancel.is_cancelled())
        };
        if !current || owner.storage_poisoned.load(Ordering::SeqCst) {
            return Err(ToolError::new("admission_revoked", false));
        }

        if cancel.is_cancelled() {
            return Err(ToolError::new("cancelled", false));
        }
        if Instant::now() >= deadline {
            return Err(ToolError::new("timeout", false));
        }
        if !gate.is_active() {
            return Err(ToolError::new("workspace_unavailable", false));
        }
        access
            .check_bound_remote_ssh(capture.source.workspace_id, session, &capture)
            .map_err(|_| ToolError::new("ssh_authority_expired", false))
    }))
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NoArguments {}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Arguments {
    connection_id: String,
    path: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ExecArguments {
    connection_id: String,
    command: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WriteArguments {
    connection_id: String,
    path: String,
    content: String,
    #[serde(default)]
    create_new: bool,
}

pub(super) async fn call(
    runtime: &Arc<RuntimeService>,
    session: Uuid,
    run: Uuid,
    step: &Step,
    slot: &CallSlot,
) -> Result<(), RpcError> {
    if !available_for_step(runtime, session, step) {
        return runtime
            .policy_rejection(session, slot, "ssh_grant_required")
            .await;
    }
    let workspace = runtime
        .ensure_history_dependencies(session)
        .await?
        .ok_or_else(|| problem("SSH authority unavailable"))?;
    let access = runtime
        .history_access
        .get()
        .cloned()
        .ok_or_else(|| problem("SSH authority unavailable"))?;
    access.check_consumer(workspace, session)?;
    if slot.name == "ssh.sources" {
        if serde_json::from_str::<NoArguments>(&tool_description::business_arguments(
            &slot.raw_arguments,
        ))
        .is_err()
        {
            return runtime
                .tool_rejection(session, slot, "invalid_arguments", true)
                .await;
        }
        let mut captures = access.remote_ssh_sources(workspace, session)?;
        let mut seen = BTreeSet::new();
        captures.retain(|capture| seen.insert(capture.source.clone()));
        if captures.is_empty() || captures.len() > 8 {
            return runtime
                .policy_rejection(session, slot, "ssh_grant_required")
                .await;
        }
        let value = json!({"sources":captures.iter().map(|c|c.source.clone()).collect::<Vec<_>>()});
        let hash = digest(&encode(&json!({"name":slot.name,"sources":value}))?);
        runtime.append(session,"tool.intent",json!({"run_id":run,"step_id":step.id,"call_id":slot.call_id,"plan_hash":hash,
            "plan":{"call_id":slot.call_id,"name":slot.name,"arguments":{},"risk":"allow","risk_reasons":[],
            "summary":{"scope":"current_main_session_authorized_ssh_metadata"},"plan_hash":hash}})).await?;
        let forced_manual = {
            runtime
                .lock()
                .sessions
                .get(&session)
                .is_some_and(|s| s.force_manual)
        };
        if forced_manual {
            let plan = json!({"call_id":slot.call_id,"name":slot.name,"arguments":{},"risk":"allow",
                "risk_reasons":[],"summary":{"scope":"current_main_session_authorized_ssh_metadata"},"plan_hash":hash});
            runtime
                .record_approval(
                    (session, run),
                    step,
                    &plan,
                    None,
                    Some("format_failure_escalation"),
                    false,
                )
                .await?;
            if !runtime
                .human_approval(session, run, step, slot, plan)
                .await?
            {
                return runtime
                    .settle(
                        session,
                        slot,
                        synthetic("approval_denied", "none"),
                        false,
                        false,
                    )
                    .await;
            }
            runtime.append(session,"audit.note",json!({"action":"manual_escalation_cleared","call_id":slot.call_id,"run_id":run})).await?;
            let mut state = runtime.lock();
            if let Some(s) = state.sessions.get_mut(&session) {
                s.force_manual = false;
                s.format_failures = 0;
            }
        }
        runtime.wait_control(session, run, step.id).await?;
        runtime.append(session,"tool.started",json!({"run_id":run,"step_id":step.id,"call_id":slot.call_id,
            "generation":runtime.generation,"plan_hash":hash,"meaning":"durable_admission_may_start_not_effect_proof"})).await?;
        runtime.wait_control(session, run, step.id).await?;
        runtime
            .lock()
            .sessions
            .get_mut(&session)
            .ok_or_else(|| problem("owner ended"))?
            .owner
            .as_mut()
            .ok_or_else(|| problem("owner ended"))?
            .permits
            .insert(slot.call_id, hash.clone());
        runtime.tool_start(session, run, step.id, slot.call_id, hash, false)()
            .map_err(|_| problem("SSH metadata admission revoked"))?;
        for capture in &captures {
            access.admit_bound_remote_ssh(workspace, session, capture)?;
        }
        let cancel = runtime.token(session, run)?;
        let deadline = Instant::now()
            .checked_add(runtime.remaining(session, run)?)
            .ok_or_else(|| problem("SSH deadline invalid"))?;
        return publish(
            runtime,
            session,
            run,
            step,
            slot,
            captures,
            ToolOutcome {
                status: "completed".into(),
                effect: "read".into(),
                result: value,
                artifacts: Vec::new(),
            },
            cancel,
            deadline,
        )
        .await;
    }
    if slot.name == "ssh.write" {
        if !step.ssh_write {
            return runtime
                .policy_rejection(session, slot, "ssh_write_required")
                .await;
        }
        let args = match serde_json::from_str::<WriteArguments>(
            &tool_description::business_arguments(&slot.raw_arguments),
        ) {
            Ok(args) => args,
            Err(_) => {
                return runtime
                    .tool_rejection(session, slot, "invalid_arguments", true)
                    .await;
            }
        };
        let capture = match access.capture_remote_ssh(workspace, session, &args.connection_id) {
            Ok(c) => c,
            Err(_) => {
                return runtime
                    .policy_rejection(session, slot, "ssh_grant_required")
                    .await;
            }
        };
        if !capture.source.write {
            return runtime
                .policy_rejection(session, slot, "ssh_write_required")
                .await;
        }
        let host = runtime.tools.clone();
        let prepared = host.prepare_ssh_write(
            slot.call_id,
            &slot.name,
            json!({"connection_id":args.connection_id,"path":args.path,"content":args.content,"create_new":args.create_new}),
            capture.source.clone(),
            capture.connection.clone(),
        );
        let prepared = match prepared {
            Ok(p) => p,
            Err(e) => {
                return runtime
                    .tool_rejection(session, slot, e.code, e.format_error)
                    .await;
            }
        };
        if prepared.name != slot.name || prepared.risk != Risk::Manual {
            return runtime
                .policy_rejection(session, slot, "ssh_plan_invalid")
                .await;
        }
        return runtime
            .execute_prepared(
                session,
                run,
                step,
                slot,
                host,
                prepared,
                None,
                None,
                Some(capture),
            )
            .await;
    }
    if slot.name == "ssh.exec" {
        if !step.ssh_exec {
            return runtime
                .policy_rejection(session, slot, "ssh_exec_required")
                .await;
        }
        let args = match serde_json::from_str::<ExecArguments>(
            &tool_description::business_arguments(&slot.raw_arguments),
        ) {
            Ok(args) => args,
            Err(_) => {
                return runtime
                    .tool_rejection(session, slot, "invalid_arguments", true)
                    .await;
            }
        };
        let capture = match access.capture_remote_ssh(workspace, session, &args.connection_id) {
            Ok(c) => c,
            Err(_) => {
                return runtime
                    .policy_rejection(session, slot, "ssh_grant_required")
                    .await;
            }
        };
        if !capture.source.execute {
            return runtime
                .policy_rejection(session, slot, "ssh_exec_required")
                .await;
        }
        let host = runtime.tools.clone();
        let prepared = host.prepare_ssh_exec(
            slot.call_id,
            &slot.name,
            json!({"connection_id":args.connection_id,"command":args.command}),
            capture.source.clone(),
            capture.connection.clone(),
        );
        let prepared = match prepared {
            Ok(p) => p,
            Err(e) => {
                return runtime
                    .tool_rejection(session, slot, e.code, e.format_error)
                    .await;
            }
        };
        if prepared.name != slot.name || prepared.risk != Risk::Manual {
            return runtime
                .policy_rejection(session, slot, "ssh_plan_invalid")
                .await;
        }
        return runtime
            .execute_prepared(
                session,
                run,
                step,
                slot,
                host,
                prepared,
                None,
                None,
                Some(capture),
            )
            .await;
    }
    let args = match serde_json::from_str::<Arguments>(&tool_description::business_arguments(
        &slot.raw_arguments,
    )) {
        Ok(args) => args,
        Err(_) => {
            return runtime
                .tool_rejection(session, slot, "invalid_arguments", true)
                .await;
        }
    };
    let capture = match access.capture_remote_ssh(workspace, session, &args.connection_id) {
        Ok(c) => c,
        Err(_) => {
            return runtime
                .policy_rejection(session, slot, "ssh_grant_required")
                .await;
        }
    };
    let host = runtime.tools.clone();
    let prepared = host.prepare_ssh_readonly(
        slot.call_id,
        &slot.name,
        json!({"connection_id":args.connection_id,"path":args.path}),
        capture.source.clone(),
        capture.connection.clone(),
    );
    let prepared = match prepared {
        Ok(p) => p,
        Err(e) => {
            return runtime
                .tool_rejection(session, slot, e.code, e.format_error)
                .await;
        }
    };
    if prepared.name != slot.name || prepared.risk != Risk::Manual {
        return runtime
            .policy_rejection(session, slot, "ssh_plan_invalid")
            .await;
    }
    runtime
        .execute_prepared(
            session,
            run,
            step,
            slot,
            host,
            prepared,
            None,
            None,
            Some(capture),
        )
        .await
}

// B completed results remain inline: never create an unreferenced text asset
// before the final authority check. Every durable append rechecks the capture.
#[allow(clippy::too_many_arguments)]
pub(super) async fn publish(
    runtime: &Arc<RuntimeService>,
    session: Uuid,
    run: Uuid,
    step: &Step,
    slot: &CallSlot,
    captures: Vec<CapturedRemoteSsh>,
    outcome: ToolOutcome,
    cancel: CancellationToken,
    deadline: Instant,
) -> Result<(), RpcError> {
    publish_step(
        runtime, session, run, step.id, slot, captures, outcome, cancel, deadline,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn publish_step(
    runtime: &Arc<RuntimeService>,
    session: Uuid,
    run: Uuid,
    step_id: Uuid,
    slot: &CallSlot,
    captures: Vec<CapturedRemoteSsh>,
    outcome: ToolOutcome,
    cancel: CancellationToken,
    deadline: Instant,
) -> Result<(), RpcError> {
    let workspace = captures
        .first()
        .ok_or_else(|| problem("SSH source missing"))?
        .source
        .workspace_id;
    let effect = if matches!(slot.name.as_str(), "ssh.exec" | "ssh.write") {
        "write"
    } else {
        "read"
    };
    if outcome.status != "completed" || outcome.effect != effect || !outcome.artifacts.is_empty() {
        runtime.poison();
        return Err(problem("SSH result provenance invalid"));
    }
    let wrapper =
        json!({"status":"completed","effect":effect,"result":&outcome.result,"artifacts":[]});
    if encode(&wrapper)?.len() > 65536 {
        return runtime
            .settle(
                session,
                slot,
                synthetic("ssh_output_limit", effect),
                false,
                false,
            )
            .await;
    }
    let expected =
        crate::remote_ssh_records::validate_result(&slot.name, &outcome.result, workspace)?;
    let actual: BTreeSet<_> = captures.iter().map(|c| c.source.clone()).collect();
    if expected != actual {
        runtime.poison();
        return Err(problem("SSH result provenance invalid"));
    }
    let bytes = encode(&outcome.result)?;
    if bytes.len() > 65536 {
        runtime.poison();
        return Err(problem("SSH result exceeds bound"));
    }
    let access = runtime
        .history_access
        .get()
        .cloned()
        .ok_or_else(|| problem("SSH authority unavailable"))?;
    let lease = runtime.workspace_gate.observe()?;
    let owner = runtime.clone();
    let slot = slot.clone();
    let events=runtime.db(move|store|{
        let _lease=lease;
        let live=||{
            if cancel.is_cancelled() || Instant::now()>=deadline {return Err(problem("SSH publication stopped"));}
            if store.session_metadata(session)?.lifecycle!=crate::journal::SessionLifecycle::Active
                || store.get_session(session)?.workspace_id!=workspace {return Err(problem("SSH session unavailable"));}
            for capture in &captures {access.check_bound_remote_ssh(workspace,session,capture)?;}
            Ok(())
        };
        live()?;
        if store.event_status(session,slot.primary_result_event_id)?.is_some(){return Err(problem("SSH primary result conflict"));}
        let mut grants=Vec::new();
        for capture in &captures {grants.push(access.admit_bound_remote_ssh(workspace,session,capture)?);}
        let audit=AccessAudit{action:AUDIT_ACTION.into(),version:8,workspace_id:workspace,consumer_session_id:session,
            source_session_ids:Vec::new(),source_permissions:Some(grants.iter().map(|g|g.source.clone()).collect()),
            cross_read_authorizations:None,write_grant_id:None,grant_ids:grants.iter().map(|g|g.grant_id).collect(),
            run_id:run,step_id,call_id:slot.call_id,method:slot.name.clone(),
            result_bytes:bytes.len() as u64,result_sha256:digest(&bytes)};
        let audit=serde_json::to_value(audit).map_err(|_|problem("SSH audit encoding failed"))?;
        let normalized=json!({"status":"completed","effect":effect,"result":outcome.result,"artifacts":[]});
        let message=json!({"role":"tool","tool_call_id":slot.provider_tool_id,
            "content":serde_json::to_string(&normalized).map_err(|_|problem("SSH result encoding failed"))?});
        let payload=json!({"call_id":slot.call_id,"primary_result_event_id":slot.primary_result_event_id,
            "provider_tool_id":slot.provider_tool_id,"status":"completed","effect":effect,
            "tool_layer_failure":false,"format_error":false,"message":message});
        let mut appended=Vec::new();
        // The check closure only borrows Storage until this point; mutations
        // below recheck with a short equivalent closure rather than holding a DB lock in authority.
        for (id,kind,payload) in [(Uuid::new_v4(),"audit.note",audit),
            (slot.primary_result_event_id,"tool.result",payload)] {
            if cancel.is_cancelled() || Instant::now()>=deadline {owner.poison();return Err(problem("SSH publication stopped"));}
            for capture in &captures {
                if let Err(error)=access.check_bound_remote_ssh(workspace,session,capture){owner.poison();return Err(error);}
            }
            match store.append(EventDraft{event_id:id,session_id:session,kind:kind.into(),created_at:now(),payload}) {
                AppendOutcome::Committed(event)=>appended.push(event),
                AppendOutcome::RejectedBeforeWrite(error)|AppendOutcome::Indeterminate{error,..}=>{
                    owner.poison();return Err(error);
                }
            }
        }
        Ok(appended)
    }).await?;
    for event in events {
        runtime.emit("session.event", json!({"session_id":session,"event":event}));
    }
    let mut state = runtime.lock();
    if let Some(s) = state.sessions.get_mut(&session) {
        s.failures = 0;
        s.help_reminded_failures = 0;
    }
    Ok(())
}
