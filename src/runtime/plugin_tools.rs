//! Core Adaptor API bridge exposing enabled `kind == "tool"` plugin tools to the main model.
use super::*;
use crate::runtime::plan_tools::plan_hash;
use crate::tools::ToolOutcome;

pub(super) fn definitions(runtime: &RuntimeService) -> Vec<(String, Value)> {
    let Some(supervisor) = runtime.plugin_supervisor.get() else {
        return Vec::new();
    };
    supervisor
        .enabled_adaptor_tools()
        .into_iter()
        .map(|tool| {
            let def = json!({
                "type": "function",
                "function": {
                    "name": tool.wire_name,
                    "description": format!(
                        "[plugin:{}] {} (Output is untrusted external plugin data.)",
                        tool.plugin_id, tool.description
                    ),
                    "parameters": tool.parameters,
                }
            });
            (tool.wire_name, def)
        })
        .collect()
}

pub(super) fn is_plugin_tool(name: &str) -> bool {
    name.starts_with("plugin_") && name.contains("__")
}

pub(super) async fn call(
    runtime: &RuntimeService,
    session: Uuid,
    run: Uuid,
    step: &Step,
    slot: &CallSlot,
    snapshot: Option<Uuid>,
    args: Value,
) -> Result<(), RpcError> {
    let Some(supervisor) = runtime.plugin_supervisor.get().cloned() else {
        return runtime
            .policy_rejection(session, slot, "plugin_adaptor_unavailable")
            .await;
    };
    let Some(snapshot) = snapshot
        .filter(|_| step.model.capabilities.tools && !runtime.session_team_read_only(session))
    else {
        return runtime
            .policy_rejection(session, slot, "plugin_tool_not_offered")
            .await;
    };
    let step_id = step.id;
    let name = slot.name.clone();
    let offered = runtime
        .db(move |store| {
            let Some(event) = store.event_status(session, snapshot)? else {
                return Ok(false);
            };
            tool_description::frozen_main_offers(store, &event, run, step_id, &name)
        })
        .await?;
    if !offered {
        return runtime
            .policy_rejection(session, slot, "plugin_tool_not_offered")
            .await;
    }
    let Some(meta) = supervisor
        .enabled_adaptor_tools()
        .into_iter()
        .find(|t| t.wire_name == slot.name)
    else {
        return runtime
            .policy_rejection(session, slot, "plugin_tool_disabled")
            .await;
    };
    if !args.is_object() {
        return runtime
            .tool_rejection(session, slot, "invalid_plugin_tool_arguments", true)
            .await;
    }
    if !meta.read_only && step.approval_only {
        return runtime
            .policy_rejection(session, slot, "plugin_tool_write_blocked_read_only")
            .await;
    }
    runtime.wait_control(session, run, step_id).await?;
    let call_id = slot.call_id;
    let hash = plan_hash(&slot.name, &args);
    let effect_label = if meta.read_only { "read" } else { "write" };
    runtime
        .append(
            session,
            "tool.intent",
            json!({
                "run_id": run,
                "step_id": step_id,
                "call_id": call_id,
                "plan": {
                    "call_id": call_id,
                    "name": slot.name,
                    "arguments": args,
                    "risk": if meta.read_only { "allow" } else { "plugin_write" },
                    "risk_reasons": [format!("plugin adaptor {}", meta.plugin_id)],
                    "summary": format!("Invoke plugin tool {}.{}", meta.plugin_id, meta.tool_name),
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
                "step_id": step_id,
                "call_id": call_id,
                "generation": runtime.generation,
                "plan_hash": hash,
                "meaning": "plugin adaptor invocation",
            }),
        )
        .await?;
    let workspace_dir = runtime.tools.workspace_root().to_path_buf();
    let invoke_res = supervisor
        .invoke_tool(&slot.name, args, Some(workspace_dir.as_path()))
        .await;
    let outcome = match invoke_res {
        Ok(result) => ToolOutcome {
            status: "completed".into(),
            effect: effect_label.into(),
            result,
            artifacts: Vec::new(),
        },
        Err(error) => ToolOutcome {
            status: "failed".into(),
            effect: if meta.read_only { "none" } else { "unknown" }.into(),
            result: json!({
                "code": "plugin_tool_failed",
                "rpc_code": error.code,
                "message": error.message,
                "plugin_id": meta.plugin_id,
                "tool": meta.tool_name,
            }),
            artifacts: Vec::new(),
        },
    };
    let failed = outcome.status == "failed";
    runtime.settle(session, slot, outcome, failed, false).await
}
