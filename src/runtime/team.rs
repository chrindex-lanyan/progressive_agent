//! One provider request for one member invocation.
//!
//! This is intentionally not the single-agent turn loop: it has no tool
//! execution, no retries, no compaction and no run/owner admission. It uses
//! the caller’s frozen model or resolves a legacy RPC selection, and performs one
//! `ChatClient::complete` attempt.
use super::*;

pub(super) use crate::team::{
    CREATION_TOOL, MEMBER_ARCHIVE_TOOL, MEMBER_LIST_TOOL, TASK_CANCEL_TOOL, TASK_CREATE_TOOL,
    TASK_LIST_TOOL,
};

pub(super) const TEAM_MGMT_NAMES: [&str; 6] = [
    CREATION_TOOL,
    MEMBER_ARCHIVE_TOOL,
    MEMBER_LIST_TOOL,
    TASK_CREATE_TOOL,
    TASK_LIST_TOOL,
    TASK_CANCEL_TOOL,
];
pub(super) const TEAM_READ_NAMES: [&str; 2] = [MEMBER_LIST_TOOL, TASK_LIST_TOOL];

const TEAM_HELP_ENUM: &str = "/function/parameters/properties/names/items/enum";

fn protected_main_snapshot<'a>(
    store: &Storage,
    history: &'a [JournalEvent],
    eligible: impl Fn(&JournalEvent) -> bool,
) -> Result<Option<(&'a JournalEvent, Value)>, RpcError> {
    let snapshots: std::collections::HashMap<_, _> = history
        .iter()
        .filter(|event| event.kind == "request.snapshot" && event.payload["purpose"] == "main")
        .map(|event| (event.event_id, event))
        .collect();
    for response in history
        .iter()
        .rev()
        .filter(|event| event.kind == "model.response" && event.payload["purpose"] == "main")
    {
        let message = message_from(store, response)?;
        if message.get(crate::providers::continuation::FIELD).is_none() {
            continue;
        }
        let snapshot_id: Uuid = parse(response.payload["snapshot_event_id"].clone())?;
        let snapshot = snapshots
            .get(&snapshot_id)
            .ok_or_else(|| problem("missing protected main snapshot"))?;
        if eligible(snapshot) {
            return Ok(Some((*snapshot, message)));
        }
    }
    Ok(None)
}

fn frozen_team_tool(tools: &[Value], name: &str) -> Option<usize> {
    tools.iter().position(|entry| {
        entry["function"]["name"]
            .as_str()
            .is_some_and(|wire| core_tool_name(wire) == name)
    })
}

pub(super) fn dynamic_team_tools(config: &ProviderConfig) -> bool {
    config.responses_dynamic_tools && crate::providers::continuation::enabled(config)
}

fn protected_team_change() -> RpcError {
    RpcError::new(crate::wire::CONFLICT,
        "This session cannot change team tools without invalidating protected continuation; create a new session.")
        .with_data(json!({"code":"team_tools_protected_continuation"}))
}

pub(super) fn creation_definition() -> Value {
    json!({"type":"function","function":{
        "name":CREATION_TOOL,
        "description":"Create a named read-only child agent in this session's team (subject to the active member limit). Optionally specify provider_id+model_id and thinking_level (check team_member_list for available models and thinking levels; omit to inherit the session model). Once created, the member automatically picks up matching tasks from the team queue and can exchange bidirectional messages via team_message_send.",
        "parameters":{"type":"object","additionalProperties":false,"required":["name"],"properties":{
            "name":{"type":"string","minLength":1,"maxLength":64},
            "context":{"type":"string","maxLength":8192,"description":"Optional role instructions or specialization for this child agent."},
            "provider_id":{"type":"string","minLength":1,"maxLength":64,"description":"Optional provider ID (must be paired with model_id)."},
            "model_id":{"type":"string","minLength":1,"maxLength":128,"description":"Optional model ID (must be paired with provider_id)."},
            "thinking_level":{"type":"string","minLength":1,"maxLength":64,"description":"Optional thinking depth supported by the chosen or inherited model."}
        }}
    }})
}

pub(super) fn archive_definition() -> Value {
    json!({"type":"function","function":{
        "name":MEMBER_ARCHIVE_TOOL,
        "description":"Archive and cancel an idle child agent in this team, freeing its active member slot and name while preserving its read-only history. Rejects busy members.",
        "parameters":{"type":"object","additionalProperties":false,"required":["member_id"],"properties":{
            "member_id":{"type":"string","description":"UUID of an idle active child agent."}
        }}
    }})
}

pub(super) fn member_list_definition() -> Value {
    json!({"type":"function","function":{
        "name":MEMBER_LIST_TOOL,
        "description":"List team child agents (with busy/idle state, model, and thinking level), active member quota, and currently enabled tool-capable models with supported thinking levels.",
        "parameters":{"type":"object","additionalProperties":false,"properties":{
            "include_archived":{"type":"boolean","default":false}
        }}
    }})
}

