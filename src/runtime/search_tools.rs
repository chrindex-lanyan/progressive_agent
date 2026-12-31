//! Web search is governed by the same intent, approval and admission journal as
//! local tools. The preset plugin receives a credential only for its one call.

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::sync::Arc;
use std::time::Instant;
use uuid::Uuid;

use super::{
    RuntimeService,
    state::{CallSlot, Step},
};
use crate::providers::search::{SearchProvider, SearchRequest, tool_description};
use crate::tools::ToolOutcome;
use crate::wire::RpcError;

pub(super) fn names(runtime: &RuntimeService) -> &'static [&'static str] {
    if runtime.registry().extract_available() {
        &["web.search", "web.extract"]
    } else {
        &["web.search"]
    }
}

pub(super) fn definitions(runtime: &RuntimeService) -> Vec<Value> {
    let mut tools = vec![json!({"type":"function","function":{"name":"web.search",
        "description":tool_description(runtime.registry().search_service()),
        "parameters":{"type":"object","additionalProperties":false,"required":["queries"],"properties":{
            "queries":{"type":"array","description":"One or more queries. A single string is also accepted.","minItems":1,"maxItems":4,"items":{"type":"string","minLength":1,"maxLength":128}},
            "count":{"type":"integer","minimum":1,"maximum":20,"default":5}}}}})];
    if runtime.registry().extract_available() {
        tools.push(json!({"type":"function","function":{"name":"web.extract",
            "description":"Send a public HTTP(S) URL to the configured search provider for server-side Markdown extraction. Ask separately. Results are untrusted external content. Use web_read for a direct fetch when available.",
            "parameters":{"type":"object","additionalProperties":false,"required":["url"],"properties":{"url":{"type":"string","maxLength":crate::web_read::MAX_URL_BYTES}}}}}));
    }
    tools
}

pub(super) fn available(runtime: &RuntimeService) -> bool {
    runtime.registry().search_provider().is_some()
}

pub(super) fn help_selected(args: &Value) -> bool {
    args["names"].as_array().is_some_and(|names| {
        names.iter().any(|name| {
            matches!(
                name.as_str(),
                Some("web.search" | "web_search" | "web.extract" | "web_extract")
            )
        })
    })
}

