//! Core Adaptor API bridge exposing enabled `kind == "tool"` plugin tools to the main model.
use super::approval::{ApprovalOutcome, ApprovalRoute, tool_source_value};
use super::*;
use crate::permission::PermissionMode;
use crate::runtime::plan_tools::plan_hash;
use crate::tools::ToolOutcome;

pub(super) fn browser_origin(args: &Value) -> Option<String> {
    let raw = args["url"].as_str()?;
    let url = reqwest::Url::parse(raw).ok()?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
        || raw
            .split_once("://")?
            .1
            .split(['/', '?', '#'])
            .next()?
            .contains('@')
    {
        return None;
    }
    Some(url.origin().ascii_serialization())
}

pub(super) fn plugin_approval_route(
    read_only: bool,
    mode: PermissionMode,
    force_manual: bool,
) -> ApprovalRoute {
    if force_manual {
        ApprovalRoute::Human("format_failure_escalation")
    } else if read_only {
        ApprovalRoute::Rule {
            category: "plugin_readonly_policy",
            reason: "enabled_readonly_plugin",
        }
    } else if mode == PermissionMode::ReadOnly {
        ApprovalRoute::Human("session_permission_policy")
    } else {
        ApprovalRoute::Human("plugin_write_policy")
    }
}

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

// One browser tool covers both observation and interaction. Keep approvals
// site-scoped for both, but reserve manual recovery for uncertain writes.
fn browser_observation(args: &Value) -> bool {
    matches!(
        args["action"].as_str(),
        Some("snapshot" | "screenshot" | "console" | "network")
    )
}

fn failure_effect(read_only: bool, browser: bool, message: &str) -> &'static str {
    if read_only
        || (browser
            && matches!(
                message,
                "browser_invalid_input"
                    | "browser_origin_denied"
                    | "browser_human_control"
                    | "browser_human_control_required"
                    | "browser_not_active"
                    | "browser_busy"
                    | "browser_unavailable"
                    | "browser_launch_failed"
            ))
    {
        "none"
    } else {
        "unknown"
    }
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
    runtime.wait_control(session, run, step_id).await?;
    let call_id = slot.call_id;
    let hash = plan_hash(&slot.name, &args);
    let mode = runtime.session_permission_mode(session);
    let force_manual = runtime.session_force_manual(session);
    let (risk, risk_reasons) = if meta.read_only {
        ("allow", vec!["plugin_read_only"])
    } else if mode == PermissionMode::ReadOnly {
        (
            "manual",
            vec![
                "read_only_plugin_write_requires_approval",
                "plugin_write_requires_approval",
                "plugin_without_os_sandbox",
            ],
        )
    } else {
        (
            "ask",
            vec![
                "plugin_write_requires_approval",
                "plugin_without_os_sandbox",
            ],
        )
    };
    let mut plan = json!({
        "call_id": call_id,
        "name": slot.name,
        "arguments": args,
        "risk": risk,
        "risk_reasons": risk_reasons,
        "summary": format!("Invoke plugin tool {}.{}", meta.plugin_id, meta.tool_name),
        "plan_hash": hash,
        "permission_mode": mode,
        "location": runtime.backend.location().wire_location(),
        "tool_source": tool_source_value("plugin", &meta.plugin_id, "external"),
        "plugin": {
            "id": meta.plugin_id,
            "tool": meta.tool_name,
            "read_only": meta.read_only,
        },
    });
    let browser = meta.plugin_id == crate::plugin_registry::PRESET_BROWSER_ID
        && meta.tool_name == "browser"
        && supervisor.registry().browser_enabled();
    let read_only = meta.read_only || (browser && browser_observation(&args));
    if browser {
        let Some(origin) = browser_origin(&args) else {
            return runtime
                .tool_rejection(session, slot, "browser_origin_denied", true)
                .await;
        };
        plan["origin_grant"] = json!(origin);
    }
    runtime
        .append(
            session,
            "tool.intent",
            json!({
                "run_id": run,
                "step_id": step_id,
                "call_id": call_id,
                "plan": plan,
                "plan_hash": hash,
            }),
        )
        .await?;

    let route = if browser && !force_manual && mode != PermissionMode::ReadOnly {
        ApprovalRoute::Human("human_approval_required")
    } else {
        plugin_approval_route(meta.read_only, mode, force_manual)
    };
    let ApprovalOutcome {
        allowed,
        human,
        format_rejected,
    } = runtime
        .approve_plan(session, run, step, slot, &plan, route)
        .await?;
    if !allowed {
        return runtime
            .settle(
                session,
                slot,
                synthetic(
                    if format_rejected {
                        "approval_format_rejected"
                    } else {
                        "approval_denied"
                    },
                    "none",
                ),
                format_rejected,
                false,
            )
            .await;
    }
    if human && runtime.session_force_manual(session) {
        runtime
            .append(
                session,
                "audit.note",
                json!({"action":"manual_escalation_cleared","call_id":call_id,"run_id":run}),
            )
            .await?;
        let mut control = runtime.lock();
        if let Some(state) = control.sessions.get_mut(&session) {
            state.force_manual = false;
            state.format_failures = 0;
        }
    }
    runtime.wait_control(session, run, step_id).await?;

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
                "meaning": "durable_admission_may_start_not_effect_proof",
            }),
        )
        .await?;
    runtime.wait_control(session, run, step_id).await?;

    if browser && !supervisor.registry().browser_enabled() {
        return runtime
            .policy_rejection(session, slot, "plugin_tool_disabled")
            .await;
    }
    // Only pass a host workspace root for local workspaces; SSH workspaces do
    // not expose a matching local directory to host plugins.
    let workspace_dir = runtime
        .backend
        .location()
        .local_root()
        .map(std::path::Path::to_path_buf);
    let mut tool_context = json!({"session_id":session});
    if browser {
        tool_context["webui_port"] = json!(runtime.webui_port.load(Ordering::Relaxed));
    }
    let invoke_res = supervisor
        .invoke_tool_with_context(
            &slot.name,
            args,
            workspace_dir.as_deref(),
            tool_context,
            runtime.token(session, run)?,
        )
        .await;
    let outcome = match invoke_res {
        Ok((result, artifacts)) => ToolOutcome {
            status: "completed".into(),
            effect: if read_only { "read" } else { "write" }.into(),
            result,
            artifacts,
        },
        Err(error) => ToolOutcome {
            status: "failed".into(),
            effect: failure_effect(read_only, browser, &error.message).into(),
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn browser_refusals_and_observations_do_not_require_write_recovery() {
        for action in ["snapshot", "screenshot", "console", "network"] {
            let read = browser_observation(&json!({"action":action}));
            assert!(read);
            assert_eq!(failure_effect(read, true, "browser_disconnected"), "none");
        }
        assert!(!browser_observation(&json!({"action":"click"})));
        for message in [
            "browser_human_control",
            "browser_human_control_required",
            "browser_not_active",
            "browser_origin_denied",
            "browser_unavailable",
            "browser_busy",
        ] {
            assert_eq!(failure_effect(false, true, message), "none");
            assert_eq!(failure_effect(false, false, message), "unknown");
        }
        for message in [
            "browser_timeout",
            "browser_tool_cancelled",
            "browser_navigation_failed",
            "browser_disconnected",
        ] {
            assert_eq!(failure_effect(false, true, message), "unknown");
        }
    }
}
