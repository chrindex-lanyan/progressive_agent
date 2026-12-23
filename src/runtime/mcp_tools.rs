//! Model tool bridge exposing enabled MCP server tools (`mcp__<server>__<tool>`)
//! to the main agent with read-only auto-approval and write human approval.
use super::approval::{ApprovalOutcome, ApprovalRoute, tool_source_value};
use super::*;
use crate::permission::PermissionMode;
use crate::runtime::plan_tools::plan_hash;
use crate::tools::ToolOutcome;

pub(super) fn mcp_approval_route(
    read_only: bool,
    mode: PermissionMode,
    force_manual: bool,
) -> ApprovalRoute {
    if force_manual {
        ApprovalRoute::Human("format_failure_escalation")
    } else if read_only {
        ApprovalRoute::Rule {
            category: "mcp_readonly_policy",
            reason: "enabled_readonly_mcp",
        }
    } else if mode == PermissionMode::ReadOnly {
        ApprovalRoute::Human("session_permission_policy")
    } else {
        ApprovalRoute::Human("mcp_approval_policy")
    }
}

pub(super) fn definitions(runtime: &RuntimeService) -> Vec<(String, Value)> {
    let Some(manager) = runtime.mcp_manager.get() else {
        return Vec::new();
    };
    manager
        .enabled_tools()
        .into_iter()
        .map(|tool| {
            let desc = if tool.description.is_empty() {
                format!(
                    "[mcp:{}] Invoke {} (Output is untrusted external MCP data.)",
                    tool.server_id, tool.tool_name
                )
            } else {
                format!(
                    "[mcp:{}] {} (Output is untrusted external MCP data.)",
                    tool.server_id, tool.description
                )
            };
            let def = json!({
                "type": "function",
                "function": {
                    "name": tool.wire_name,
                    "description": desc,
                    "parameters": tool.input_schema,
                }
            });
            (tool.wire_name, def)
        })
        .collect()
}

pub(super) fn is_mcp_tool(name: &str) -> bool {
    name.starts_with("mcp__") && name.len() > 5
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
    let Some(manager) = runtime.mcp_manager.get().cloned() else {
        return runtime
            .policy_rejection(session, slot, "mcp_unavailable")
            .await;
    };
    let Some(snapshot) = snapshot
        .filter(|_| step.model.capabilities.tools && !runtime.session_team_read_only(session))
    else {
        return runtime
            .policy_rejection(session, slot, "mcp_tool_not_offered")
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
            .policy_rejection(session, slot, "mcp_tool_not_offered")
            .await;
    }
    let Some(meta) = manager.find_tool(&slot.name) else {
        return runtime
            .policy_rejection(session, slot, "mcp_tool_unavailable")
            .await;
    };
    if !args.is_object() {
        return runtime
            .tool_rejection(session, slot, "invalid_mcp_tool_arguments", true)
            .await;
    }
    runtime.wait_control(session, run, step_id).await?;
    let call_id = slot.call_id;
    let hash = plan_hash(&slot.name, &args);
    let effect_label = if meta.read_only { "read" } else { "write" };
    let mode = runtime.session_permission_mode(session);
    let force_manual = runtime.session_force_manual(session);
    let (risk, risk_reasons) = if meta.read_only {
        ("allow", vec!["external_mcp_tool", "mcp_read_only"])
    } else if mode == PermissionMode::ReadOnly {
        (
            "manual",
            vec![
                "external_mcp_tool",
                "mcp_write_requires_approval",
                "mcp_without_os_sandbox",
            ],
        )
    } else {
        (
            "ask",
            vec![
                "external_mcp_tool",
                "mcp_write_requires_approval",
                "mcp_without_os_sandbox",
            ],
        )
    };
    let plan = json!({
        "call_id": call_id,
        "name": slot.name,
        "arguments": args,
        "risk": risk,
        "risk_reasons": risk_reasons,
        "summary": format!("Invoke MCP tool {}.{}", meta.server_id, meta.tool_name),
        "plan_hash": hash,
        "permission_mode": mode,
        "location": runtime.backend.location().wire_location(),
        "tool_source": tool_source_value("mcp", &meta.server_id, "external"),
        "mcp": {
            "server": meta.server_id,
            "tool": meta.tool_name,
            "read_only": meta.read_only,
        },
    });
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

    let route = mcp_approval_route(meta.read_only, mode, force_manual);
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

    let cancel = runtime.token(session, run)?.child_token();
    let invoke_res = manager.call_tool(&slot.name, args, cancel.clone()).await;
    let build_artifacts = |images: Vec<crate::mcp::McpCallImage>| {
        let mut artifacts = Vec::with_capacity(images.len());
        let mut image_meta = Vec::with_capacity(images.len());
        for (idx, img) in images.into_iter().enumerate() {
            let len = img.bytes.len();
            image_meta.push(json!({
                "artifact_index": idx,
                "media_type": img.media_type,
                "width": img.width,
                "height": img.height,
                "bytes": len,
            }));
            artifacts.push(crate::tools::Artifact {
                sha256: super::digest(&img.bytes),
                media_type: img.media_type.to_owned(),
                bytes: img.bytes,
            });
        }
        (artifacts, image_meta)
    };
    let outcome = match invoke_res {
        Ok(res) if !res.is_error => {
            let (artifacts, image_meta) = build_artifacts(res.images);
            let mut result = json!({
                "content": res.content_text,
                "truncated": res.truncated,
                "untrusted": true,
                "server": meta.server_id,
                "tool": meta.tool_name,
            });
            if !image_meta.is_empty() {
                result["images"] = Value::Array(image_meta);
            }
            ToolOutcome {
                status: "completed".into(),
                effect: effect_label.into(),
                result,
                artifacts,
            }
        }
        Ok(res) => {
            let (artifacts, image_meta) = build_artifacts(res.images);
            let mut result = json!({
                "code": "mcp_tool_error",
                "message": res.content_text,
                "truncated": res.truncated,
                "untrusted": true,
                "server": meta.server_id,
                "tool": meta.tool_name,
            });
            if !image_meta.is_empty() {
                result["images"] = Value::Array(image_meta);
            }
            ToolOutcome {
                status: "failed".into(),
                effect: if meta.read_only { "none" } else { "write" }.into(),
                result,
                artifacts,
            }
        }
        Err(crate::mcp::McpTransportError::Cancelled) => ToolOutcome {
            status: "cancelled".into(),
            effect: if meta.read_only { "none" } else { "unknown" }.into(),
            result: json!({
                "code": "mcp_tool_cancelled",
                "message": "MCP tool call cancelled",
                "server": meta.server_id,
                "tool": meta.tool_name,
            }),
            artifacts: Vec::new(),
        },
        Err(error) => ToolOutcome {
            status: "failed".into(),
            effect: if meta.read_only { "none" } else { "unknown" }.into(),
            result: json!({
                "code": "mcp_tool_failed",
                "message": error.to_string(),
                "server": meta.server_id,
                "tool": meta.tool_name,
            }),
            artifacts: Vec::new(),
        },
    };
    let failed = outcome.status == "failed";
    runtime.settle(session, slot, outcome, failed, false).await
}