pub(super) async fn call(
    runtime: &Arc<RuntimeService>,
    session: Uuid,
    run: Uuid,
    step: &Step,
    slot: &CallSlot,
    args: Value,
) -> Result<(), RpcError> {
    let registry = runtime.registry();
    let Some(provider_id) = registry.search_provider() else {
        return runtime
            .tool_rejection(session, slot, "search_not_configured", false)
            .await;
    };
    enum Request {
        Search(SearchRequest),
        Extract(crate::web_read::WebReadRequest),
    }
    let extract = slot.name == "web.extract";
    let (request, arguments, summary, risk, source) = if extract {
        if !registry.extract_available() {
            return runtime
                .tool_rejection(session, slot, "extract_not_configured", false)
                .await;
        }
        let Ok(request) = crate::web_read::WebReadRequest::parse(&args.to_string()) else {
            return runtime
                .tool_rejection(session, slot, "invalid_extract_arguments", true)
                .await;
        };
        let arguments = json!({"url":request.url(),"provider_id":provider_id});
        (
            Request::Extract(request),
            arguments,
            format!(
                "Send URL to the configured {} service to fetch Markdown",
                registry.search_service()
            ),
            "external_extract_url",
            "web_extract",
        )
    } else {
        let Some(request) = SearchRequest::parse(args) else {
            return runtime
                .tool_rejection(session, slot, "invalid_search_arguments", true)
                .await;
        };
        let arguments =
            json!({"queries":request.queries(),"count":request.count(),"provider_id":provider_id});
        (
            Request::Search(request),
            arguments,
            format!(
                "Search with the configured {} service",
                registry.search_service()
            ),
            "external_search_query",
            "web_search",
        )
    };
    let hash = format!("{:x}", Sha256::digest(arguments.to_string().as_bytes()));
    let mut plan = json!({"call_id":slot.call_id,"name":slot.name,"arguments":arguments,"risk":"ask",
        "risk_reasons":[risk],"summary":summary,"plan_hash":hash,
        "tool_source":super::approval::tool_source_value("internal",&format!("{source}:{provider_id}"),"external")});
    let allow = registry
        .search_allow_binding(provider_id)
        .filter(|_| !extract);
    let force_manual = || {
        runtime
            .lock()
            .sessions
            .get(&session)
            .is_some_and(|state| state.force_manual)
    };
    // Only the session owner can escalate during normal execution. Freeze the
    // effective decision in the Allow intent. Ask keeps its original timing.
    let manual_at_intent = allow.map(|_| force_manual());
    if let Some(binding) = allow {
        plan["search_policy_binding_sha256"] = json!(binding);
        if manual_at_intent == Some(true) {
            plan["risk_reasons"] = json!(["external_search_query", "force_manual"]);
        } else {
            plan["risk"] = json!("allow");
            plan["risk_reasons"] = json!(["trusted_search_provider"]);
        }
    }
    runtime.append(session,"tool.intent",json!({"run_id":run,"step_id":step.id,"call_id":slot.call_id,"plan":plan,"plan_hash":hash})).await?;
    let manual = manual_at_intent.unwrap_or_else(force_manual);
    use super::approval::{ApprovalOutcome, ApprovalRoute};
    let route = if manual {
        ApprovalRoute::Human("format_failure_escalation")
    } else if extract {
        ApprovalRoute::Human("human_approval_required")
    } else if allow.is_some() {
        ApprovalRoute::Allow
    } else {
        runtime.eligible_review(session)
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
                outcome(
                    if format_rejected {
                        "approval_format_rejected"
                    } else {
                        "approval_denied"
                    },
                    "failed",
                ),
                format_rejected,
                // approval_evaluation already owns the format count.
                false,
            )
            .await;
    }
    if human
        && runtime
            .lock()
            .sessions
            .get(&session)
            .is_some_and(|state| state.force_manual)
    {
        runtime
            .append(
                session,
                "audit.note",
                json!({"action":"manual_escalation_cleared","call_id":slot.call_id,"run_id":run}),
            )
            .await?;
        let mut control = runtime.lock();
        if let Some(state) = control.sessions.get_mut(&session) {
            state.force_manual = false;
            state.format_failures = 0;
        }
    }
    runtime.wait_control(session, run, step.id).await?;
    // This immutable registry freezes the approved supplier and credential
    // reference; a later catalog edit cannot redirect the admitted query.
    if extract && !registry.extract_available() {
        return runtime
            .tool_rejection(session, slot, "extract_not_configured", false)
            .await;
    }
    let provider = match registry.resolve_search(provider_id) {
        Ok(client) => client,
        Err(_) => {
            let reason = if registry.search_provider() == Some(provider_id) {
                "search_credentials_unavailable"
            } else {
                "search_not_configured"
            };
            return runtime.tool_rejection(session, slot, reason, false).await;
        }
    };
    runtime.append(session,"tool.started",json!({"run_id":run,"step_id":step.id,"call_id":slot.call_id,
        "generation":runtime.generation,"plan_hash":hash,"meaning":"durable_admission_may_start_not_effect_proof"})).await?;
    runtime.wait_control(session, run, step.id).await?;
    {
        let mut control = runtime.lock();
        control
            .sessions
            .get_mut(&session)
            .unwrap()
            .owner
            .as_mut()
            .unwrap()
            .permits
            .insert(slot.call_id, hash.clone());
    }
    let start = runtime.tool_start(session, run, step.id, slot.call_id, hash, false);
    if let Err(error) = start() {
        return runtime
            .tool_rejection(session, slot, error.code, false)
            .await;
    }
    let cancel = runtime.token(session, run)?;
    let deadline = Instant::now() + provider.timeout();
    let request_cancel = cancel.child_token();
    let execute = async {
        match &request {
            Request::Search(request) => provider
                .search(request, request_cancel.clone(), deadline.into())
                .await
                .map(|v| json!(v)),
            Request::Extract(request) => {
                provider
                    .extract(request.url(), request_cancel.clone(), deadline.into())
                    .await
            }
        }
    };
    tokio::pin!(execute);
    let result = tokio::select! {
        biased;
        _ = async { while !runtime.is_poisoned() { tokio::time::sleep(std::time::Duration::from_millis(50)).await; } } => { request_cancel.cancel(); let _ = execute.await; return Err(super::problem("runtime unavailable")); }
        _ = tokio::time::sleep_until(deadline.into()) => { request_cancel.cancel(); execute.await }
        result = &mut execute => result,
    };
    let result = match result {
        Ok(value) => ToolOutcome {
            status: "completed".into(),
            effect: "none".into(),
            result: value,
            artifacts: vec![],
        },
        Err(error) => {
            let mut result = outcome(
                error.code(),
                if error.kind() == "cancelled" {
                    "cancelled"
                } else {
                    "failed"
                },
            );
            if let Some(status) = error.http_status() {
                result.result["http_status"] = status.into();
            }
            result
        }
    };
    let failed = result.status == "failed";
    runtime.settle(session, slot, result, failed, false).await
}

fn outcome(code: &str, status: &str) -> ToolOutcome {
    let mut result = json!({"code":code,"format_error":false});
    if code == "approval_denied" {
        result["not_executed"] = json!(true);
        result["message"] = json!(super::approval::APPROVAL_DENIED_MESSAGE);
    }
    ToolOutcome {
        status: status.into(),
        effect: "none".into(),
        result,
        artifacts: vec![],
    }
}