pub(super) fn task_create_definition() -> Value {
    json!({"type":"function","function":{
        "name":TASK_CREATE_TOOL,
        "description":"Enqueue a task into the team task queue for automatic harness dispatch to an idle read-only child agent. Supports blocked_by dependency IDs and optional preferred_model or preferred_member_id affinity (waits if a matching active team member is busy; falls back to default dispatch if no active member matches).",
        "parameters":{"type":"object","additionalProperties":false,"required":["subject"],"properties":{
            "subject":{"type":"string","minLength":1,"maxLength":256},
            "description":{"type":"string","maxLength":8192},
            "blocked_by":{"type":"array","maxItems":64,"items":{"type":"string"},"description":"Optional list of team task UUIDs that must complete before this task is dispatched."},
            "priority":{"type":"integer","minimum":-1000,"maximum":1000,"default":0,"description":"Higher priority dispatches first."},
            "preferred_member_id":{"type":"string","description":"Optional preferred active child member UUID."},
            "preferred_model":{"type":"object","additionalProperties":false,"required":["provider_id","model_id"],"properties":{
                "provider_id":{"type":"string","minLength":1,"maxLength":64},
                "model_id":{"type":"string","minLength":1,"maxLength":128}
            },"description":"Optional preferred model; waits if an active member with this model is busy, or default-dispatches if none exists in the team."}
        }}
    }})
}

pub(super) fn task_list_definition() -> Value {
    json!({"type":"function","function":{
        "name":TASK_LIST_TOOL,
        "description":"List tasks in this session's team queue with status, owner, dependencies, and dispatch affinity.",
        "parameters":{"type":"object","additionalProperties":false,"properties":{
            "status":{"type":"string","enum":["pending","in_progress","completed","blocked","cancelled"]}
        }}
    }})
}

pub(super) fn task_cancel_definition() -> Value {
    json!({"type":"function","function":{
        "name":TASK_CANCEL_TOOL,
        "description":"Cancel a pending or blocked task in the team queue so it will not be dispatched.",
        "parameters":{"type":"object","additionalProperties":false,"required":["task_id"],"properties":{
            "task_id":{"type":"string","description":"UUID of the team task to cancel."}
        }}
    }})
}

