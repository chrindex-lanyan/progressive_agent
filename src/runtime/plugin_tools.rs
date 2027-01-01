//! Core Adaptor API bridge exposing enabled `kind == "tool"` plugin tools to the main model.
use super::approval::{ApprovalOutcome, ApprovalRoute, tool_source_value};
use super::*;
use crate::permission::PermissionMode;
use crate::runtime::plan_tools::plan_hash;
use crate::tools::ToolOutcome;

fn loopback_navigation(args: &Value) -> bool {
    args["action"] == "navigate"
        && args["url"]
            .as_str()
            .and_then(|raw| reqwest::Url::parse(raw).ok())
            .is_some_and(|url| {
                matches!(url.scheme(), "http" | "https")
                    && matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"))
            })
}

impl RuntimeService {
    pub(crate) fn browser_proxy(&self, args: &Value) -> Result<Value, RpcError> {
        let url = args["url"]
            .as_str()
            .and_then(|raw| reqwest::Url::parse(raw).ok())
            .ok_or_else(|| RpcError::invalid_params("invalid browser URL"))?;
        self.proxy_routes()
            .browser(&url)
            .map(|proxy| json!(proxy))
            .map_err(|code| RpcError::new(crate::wire::NOT_READY, code))
    }

    fn browser_connection_error(&self, args: &Value) -> Option<&'static str> {
        if !loopback_navigation(args) {
            return None;
        }
        self.backend.remote_unavailability().map(|code| match code {
            "remote_disconnected" => "browser_ssh_disconnected",
            other => other,
        })
    }

    // Resolve only after approval. The original origin remains the grant key,
    // and the private route never enters the model's arguments or journal.
    pub(crate) async fn browser_route(
        &self,
        args: &Value,
    ) -> Result<Option<pa_plugin_protocol::workspace::BrowserBridge>, RpcError> {
        if self.backend.location().local_root().is_some() || !loopback_navigation(args) {
            return Ok(None);
        }
        if let Some(code) = self.browser_connection_error(args) {
            return Err(RpcError::new(crate::wire::NOT_READY, code));
        }
        self.backend.browser_bridge().await.map(Some).map_err(|_| {
            // A failed bridge RPC may itself be the first sign of a lost session.
            let code = self
                .browser_connection_error(args)
                .unwrap_or("browser_forward_unavailable");
            RpcError::new(crate::wire::NOT_READY, code)
        })
    }
}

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
                    | "browser_proxy_unsupported"
                    | "browser_proxy_failed"
                    | "browser_forward_unavailable"
                    | "browser_forward_denied"
                    | "browser_remote_unreachable"
                    | "browser_ssh_disconnected"
                    | "remote_connecting"
                    | "remote_helper_missing"
                    | "remote_helper_version_mismatch"
                    | "browser_connection_refused"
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
        if let Some(code) = runtime.browser_connection_error(&args) {
            return runtime.tool_rejection(session, slot, code, false).await;
        }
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
    let token = runtime.token(session, run)?;
    let invoke_res = async {
        let mut args = args;
        let mut tool_context = json!({"session_id":session});
        if browser {
            tool_context["webui_port"] = json!(runtime.webui_port.load(Ordering::Relaxed));
            if let Some(route) = runtime.browser_route(&args).await? {
                tool_context["ssh_bridge"] = json!(route);
                args["action"] = json!("navigate_ssh");
            } else if args["action"] == "navigate" {
                tool_context["browser_proxy"] = runtime.browser_proxy(&args)?;
            }
        }
        supervisor
            .invoke_tool_with_context(
                &slot.name,
                args,
                workspace_dir.as_deref(),
                tool_context,
                token,
            )
            .await
    }
    .await;
    let outcome = match invoke_res {
        Ok((result, artifacts)) => ToolOutcome {
            status: "completed".into(),
            effect: if read_only { "read" } else { "write" }.into(),
            result,
            artifacts,
        },
        Err(error) => {
            let mut result = json!({
                "code": "plugin_tool_failed",
                "rpc_code": error.code,
                "message": error.message,
                "plugin_id": meta.plugin_id,
                "tool": meta.tool_name,
            });
            if browser && let Some(hint) = browser_recovery_hint(&error.message) {
                result["hint"] = json!(hint);
            }
            ToolOutcome {
                status: "failed".into(),
                effect: failure_effect(read_only, browser, &error.message).into(),
                result,
                artifacts: Vec::new(),
            }
        }
    };
    let failed = outcome.status == "failed";
    runtime.settle(session, slot, outcome, failed, false).await
}

fn browser_recovery_hint(code: &str) -> Option<&'static str> {
    match code {
        "browser_remote_unreachable" => Some(
            "Check the service and port on the SSH host. A sandboxed server with private loopback cannot be previewed. For a new preview job use job_start with top-level escalate=\"network\" and justification. Check existing jobs first.",
        ),
        "browser_forward_denied" => Some(
            "The SSH server denied forwarding. Ask the user to check SSH forwarding permissions. Do not restart the service or retry unchanged.",
        ),
        _ => crate::workspace_backend::remote_recovery_hint(code),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_recovery_separates_service_network_and_ssh_errors() {
        let service = browser_recovery_hint("browser_remote_unreachable").unwrap();
        assert!(service.contains("job_start") && service.contains("escalate=\"network\""));
        let denied = browser_recovery_hint("browser_forward_denied").unwrap();
        assert!(denied.contains("forwarding") && !denied.contains("escalate"));
        let offline = browser_recovery_hint("browser_ssh_disconnected").unwrap();
        assert!(offline.contains("reconnect") && !offline.contains("escalate"));
    }

    #[test]
    fn only_explicit_browser_loopback_navigation_needs_an_ssh_route() {
        for url in [
            "http://localhost:3000/",
            "http://127.0.0.1:18080/",
            "https://[::1]/",
        ] {
            assert!(loopback_navigation(&json!({"action":"navigate","url":url})));
            assert!(!loopback_navigation(&json!({"action":"click","url":url})));
        }
        for url in [
            "http://localhost.example/",
            "https://example.org/",
            "file:///tmp/a",
        ] {
            assert!(!loopback_navigation(
                &json!({"action":"navigate","url":url})
            ));
        }
    }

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
            "browser_connection_refused",
            "browser_forward_unavailable",
            "browser_forward_denied",
            "browser_remote_unreachable",
            "browser_ssh_disconnected",
            "remote_connecting",
            "remote_helper_missing",
            "remote_helper_version_mismatch",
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