pub(super) fn extra_management_definitions() -> [(&'static str, Value); 5] {
    [
        (MEMBER_ARCHIVE_TOOL, archive_definition()),
        (MEMBER_LIST_TOOL, member_list_definition()),
        (TASK_CREATE_TOOL, task_create_definition()),
        (TASK_LIST_TOOL, task_list_definition()),
        (TASK_CANCEL_TOOL, task_cancel_definition()),
    ]
}

pub(super) fn read_only_definitions() -> [(&'static str, Value); 2] {
    [
        (MEMBER_LIST_TOOL, member_list_definition()),
        (TASK_LIST_TOOL, task_list_definition()),
    ]
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateMemberArgs {
    name: String,
    #[serde(default)]
    context: String,
    #[serde(default)]
    provider_id: Option<String>,
    #[serde(default)]
    model_id: Option<String>,
    #[serde(default)]
    thinking_level: Option<String>,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ArchiveMemberArgs {
    member_id: Uuid,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ListMembersArgs {
    #[serde(default)]
    include_archived: bool,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateTaskArgs {
    subject: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    blocked_by: Vec<Uuid>,
    #[serde(default)]
    priority: Option<i64>,
    #[serde(default)]
    preferred_member_id: Option<Uuid>,
    #[serde(default)]
    preferred_model: Option<ModelSelection>,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ListTasksArgs {
    #[serde(default)]
    status: Option<String>,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct CancelTaskArgs {
    task_id: Uuid,
}

pub(super) async fn call_management(
    runtime: &Arc<RuntimeService>,
    session: Uuid,
    run: Uuid,
    step: &Step,
    slot: &CallSlot,
    args: Value,
) -> Result<(), RpcError> {
    let read_only_tool = TEAM_READ_NAMES.contains(&slot.name.as_str());
    let force_manual = runtime
        .lock()
        .sessions
        .get(&session)
        .is_some_and(|state| state.force_manual);
    if !step.model.capabilities.tools
        || (!read_only_tool && (force_manual || runtime.session_team_read_only(session)))
        || !runtime.db(move |store| store.team_mode(session)).await?
    {
        return runtime
            .policy_rejection(session, slot, "team_management_disabled")
            .await;
    }

    match slot.name.as_str() {
        CREATION_TOOL => call_member_create(runtime, session, run, step, slot, args).await,
        MEMBER_ARCHIVE_TOOL => call_member_archive(runtime, session, run, step, slot, args).await,
        MEMBER_LIST_TOOL => call_member_list(runtime, session, run, step, slot, args).await,
        TASK_CREATE_TOOL => call_task_create(runtime, session, run, step, slot, args).await,
        TASK_LIST_TOOL => call_task_list(runtime, session, run, step, slot, args).await,
        TASK_CANCEL_TOOL => call_task_cancel(runtime, session, run, step, slot, args).await,
        _ => {
            runtime
                .policy_rejection(session, slot, "team_tool_not_in_snapshot")
                .await
        }
    }
}

async fn call_member_create(
    runtime: &Arc<RuntimeService>,
    session: Uuid,
    run: Uuid,
    step: &Step,
    slot: &CallSlot,
    args: Value,
) -> Result<(), RpcError> {
    let Ok(member) = serde_json::from_value::<CreateMemberArgs>(args.clone()) else {
        return runtime
            .tool_rejection(session, slot, "invalid_team_member_arguments", true)
            .await;
    };
    let explicit_selection = match (member.provider_id, member.model_id) {
        (Some(provider_id), Some(model_id)) => Some(ModelSelection {
            provider_id,
            model_id,
        }),
        (None, None) => None,
        _ => {
            return runtime
                .tool_rejection(session, slot, "invalid_team_member_model_pair", true)
                .await;
        }
    };
    let effective_selection = explicit_selection.as_ref().unwrap_or(&step.model.selection);
    if let Err(error) = runtime
        .member_tool_model_with_thinking(effective_selection, member.thinking_level.as_deref())
    {
        return runtime
            .settle(
                session,
                slot,
                ToolOutcome {
                    status: "failed".into(),
                    effect: "none".into(),
                    result: json!({
                        "code": "invalid_team_member_model",
                        "message": error.message,
                        "details": error.data,
                    }),
                    artifacts: Vec::new(),
                },
                true,
                false,
            )
            .await;
    }
    runtime.wait_control(session, run, step.id).await?;
    let max_members = runtime.live_settings().max_team_members as usize;
    let hash = crate::compaction::digest(&encode(&(CREATION_TOOL, &args))?);
    runtime.append(session, "tool.intent", json!({"run_id":run,"step_id":step.id,"call_id":slot.call_id,
        "plan":{"call_id":slot.call_id,"name":CREATION_TOOL,"arguments":args,"risk":"allow","risk_reasons":["explicit session team mode"],"summary":"Create a read-only child member in this session team","plan_hash":hash},"plan_hash":hash})).await?;
    runtime.append(session, "tool.started", json!({"run_id":run,"step_id":step.id,"call_id":slot.call_id,
        "generation":runtime.generation,"plan_hash":hash,"meaning":"session-local child member creation"})).await?;
    let name = member.name;
    let context = member.context;
    let thinking_level = member.thinking_level;
    let result = super::plan_tools::guarded_data(
        runtime,
        session,
        run,
        step.id,
        slot.call_id,
        super::plan_tools::DataGuard {
            plan_hash: &hash,
            write: true,
        },
        async {
            let (saved, active_workers) = runtime
                .db(move |store| {
                    let saved = store.create_member_from_main_with_options(
                        session,
                        &name,
                        explicit_selection.as_ref(),
                        thinking_level.as_deref(),
                        &context,
                        max_members,
                    )?;
                    let active = store
                        .members(session)?
                        .into_iter()
                        .filter(|m| {
                            m.role == crate::team::MEMBER_ROLE_MEMBER
                                && m.status == crate::team::MEMBER_STATUS_ACTIVE
                        })
                        .count();
                    Ok((saved, active))
                })
                .await?;
            let _ = runtime.events.send(crate::wire::notification(
                "team.activity",
                json!({"session_id":session,"kind":"member","member_id":saved.id,"status":"created"}),
            ));
            runtime.notify_member_inbox(session);
            Ok(json!({
                "member": {
                    "id": saved.id,
                    "name": saved.name,
                    "status": saved.status,
                    "model_selection": saved.model_selection,
                    "thinking_level": saved.thinking_level,
                },
                "active_workers": active_workers,
                "max_team_members": max_members,
            }))
        },
    )
    .await;
    settle_team_result(runtime, session, slot, result, true, "team_member_rejected").await
}

async fn call_member_archive(
    runtime: &Arc<RuntimeService>,
    session: Uuid,
    run: Uuid,
    step: &Step,
    slot: &CallSlot,
    args: Value,
) -> Result<(), RpcError> {
    let Ok(req) = serde_json::from_value::<ArchiveMemberArgs>(args.clone()) else {
        return runtime
            .tool_rejection(session, slot, "invalid_team_member_archive_arguments", true)
            .await;
    };
    if req.member_id.is_nil() {
        return runtime
            .tool_rejection(session, slot, "invalid_team_member_archive_arguments", true)
            .await;
    }
    runtime.wait_control(session, run, step.id).await?;
    let max_members = runtime.live_settings().max_team_members as usize;
    let hash = crate::compaction::digest(&encode(&(MEMBER_ARCHIVE_TOOL, &args))?);
    runtime.append(session, "tool.intent", json!({"run_id":run,"step_id":step.id,"call_id":slot.call_id,
        "plan":{"call_id":slot.call_id,"name":MEMBER_ARCHIVE_TOOL,"arguments":args,"risk":"allow","risk_reasons":["explicit session team mode"],"summary":"Archive and cancel an idle child member","plan_hash":hash},"plan_hash":hash})).await?;
    runtime.append(session, "tool.started", json!({"run_id":run,"step_id":step.id,"call_id":slot.call_id,
        "generation":runtime.generation,"plan_hash":hash,"meaning":"session-local idle member archival"})).await?;
    let member_id = req.member_id;
    let result = super::plan_tools::guarded_data(
        runtime,
        session,
        run,
        step.id,
        slot.call_id,
        super::plan_tools::DataGuard {
            plan_hash: &hash,
            write: true,
        },
        async {
            let (archived, active_workers) = runtime
                .db(move |store| {
                    let archived = store.archive_idle_member_from_main(session, member_id)?;
                    let active = store
                        .members(session)?
                        .into_iter()
                        .filter(|m| {
                            m.role == crate::team::MEMBER_ROLE_MEMBER
                                && m.status == crate::team::MEMBER_STATUS_ACTIVE
                        })
                        .count();
                    Ok((archived, active))
                })
                .await?;
            let _ = runtime.events.send(crate::wire::notification(
                "team.activity",
                json!({"session_id":session,"kind":"member","member_id":archived.id,"status":"stopped"}),
            ));
            if let Some(runs) = runtime.team_member_runs.get() {
                runs.notify_changed();
            }
            runtime.notify_member_inbox(session);
            Ok(json!({
                "member": {
                    "id": archived.id,
                    "name": archived.name,
                    "status": archived.status,
                },
                "active_workers": active_workers,
                "max_team_members": max_members,
            }))
        },
    )
    .await;
    settle_team_result(
        runtime,
        session,
        slot,
        result,
        true,
        "team_member_archive_rejected",
    )
    .await
}

async fn call_member_list(
    runtime: &Arc<RuntimeService>,
    session: Uuid,
    run: Uuid,
    step: &Step,
    slot: &CallSlot,
    args: Value,
) -> Result<(), RpcError> {
    let Ok(req) = serde_json::from_value::<ListMembersArgs>(args.clone()) else {
        return runtime
            .tool_rejection(session, slot, "invalid_team_member_list_arguments", true)
            .await;
    };
    let max_members = runtime.live_settings().max_team_members as usize;
    let available_models = runtime.available_tool_models();
    let default_selection = runtime.default_selection();
    let hash = crate::compaction::digest(&encode(&(MEMBER_LIST_TOOL, &args))?);
    runtime.append(session, "tool.intent", json!({"run_id":run,"step_id":step.id,"call_id":slot.call_id,
        "plan":{"call_id":slot.call_id,"name":MEMBER_LIST_TOOL,"arguments":args,"risk":"allow","risk_reasons":["read-only team query"],"summary":"List team members and available tool-capable models","plan_hash":hash},"plan_hash":hash})).await?;
    runtime
        .append(
            session,
            "tool.started",
            json!({"run_id":run,"step_id":step.id,"call_id":slot.call_id,
        "generation":runtime.generation,"plan_hash":hash,"meaning":"read-only team member query"}),
        )
        .await?;
    let include_archived = req.include_archived;
    let result = super::plan_tools::guarded_data(
        runtime,
        session,
        run,
        step.id,
        slot.call_id,
        super::plan_tools::DataGuard {
            plan_hash: &hash,
            write: false,
        },
        async {
            let (members, busy, session_selection) = runtime
                .db(move |store| {
                    let members = store.members(session)?;
                    let busy = store.busy_member_ids(session)?;
                    let selection = store.session_metadata(session)?.selection;
                    Ok((members, busy, selection))
                })
                .await?;
            let workers: Vec<_> = members
                .into_iter()
                .filter(|m| m.role == crate::team::MEMBER_ROLE_MEMBER)
                .collect();
            let active_workers = workers
                .iter()
                .filter(|m| m.status == crate::team::MEMBER_STATUS_ACTIVE)
                .count();
            let rows: Vec<Value> = workers
                .into_iter()
                .filter(|m| include_archived || m.status == crate::team::MEMBER_STATUS_ACTIVE)
                .map(|m| {
                    let effective = m
                        .model_selection
                        .clone()
                        .or_else(|| session_selection.clone())
                        .or_else(|| default_selection.clone());
                    json!({
                        "id": m.id,
                        "name": m.name,
                        "status": m.status,
                        "busy": busy.contains(&m.id),
                        "model_selection": m.model_selection,
                        "effective_model": effective,
                        "thinking_level": m.thinking_level,
                        "context": m.context,
                    })
                })
                .collect();
            Ok(json!({
                "members": rows,
                "active_workers": active_workers,
                "max_team_members": max_members,
                "available_models": available_models,
            }))
        },
    )
    .await;
    settle_team_result(
        runtime,
        session,
        slot,
        result,
        false,
        "team_member_list_failed",
    )
    .await
}

async fn call_task_create(
    runtime: &Arc<RuntimeService>,
    session: Uuid,
    run: Uuid,
    step: &Step,
    slot: &CallSlot,
    args: Value,
) -> Result<(), RpcError> {
    let Ok(req) = serde_json::from_value::<CreateTaskArgs>(args.clone()) else {
        return runtime
            .tool_rejection(session, slot, "invalid_team_task_arguments", true)
            .await;
    };
    if let Some(model) = &req.preferred_model
        && let Err(error) = runtime.validate_selection(model)
    {
        return runtime
            .settle(
                session,
                slot,
                ToolOutcome {
                    status: "failed".into(),
                    effect: "none".into(),
                    result: json!({
                        "code": "invalid_team_task_preferred_model",
                        "message": error.message,
                        "details": error.data,
                    }),
                    artifacts: Vec::new(),
                },
                true,
                false,
            )
            .await;
    }
    runtime.wait_control(session, run, step.id).await?;
    let hash = crate::compaction::digest(&encode(&(TASK_CREATE_TOOL, &args))?);
    runtime.append(session, "tool.intent", json!({"run_id":run,"step_id":step.id,"call_id":slot.call_id,
        "plan":{"call_id":slot.call_id,"name":TASK_CREATE_TOOL,"arguments":args,"risk":"allow","risk_reasons":["explicit session team mode"],"summary":"Enqueue a task in the team queue for automatic dispatch","plan_hash":hash},"plan_hash":hash})).await?;
    runtime.append(session, "tool.started", json!({"run_id":run,"step_id":step.id,"call_id":slot.call_id,
        "generation":runtime.generation,"plan_hash":hash,"meaning":"session-local team task enqueue"})).await?;
    let save = crate::team::TaskSave {
        subject: req.subject,
        description: req.description,
        blocked_by: req.blocked_by,
        priority: req.priority,
        preferred_member_id: req.preferred_member_id,
        preferred_model: req.preferred_model,
        ..crate::team::TaskSave::default()
    };
    let result = super::plan_tools::guarded_data(
        runtime,
        session,
        run,
        step.id,
        slot.call_id,
        super::plan_tools::DataGuard {
            plan_hash: &hash,
            write: true,
        },
        async {
            let saved = runtime
                .db(move |store| store.create_task_from_main(session, &save))
                .await?;
            let _ = runtime.events.send(crate::wire::notification(
                "team.activity",
                json!({"session_id":session,"kind":"task","task_id":saved.id,"status":saved.status}),
            ));
            runtime.notify_member_inbox(session);
            Ok(json!({
                "task": {
                    "id": saved.id,
                    "subject": saved.subject,
                    "status": saved.status,
                    "blocked_by": saved.blocked_by,
                    "priority": saved.priority,
                    "preferred_member_id": saved.preferred_member_id,
                    "preferred_model": saved.preferred_model,
                    "revision": saved.revision,
                }
            }))
        },
    )
    .await;
    settle_team_result(
        runtime,
        session,
        slot,
        result,
        true,
        "team_task_create_rejected",
    )
    .await
}

async fn call_task_list(
    runtime: &Arc<RuntimeService>,
    session: Uuid,
    run: Uuid,
    step: &Step,
    slot: &CallSlot,
    args: Value,
) -> Result<(), RpcError> {
    let Ok(req) = serde_json::from_value::<ListTasksArgs>(args.clone()) else {
        return runtime
            .tool_rejection(session, slot, "invalid_team_task_list_arguments", true)
            .await;
    };
    if let Some(status) = req.status.as_deref()
        && !crate::team::valid_task_status(status)
    {
        return runtime
            .tool_rejection(session, slot, "invalid_team_task_list_arguments", true)
            .await;
    }
    let hash = crate::compaction::digest(&encode(&(TASK_LIST_TOOL, &args))?);
    runtime.append(session, "tool.intent", json!({"run_id":run,"step_id":step.id,"call_id":slot.call_id,
        "plan":{"call_id":slot.call_id,"name":TASK_LIST_TOOL,"arguments":args,"risk":"allow","risk_reasons":["read-only team query"],"summary":"List tasks in this session team queue","plan_hash":hash},"plan_hash":hash})).await?;
    runtime
        .append(
            session,
            "tool.started",
            json!({"run_id":run,"step_id":step.id,"call_id":slot.call_id,
        "generation":runtime.generation,"plan_hash":hash,"meaning":"read-only team task query"}),
        )
        .await?;
    let filter_status = req.status;
    let result = super::plan_tools::guarded_data(
        runtime,
        session,
        run,
        step.id,
        slot.call_id,
        super::plan_tools::DataGuard {
            plan_hash: &hash,
            write: false,
        },
        async {
            let tasks = runtime.db(move |store| store.tasks(session)).await?;
            let rows: Vec<Value> = tasks
                .into_iter()
                .filter(|task| {
                    filter_status
                        .as_deref()
                        .is_none_or(|wanted| task.status == wanted)
                })
                .map(|task| {
                    json!({
                        "id": task.id,
                        "subject": task.subject,
                        "status": task.status,
                        "owner_member_id": task.owner_member_id,
                        "blocked_by": task.blocked_by,
                        "priority": task.priority,
                        "preferred_member_id": task.preferred_member_id,
                        "preferred_model": task.preferred_model,
                        "revision": task.revision,
                    })
                })
                .collect();
            Ok(json!({"tasks": rows}))
        },
    )
    .await;
    settle_team_result(
        runtime,
        session,
        slot,
        result,
        false,
        "team_task_list_failed",
    )
    .await
}

async fn call_task_cancel(
    runtime: &Arc<RuntimeService>,
    session: Uuid,
    run: Uuid,
    step: &Step,
    slot: &CallSlot,
    args: Value,
) -> Result<(), RpcError> {
    let Ok(req) = serde_json::from_value::<CancelTaskArgs>(args.clone()) else {
        return runtime
            .tool_rejection(session, slot, "invalid_team_task_cancel_arguments", true)
            .await;
    };
    if req.task_id.is_nil() {
        return runtime
            .tool_rejection(session, slot, "invalid_team_task_cancel_arguments", true)
            .await;
    }
    runtime.wait_control(session, run, step.id).await?;
    let hash = crate::compaction::digest(&encode(&(TASK_CANCEL_TOOL, &args))?);
    runtime.append(session, "tool.intent", json!({"run_id":run,"step_id":step.id,"call_id":slot.call_id,
        "plan":{"call_id":slot.call_id,"name":TASK_CANCEL_TOOL,"arguments":args,"risk":"allow","risk_reasons":["explicit session team mode"],"summary":"Cancel a pending or blocked task in the team queue","plan_hash":hash},"plan_hash":hash})).await?;
    runtime.append(session, "tool.started", json!({"run_id":run,"step_id":step.id,"call_id":slot.call_id,
        "generation":runtime.generation,"plan_hash":hash,"meaning":"session-local team task cancel"})).await?;
    let task_id = req.task_id;
    let result = super::plan_tools::guarded_data(
        runtime,
        session,
        run,
        step.id,
        slot.call_id,
        super::plan_tools::DataGuard {
            plan_hash: &hash,
            write: true,
        },
        async {
            let cancelled = runtime
                .db(move |store| store.cancel_task_from_main(session, task_id))
                .await?;
            let _ = runtime.events.send(crate::wire::notification(
                "team.activity",
                json!({"session_id":session,"kind":"task","task_id":cancelled.id,"status":"cancelled"}),
            ));
            if let Some(runs) = runtime.team_member_runs.get() {
                runs.notify_changed();
            }
            runtime.notify_member_inbox(session);
            Ok(json!({
                "task": {
                    "id": cancelled.id,
                    "subject": cancelled.subject,
                    "status": cancelled.status,
                    "revision": cancelled.revision,
                }
            }))
        },
    )
    .await;
    settle_team_result(
        runtime,
        session,
        slot,
        result,
        true,
        "team_task_cancel_rejected",
    )
    .await
}

async fn settle_team_result(
    runtime: &Arc<RuntimeService>,
    session: Uuid,
    slot: &CallSlot,
    result: Result<Result<Value, RpcError>, ToolOutcome>,
    write: bool,
    reject_code: &str,
) -> Result<(), RpcError> {
    let (outcome, format_error) = match result {
        Err(outcome) => (outcome, false),
        Ok(Ok(result)) => (
            ToolOutcome {
                status: "completed".into(),
                effect: if write { "write" } else { "none" }.into(),
                result,
                artifacts: Vec::new(),
            },
            false,
        ),
        Ok(Err(error)) => {
            let uncertain = write && error.code == STORAGE_ERROR;
            let code = error
                .data
                .as_ref()
                .and_then(|d| d.get("code"))
                .and_then(Value::as_str)
                .unwrap_or(if uncertain {
                    "team_storage_uncertain"
                } else {
                    reject_code
                });
            (
                ToolOutcome {
                    status: if uncertain { "unknown" } else { "failed" }.into(),
                    effect: if uncertain { "unknown" } else { "none" }.into(),
                    result: json!({"code": code, "message": error.message, "details": error.data}),
                    artifacts: Vec::new(),
                },
                error.code == -32602,
            )
        }
    };
    let failed = outcome.status == "failed";
    runtime
        .settle(session, slot, outcome, failed, format_error)
        .await
}

impl RuntimeService {
    pub(crate) fn install_team_member_runs(&self, runs: Arc<ActiveRunRegistry>) {
        let _ = self.team_member_runs.set(runs);
    }

    pub(crate) fn set_team_mode_without_runtime(
        store: &mut Storage,
        session: Uuid,
        enabled: bool,
    ) -> Result<Value, RpcError> {
        let previous = store.team_mode(session)?;
        if previous != enabled {
            let history = all_events(store, session)?;
            if let Some((snapshot, _)) = protected_main_snapshot(store, &history, |_| true)? {
                let tools = super::tool_description::frozen_tools(store, snapshot)?;
                if frozen_team_tool(&tools, CREATION_TOOL).is_some() != enabled {
                    return Err(protected_team_change());
                }
            }
            store.set_team_mode(session, enabled)?;
        }
        Ok(json!({"session_id":session,"enabled":enabled,
            "changed":previous != enabled,"notice_queued":false}))
    }

    pub(crate) async fn set_session_team_mode(
        self: &Arc<Self>,
        session: Uuid,
        enabled: bool,
    ) -> Result<Value, RpcError> {
        let operation = Uuid::new_v4();
        let guard = self
            .begin_live_settings(session, operation)
            .await
            .map_err(|error| {
                if error.code == crate::wire::BUSY {
                    error.with_data(json!({"code":"team_mode_busy"}))
                } else {
                    error
                }
            })?;
        let registry = self.registry();
        let default = self.default_selection();
        let runtime = self.clone();
        let decision = self
            .db(move |store| {
                let metadata = store.session_metadata(session)?;
                if metadata.lifecycle != SessionLifecycle::Active {
                    return Err(problem("session is not active"));
                }
                let history = all_events(store, session)?;
                let previous = store.team_mode_from_history(session, &history)?;
                if previous == enabled {
                    return Ok((None, guard));
                }
                let model =
                    metadata
                        .selection
                        .as_ref()
                        .or(default.as_ref())
                        .and_then(|selection| {
                            registry
                                .catalog()
                                .resolve_with_thinking(
                                    selection,
                                    metadata.thinking_level.as_deref(),
                                )
                                .ok()
                        });
                let (running, frozen) = runtime.frozen_session_model(session);
                if frozen.as_ref().is_some_and(|model| {
                    model.capabilities.tools
                        && crate::providers::continuation::enabled(&model.config)
                        && !dynamic_team_tools(&model.config)
                }) {
                    // The carrier may not exist yet. Do not change the schema a
                    // strict in-flight request can still bind to its response.
                    return Err(protected_team_change());
                }
                let protected = protected_main_snapshot(store, &history, |_| true)?;
                // While running, the full next registry (or the provider's dynamic
                // tool update) is the signal. A chat message here could land inside
                // an outstanding request's prefix or split a tool-call/result pair.
                let tool_changed = running.is_none()
                    && !runtime.session_team_read_only(session)
                    && model.as_ref().is_some_and(|model| model.capabilities.tools);
                // A read-only team batch can be followed by real user input that unlocks tools.
                // Protect that next writable request even when this toggle has no immediate delta.
                let may_expose_tools = model.as_ref().is_none_or(|model| model.capabilities.tools);
                if may_expose_tools && let Some((snapshot, message)) = protected {
                    let tools = super::tool_description::frozen_tools(store, snapshot)?;
                    let offered = frozen_team_tool(&tools, CREATION_TOOL).is_some();
                    if enabled != offered
                        && !model.as_ref().is_some_and(|model| {
                            dynamic_team_tools(&model.config)
                            && crate::providers::responses::continuation::has_dynamic_tool_anchor(
                                &message,
                            )
                            && crate::providers::continuation::validate_config(
                                &message,
                                &model.config,
                            )
                            .is_ok()
                        })
                    {
                        return Err(protected_team_change());
                    }
                }
                let at = now();
                let payload =
                    crate::team::mode_change_payload(previous, enabled, tool_changed, &at)?;
                let outcome = store.append(EventDraft {
                    event_id: operation,
                    session_id: session,
                    kind: crate::team::MODE_EVENT.into(),
                    created_at: at,
                    payload,
                });
                Ok((Some((outcome, tool_changed)), guard))
            })
            .await;
        let result = decision.and_then(|(outcome, guard)| {
            let (changed, notice_queued) = match outcome {
                Some((AppendOutcome::Committed(event), tool_changed)) => {
                    self.emit("session.event", json!({"session_id":session,"event":event}));
                    (true, tool_changed)
                }
                Some((AppendOutcome::RejectedBeforeWrite(error), _)) => return Err(error),
                Some((AppendOutcome::Indeterminate { error, .. }, _)) => {
                    self.poison();
                    return Err(error);
                }
                None => (false, false),
            };
            drop(guard);
            Ok(json!({"session_id":session,"enabled":enabled,"changed":changed,"notice_queued":notice_queued}))
        });
        // A real input can have queued while the management lease blocked its kick.
        // The mode event itself is not an input and cannot open a model turn.
        if matches!(
            self.db(move |store| store.has_pending_inputs(session))
                .await,
            Ok(true)
        ) {
            self.kick(session);
        }
        result
    }

    /// Sample creation, the anchored help entry, and leader communication from
    /// the same verified mode under one storage lock.
    pub(super) async fn team_prefix(
        &self,
        session: Uuid,
        config: &ProviderConfig,
        read_only: bool,
    ) -> Result<(bool, bool, bool), RpcError> {
        let dispatch = self
            .team_coordinator
            .get()
            .and_then(std::sync::Weak::upgrade)
            .is_some_and(|coordinator| coordinator.is_dispatch_ready());
        if read_only && !dispatch {
            return Ok((false, false, false));
        }

        if !crate::providers::continuation::enabled(config) {
            let mode = self.db(move |store| store.team_mode(session)).await?;
            let creation = mode && !read_only;
            return Ok((creation, creation, dispatch && mode));
        }

        let dynamic = dynamic_team_tools(config);
        self.db(move |store| {
            let history = all_events(store, session)?;
            let mode = store.team_mode_from_history(session, &history)?;
            let creation = mode && !read_only;
            let help = if dynamic && !read_only {
                // A dynamic route may change tools, but its existing help enum
                // stays anchored even after team mode has been disabled.
                if let Some((snapshot, _)) = protected_main_snapshot(store, &history, |snapshot| {
                    snapshot.payload["tool_name_mapping"]["help"] == "help"
                })? {
                    let tools = super::tool_description::frozen_tools(store, snapshot)?;
                    frozen_team_tool(&tools, "help")
                        .and_then(|index| tools[index].pointer(TEAM_HELP_ENUM))
                        .and_then(Value::as_array)
                        .is_some_and(|names| {
                            names.iter().any(|wire| {
                                wire.as_str()
                                    .is_some_and(|name| core_tool_name(name) == CREATION_TOOL)
                            })
                        })
                } else {
                    false
                }
            } else {
                creation
            };
            let mut communication = dispatch && mode;
            if communication
                && !dynamic
                && let Some((snapshot, _)) = protected_main_snapshot(store, &history, |_| true)?
            {
                let tools = super::tool_description::frozen_tools(store, snapshot)?;
                communication = super::team_messaging::LEADER_NAMES
                    .iter()
                    .all(|name| frozen_team_tool(&tools, name).is_some());
            }
            Ok((creation, help, communication))
        })
        .await
    }

    /// One session-accounted provider attempt, sharing the invocation's
    /// cancellation token so stop/shutdown can abort without writing a second
    /// terminal state.
    pub async fn member_turn_with_cancel(
        &self,
        session: Uuid,
        run: Uuid,
        selection: &ModelSelection,
        messages: &[Value],
        cancel: CancellationToken,
    ) -> Result<(ModelSelection, Completion), RpcError> {
        self.member_turn_with_model(session, run, messages, cancel, || {
            self.registry().resolve(selection)
        })
        .await
    }

    pub(super) async fn member_turn_with_model(
        &self,
        session: Uuid,
        run: Uuid,
        messages: &[Value],
        cancel: CancellationToken,
        resolve_model: impl FnOnce() -> Result<ActiveModel, RpcError>,
    ) -> Result<(ModelSelection, Completion), RpcError> {
        if self.closing.load(Ordering::SeqCst) || self.is_poisoned() {
            return Err(RpcError::new(
                NOT_READY,
                "runtime is closing or requires recovery",
            ));
        }
        self.ensure_history_dependencies(session).await?;
        if !self.member_history_allowed(session) {
            return Err(problem("member history requires separate authority"));
        }
        let model =
            super::team_tools::member_history_compatible_model(resolve_model()?, messages, false)?;
        let body = chat::build_request(&model.config, messages, &[]).map_err(|error| {
            RpcError::new(CONFLICT, "member request configuration is unsupported").with_data(
                json!({
                    "kind": error.kind(),
                    "code": error.code(),
                }),
            )
        })?;
        let request_id = Uuid::new_v4();
        if cancel.is_cancelled() {
            return Err(problem("member invocation stopped"));
        }
        self.admit_budget(session, run, request_id, "member", &model, &body)
            .await?;
        if cancel.is_cancelled() || !self.member_send_allowed(session) {
            self.settle_budget(session, request_id, "not_sent", None)
                .await?;
            return Err(problem("member invocation stopped"));
        }
        // No retry loop: one member invocation is exactly one HTTP attempt.
        let admission = || {
            if cancel.is_cancelled()
                || !self.member_send_allowed(session)
                || !self.member_history_allowed(session)
            {
                return Err(chat::ProviderError::admission_refused());
            }
            Ok(())
        };
        let result = model
            .client
            .complete_with_admission(body, cancel.clone(), None, Some(&admission))
            .await;
        self.settle_budget(
            session,
            request_id,
            if result.is_ok() {
                "completed"
            } else if result
                .as_ref()
                .err()
                .is_some_and(|error| error.code() == "model_admission_refused")
            {
                "not_sent"
            } else {
                "failed"
            },
            result.as_ref().ok().and_then(|c| c.usage.clone()),
        )
        .await?;
        let completion = result.map_err(|error| {
            RpcError::new(NOT_READY, "member provider invocation failed").with_data(json!({
                "kind": error.kind(),
                "code": error.code(),
                "http_status": error.http_status(),
            }))
        })?;
        Ok((model.selection.clone(), completion))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn archiving_idle_member_frees_quota_and_name_while_rejecting_busy() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let mut store = Storage::open(&temp.path().join("data"), &workspace).unwrap();
        let session = store
            .create_session(Uuid::new_v4(), "team quota")
            .unwrap()
            .id;
        store.set_team_mode(session, true).unwrap();
        let selection = ModelSelection {
            provider_id: "mock".into(),
            model_id: "mock-fast".into(),
        };
        let first = store
            .create_member_from_main_with_options(
                session,
                "analyst",
                Some(&selection),
                Some("high"),
                "read code",
                1,
            )
            .unwrap();
        assert_eq!(first.thinking_level.as_deref(), Some("high"));

        // Quota of 1 active worker rejects a second active worker.
        let err = store
            .create_member_from_main_with_options(session, "reviewer", None, None, "", 1)
            .unwrap_err();
        assert_eq!(err.code, crate::wire::CONFLICT);

        // Busy member cannot be archived.
        let run = Uuid::new_v4();
        store
            .start_member_run_with_id(
                session,
                run,
                first.id,
                Some(&selection),
                "inspect",
                None,
                None,
            )
            .unwrap();
        let busy_err = store
            .archive_idle_member_from_main(session, first.id)
            .unwrap_err();
        assert_eq!(
            busy_err
                .data
                .as_ref()
                .and_then(|d| d.get("code"))
                .and_then(Value::as_str),
            Some("team_member_busy")
        );

        // Once run finishes, idle member archives cleanly, freeing both quota and name.
        store
            .complete_member_run(session, run, first.id, "done", "stop", None)
            .unwrap();
        let archived = store
            .archive_idle_member_from_main(session, first.id)
            .unwrap();
        assert_eq!(archived.status, crate::team::MEMBER_STATUS_STOPPED);

        let reused = store
            .create_member_from_main_with_options(session, "analyst", None, None, "round 2", 1)
            .unwrap();
        assert_ne!(reused.id, first.id);
        assert_eq!(reused.name, "analyst");
        assert_eq!(reused.status, crate::team::MEMBER_STATUS_ACTIVE);
    }

    #[test]
    fn creation_definition_omits_legacy_task_and_exposes_model_and_thinking() {
        let def = creation_definition();
        let props = def["function"]["parameters"]["properties"]
            .as_object()
            .unwrap();
        assert!(!props.contains_key("task"));
        assert!(props.contains_key("provider_id"));
        assert!(props.contains_key("model_id"));
        assert!(props.contains_key("thinking_level"));
    }
}
