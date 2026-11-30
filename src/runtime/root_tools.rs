//! Main-session tools for explicitly attached, read-only directories.
use super::*;
use crate::history_access::{AUDIT_ACTION, AccessAudit, AccessGrant, SourcePermission};
use crate::tools::{CheckRootDocument, RootDocumentExecution, RootDocumentSourceGate};
use crate::workspace_roots::DOCUMENT_READ_TOOL;
use std::collections::BTreeSet;

pub(super) const DOCUMENT_TOOL: &str = "root.document.inspect";
pub(super) const NAMES: [&str; 9] = [
    "root.sources",
    "root.file.read",
    "root.file.list",
    "root.file.glob",
    "root.file.search",
    "root.file.write",
    "root.file.edit",
    "root.command.execute",
    DOCUMENT_TOOL,
];

pub(super) fn help_selected(args: &Value) -> bool {
    args["names"].as_array().is_some_and(|names| {
        names.iter().any(|name| {
            name.as_str()
                .is_some_and(|name| NAMES.contains(&core_tool_name(name)))
        })
    })
}

pub(super) fn definitions(
    runtime: &RuntimeService,
    scope: crate::workspace_roots::RootScope,
    document_read: bool,
) -> Vec<Value> {
    let Some(roots) = runtime.history_access.get().and_then(|a| a.roots().ok()) else {
        return Vec::new();
    };
    let mut definitions = vec![json!({"type":"function","function":{"name":"root.sources",
        "description":"List explicitly attached directories for this main session. Write and command execution require their own explicit grants; no members or background jobs. Read-write/execute roots have scoped AGENTS rules frozen in each main request. Relative paths in root.file.* resolve inside the selected root; ordinary tools keep the primary workspace.",
        "parameters":{"type":"object","additionalProperties":false,"properties":{}}}})];
    for mut definition in roots.definitions(scope) {
        let function = &mut definition["function"];
        let name = function["name"].as_str().expect("base read tool name");
        function["name"] = json!(format!("root.{name}"));
        let description = function["description"].as_str().unwrap_or("");
        function["description"] = json!(format!(
            "Operate in an explicitly granted root selected by root_id from root.sources. Writes and commands require separately granted permissions plus the ordinary approval and frozen AGENTS checks; read-only grants cannot gain effects through approval. {description}"
        ));
        let parameters = &mut function["parameters"];
        parameters["properties"]["root_id"] = json!({"type":"string","format":"uuid"});
        if parameters["required"].is_null() {
            parameters["required"] = json!([]);
        }
        parameters["required"]
            .as_array_mut()
            .expect("required array")
            .push(json!("root_id"));
        definitions.push(definition);
    }
    if document_read
        && let Some(mut definition) = runtime
            .tools
            .definitions()
            .into_iter()
            .find(|definition| definition["function"]["name"] == DOCUMENT_READ_TOOL)
    {
        let function = &mut definition["function"];
        function["name"] = json!(DOCUMENT_TOOL);
        function["description"] = json!(
            "Inspect text and structure in a separately granted attached root. Relative path only. No original is saved. Reuse sha256 for pagination."
        );
        let parameters = &mut function["parameters"];
        parameters["properties"]["root_id"] = json!({"type":"string","format":"uuid"});
        parameters["required"]
            .as_array_mut()
            .expect("document path and format are required")
            .push(json!("root_id"));
        definitions.push(definition);
    }
    definitions
}

pub(super) async fn call(
    runtime: &Arc<RuntimeService>,
    session: Uuid,
    run: Uuid,
    step: &Step,
    slot: &CallSlot,
    args: Value,
) -> Result<(), RpcError> {
    let Some(access) = runtime.history_access.get().cloned() else {
        return runtime
            .policy_rejection(session, slot, "workspace_roots_unavailable")
            .await;
    };
    if !step.root_read || !access.roots_available(session) {
        return runtime
            .policy_rejection(session, slot, "workspace_root_not_granted")
            .await;
    }
    let roots = access.roots()?.clone();
    let workspace = runtime
        .ensure_history_dependencies(session)
        .await?
        .ok_or_else(|| problem("workspace_roots_unavailable"))?;
    if matches!(
        slot.name.as_str(),
        "root.file.write" | "root.file.edit" | "root.command.execute"
    ) {
        return call_effect(runtime, session, run, step, slot, args, workspace).await;
    }
    if slot.name == DOCUMENT_TOOL {
        return call_document(runtime, session, run, step, slot, args, workspace).await;
    }
    let sources_only = slot.name == "root.sources";
    let (sources, prepared) = if sources_only {
        if !args.as_object().is_some_and(|args| args.is_empty()) {
            return runtime
                .tool_rejection(session, slot, "invalid_root_arguments", true)
                .await;
        }
        (
            roots
                .sources(workspace, session)?
                .into_iter()
                .map(SourcePermission::Root)
                .collect::<BTreeSet<_>>(),
            None,
        )
    } else {
        let mut arguments = args.clone();
        let Some(map) = arguments.as_object_mut() else {
            return runtime
                .tool_rejection(session, slot, "invalid_root_arguments", true)
                .await;
        };
        let root = map
            .remove("root_id")
            .and_then(|v| v.as_str().and_then(|s| Uuid::parse_str(s).ok()));
        let Some(root) = root else {
            return runtime
                .tool_rejection(session, slot, "invalid_root_arguments", true)
                .await;
        };
        let (source, tools) = match roots.tool_host(workspace, session, root) {
            Ok(value) => value,
            Err(_) => {
                return runtime
                    .policy_rejection(session, slot, "workspace_root_not_granted")
                    .await;
            }
        };
        let worker_source = source.clone();
        let call_id = slot.call_id;
        let name = slot.name.strip_prefix("root.").unwrap_or("").to_owned();
        let worker_tools = tools.clone();
        let worker_access = access.clone();
        let owner = Arc::downgrade(runtime);
        let step_id = step.id;
        // Preparation inspects metadata. Recheck on the actual worker before
        // touching that root; the effect boundary checks again below.
        let prepared = tokio::task::spawn_blocking(move || {
            owner
                .upgrade()
                .ok_or_else(|| ToolError::new("owner_ended", false))?
                .current(session, run, step_id)
                .map_err(|_| ToolError::new("admission_revoked", false))?;
            #[cfg(all(test, target_os = "linux"))]
            read_check_test_gate::wait(call_id, read_check_test_gate::Boundary::Prepare);
            worker_access
                .check_bound_root_operation(
                    workspace,
                    session,
                    &worker_source,
                    &name,
                    &worker_tools,
                )
                .map_err(|_| ToolError::new("workspace_root_not_granted", false))?;
            worker_tools.prepare(call_id, &name, arguments)
        })
        .await
        .map_err(|_| problem("root prepare worker failed"))?;
        let prepared = match prepared {
            Ok(prepared) => prepared,
            Err(error) => {
                return runtime
                    .tool_rejection(session, slot, error.code, error.format_error)
                    .await;
            }
        };
        (
            [SourcePermission::Root(source)].into(),
            Some((tools, prepared)),
        )
    };
    if sources.is_empty() {
        return runtime
            .policy_rejection(session, slot, "workspace_root_not_granted")
            .await;
    }
    runtime.wait_control(session, run, step.id).await?;
    let hash = crate::compaction::digest(&encode(&(
        slot.name.clone(),
        &args,
        prepared.as_ref().map(|(_, p)| &p.digest),
    ))?);
    runtime.append(session, "tool.intent", json!({"run_id":run,"step_id":step.id,"call_id":slot.call_id,
        "plan":{"call_id":slot.call_id,"name":slot.name,"arguments":args,"risk":"allow","risk_reasons":["explicit temporary read-only root grant"],"summary":"Read attached directory","plan_hash":hash},"plan_hash":hash})).await?;
    runtime.append(session, "tool.started", json!({"run_id":run,"step_id":step.id,"call_id":slot.call_id,"generation":runtime.generation,"plan_hash":hash,"meaning":"effective root grants checked at actual read boundary"})).await?;
    runtime.wait_control(session, run, step.id).await?;
    {
        let mut coordinator = runtime.lock();
        coordinator
            .sessions
            .get_mut(&session)
            .and_then(|s| s.owner.as_mut())
            .ok_or_else(|| problem("owner ended"))?
            .permits
            .insert(slot.call_id, hash.clone());
    }
    let start = runtime.tool_start(session, run, step.id, slot.call_id, hash, false);
    let admitted: Arc<OnceLock<Vec<AccessGrant>>> = Arc::new(OnceLock::new());
    let admission_result = admitted.clone();
    let admitted_sources = sources.clone();
    let binding = prepared.as_ref().and_then(|(host, _)| {
        admitted_sources
            .iter()
            .next()
            .and_then(|source| match source {
                SourcePermission::Root(source) => Some((source.clone(), host.clone())),
                _ => None,
            })
    });
    let operation = slot.name.strip_prefix("root.").unwrap_or("").to_owned();
    let before_read = binding.as_ref().map(|(source, host)| {
        let access = access.clone();
        let source = source.clone();
        let host = host.clone();
        let name = operation.clone();
        #[cfg(all(test, target_os = "linux"))]
        let call_id = slot.call_id;
        let check: crate::tools::StartFn = Box::new(move || {
            #[cfg(all(test, target_os = "linux"))]
            read_check_test_gate::wait(call_id, read_check_test_gate::Boundary::Execute);
            access
                .check_bound_root_operation(workspace, session, &source, &name, &host)
                .map_err(|_| ToolError::new("workspace_root_not_granted", false))
        });
        check
    });
    let start: crate::tools::StartFn = Box::new(move || {
        start()?;
        let grants = if let Some((source, host)) = binding {
            access.admit_bound_root_operation(workspace, session, &source, &operation, &host)
        } else {
            access.admit_sources(workspace, session, &admitted_sources)
        }
        .map_err(|_| ToolError::new("workspace_root_not_granted", false))?;
        admission_result
            .set(grants)
            .map_err(|_| ToolError::new("admission_reused", false))?;
        Ok(())
    });
    let source_rows: Vec<_> = if sources_only {
        let documents = roots.document_sources(workspace, session)?;
        let images = roots.image_sources(workspace, session)?;
        sources
            .iter()
            .filter_map(|source| match source {
                SourcePermission::Root(root) => Some(
                    roots
                        .source_scopes(workspace, session, root.root_id)
                        .map(|scopes| {
                            json!({"root_id":root.root_id,"root_path":root.root_path,
                                    "scopes":scopes,"document_read":documents.contains(root),"image_read":images.contains(root)})
                        }),
                ),
                _ => None,
            })
            .collect::<Result<_, _>>()?
    } else {
        Vec::new()
    };
    let mut outcome = if let Some((tools, prepared)) = prepared {
        let check = before_read.ok_or_else(|| problem("missing root read binding"))?;
        let cancel = runtime.token(session, run)?;
        let sampled = Instant::now();
        let deadline = sampled
            .checked_add(runtime.remaining(session, run)?.min(Duration::from_secs(2)))
            .ok_or_else(|| problem("root_read_deadline"))?;
        // The filesystem worker owns bounded cancellation and returns its
        // factual outcome; dropping it would lose consumed-source provenance.
        tools
            .execute_bound_root_read(
                prepared,
                cancel,
                start,
                deadline,
                runtime.storage_poisoned.clone(),
                check,
            )
            .await
    } else {
        match start() {
            Ok(()) => crate::tools::ToolOutcome {
                status: "completed".into(),
                effect: "read".into(),
                result: json!({"roots":source_rows,"instruction_authority":"only frozen root-local AGENTS for explicit write/execute grants"}),
                artifacts: Vec::new(),
            },
            Err(error) => synthetic(error.code, "none"),
        }
    };
    if let Some(grants) = admitted.get() {
        let mut bytes = encode(&outcome.result)?;
        if bytes.len() > 65536 {
            outcome = synthetic("root_result_too_large", "read");
            bytes = encode(&outcome.result)?;
        }
        // Persist provenance before settle publishes body/artifact references.
        // The old action name makes older executables fail closed on version 3.
        let audit = AccessAudit {
            action: AUDIT_ACTION.into(),
            version: 3,
            workspace_id: workspace,
            consumer_session_id: session,
            source_session_ids: Vec::new(),
            source_permissions: Some(sources.into_iter().collect()),
            cross_read_authorizations: None,
            write_grant_id: None,
            grant_ids: grants.iter().map(|g| g.grant_id).collect(),
            run_id: run,
            step_id: step.id,
            call_id: slot.call_id,
            method: slot.name.clone(),
            result_bytes: bytes.len() as u64,
            result_sha256: crate::compaction::digest(&bytes),
        };
        runtime
            .append(
                session,
                "audit.note",
                serde_json::to_value(audit).map_err(|_| problem("root audit encoding"))?,
            )
            .await?;
    }
    let failed = outcome.status == "failed";
    let format_error = outcome.result["format_error"] == true;
    runtime
        .settle(session, slot, outcome, failed, format_error)
        .await
}

fn check_document_window(cancel: &CancellationToken, not_after: Instant) -> Result<(), ToolError> {
    if cancel.is_cancelled() {
        return Err(ToolError::new("cancelled", false));
    }
    if Instant::now() >= not_after {
        return Err(ToolError::new("timeout", false));
    }
    Ok(())
}

async fn call_document(
    runtime: &Arc<RuntimeService>,
    session: Uuid,
    run: Uuid,
    step: &Step,
    slot: &CallSlot,
    mut args: Value,
    workspace: Uuid,
) -> Result<(), RpcError> {
    if !step.root_document_read || step.approval_only || !step.model.capabilities.tools {
        return runtime
            .policy_rejection(session, slot, "workspace_root_not_granted")
            .await;
    }
    let original = args.clone();
    let root = args
        .as_object_mut()
        .and_then(|map| map.remove("root_id"))
        .and_then(|value| {
            let text = value.as_str()?;
            let root = Uuid::parse_str(text).ok()?;
            (!root.is_nil() && root.to_string() == text).then_some(root)
        });
    let Some(root_id) = root else {
        return runtime
            .tool_rejection(session, slot, "invalid_root_arguments", true)
            .await;
    };
    let access = runtime
        .history_access
        .get()
        .ok_or_else(|| problem("workspace roots unavailable"))?;
    let (source, host) =
        match access
            .roots()?
            .tool_host_for(workspace, session, root_id, DOCUMENT_READ_TOOL)
        {
            Ok(binding) => binding,
            Err(_) => {
                return runtime
                    .policy_rejection(session, slot, "workspace_root_not_granted")
                    .await;
            }
        };
    let workspace_lease = Arc::new(runtime.workspace_gate.execute()?);
    let cancel = runtime.token(session, run)?.child_token();
    let _cancel_on_drop = cancel.clone().drop_guard();
    let sampled = Instant::now();
    let remaining = runtime.remaining(session, run)?;
    let run_not_after = sampled + remaining.min(Duration::from_secs(22));
    let source_not_after = sampled + remaining.min(Duration::from_secs(2));
    let step_id = step.id;
    let owner = Arc::downgrade(runtime);
    let bound_access = access.clone();
    let bound_source = source.clone();
    let bound_host = host.clone();
    let check: CheckRootDocument = Arc::new(move || {
        owner
            .upgrade()
            .ok_or_else(|| ToolError::new("owner_ended", false))?
            .current(session, run, step_id)
            .map_err(|_| ToolError::new("admission_revoked", false))?;
        bound_access
            .check_bound_root_document(workspace, session, &bound_source, &bound_host)
            .map_err(|_| ToolError::new("workspace_root_not_granted", false))
    });
    let worker_host = host.clone();
    let worker_lease = workspace_lease.clone();
    let worker_check = check.clone();
    let worker_cancel = cancel.clone();
    let call_id = slot.call_id;
    let prepared = tokio::task::spawn_blocking(move || {
        let _lease = worker_lease;
        worker_host.prepare_root_document_inspect(
            call_id,
            root_id,
            args,
            RootDocumentSourceGate {
                cancel: &worker_cancel,
                check: &worker_check,
                not_after: source_not_after,
            },
        )
    })
    .await
    .map_err(|_| problem("root document prepare worker failed"))?;
    let prepared = match prepared {
        Ok(prepared) => prepared,
        Err(error) => {
            return runtime
                .tool_rejection(session, slot, error.code, error.format_error)
                .await;
        }
    };
    runtime.wait_control(session, run, step_id).await?;
    let hash = crate::compaction::digest(&encode(&(DOCUMENT_TOOL, &original, &prepared.digest))?);
    runtime.append(session, "tool.intent", json!({"run_id":run,"step_id":step_id,"call_id":call_id,
        "plan":{"call_id":call_id,"name":DOCUMENT_TOOL,"arguments":original,"risk":"allow",
            "risk_reasons":["explicit attached root document grant"],"summary":"Inspect an attached root document",
            "plan_hash":hash},"plan_hash":hash})).await?;
    runtime.append(session, "tool.started", json!({"run_id":run,"step_id":step_id,"call_id":call_id,
        "generation":runtime.generation,"plan_hash":hash,"meaning":"bound document grant checked at actual read"})).await?;
    runtime.wait_control(session, run, step_id).await?;
    runtime
        .lock()
        .sessions
        .get_mut(&session)
        .and_then(|state| state.owner.as_mut())
        .ok_or_else(|| problem("owner ended"))?
        .permits
        .insert(call_id, hash.clone());
    let permit = runtime.tool_start(session, run, step_id, call_id, hash, false);
    let start_check = check.clone();
    let start: crate::tools::StartFn = Box::new(move || {
        permit()?;
        start_check()
    });
    let inspected = host
        .execute_root_document_inspect(
            prepared,
            RootDocumentExecution {
                cancel: cancel.clone(),
                start,
                check: check.clone(),
                run_not_after,
                workspace: workspace_lease.clone(),
            },
        )
        .await;
    let inspected = match inspected {
        Ok(inspected) => inspected,
        Err(error) => {
            return runtime
                .tool_rejection(session, slot, error.code, error.format_error)
                .await;
        }
    };
    let outcome = inspected.outcome;
    let publish_not_after = inspected.publish_not_after.min(run_not_after);
    let bytes = encode(&outcome.result)?;
    if outcome.status != "completed"
        || outcome.effect != "read"
        || !outcome.artifacts.is_empty()
        || outcome.result["source"]["root_id"] != json!(root_id)
        || bytes.len() > 65536
    {
        return runtime
            .tool_rejection(session, slot, "invalid_root_document_result", false)
            .await;
    }

    let publication = check_document_window(&cancel, publish_not_after)
        .and_then(|()| check())
        .and_then(|()| check_document_window(&cancel, publish_not_after));
    if let Err(error) = publication {
        return runtime
            .tool_rejection(session, slot, error.code, error.format_error)
            .await;
    }
    let grant = match access.admit_bound_root_document(
        workspace,
        session,
        &source,
        &host,
        &cancel,
        publish_not_after,
    ) {
        Ok(grant) => grant,
        Err(_) => {
            let code = check_document_window(&cancel, publish_not_after)
                .err()
                .map_or("workspace_root_not_granted", |error| error.code);
            return runtime.tool_rejection(session, slot, code, false).await;
        }
    };
    let audit = AccessAudit {
        action: AUDIT_ACTION.into(),
        version: 3,
        workspace_id: workspace,
        consumer_session_id: session,
        source_session_ids: Vec::new(),
        source_permissions: Some(vec![grant.source]),
        cross_read_authorizations: None,
        write_grant_id: None,
        grant_ids: vec![grant.grant_id],
        run_id: run,
        step_id,
        call_id,
        method: DOCUMENT_TOOL.into(),
        result_bytes: bytes.len() as u64,
        result_sha256: crate::compaction::digest(&bytes),
    };
    let publication = RootDocumentPublication {
        not_after: publish_not_after,
        cancel,
        _workspace: workspace_lease,
    };
    append_required_document_audit(
        runtime,
        session,
        serde_json::to_value(audit).map_err(|_| problem("root document audit encoding")),
        publication.clone(),
    )
    .await?;
    runtime.current(session, run, step_id)?;
    runtime
        .settle_root_document(session, slot, outcome, publication)
        .await
}

pub(super) async fn append_required_document_audit(
    runtime: &Arc<RuntimeService>,
    session: Uuid,
    payload: Result<Value, RpcError>,
    publication: RootDocumentPublication,
) -> Result<(), RpcError> {
    // Final admission already inserted the typed dependency. Keep the audit
    // failure boundary alive even if the caller stops waiting for the Store.
    let owner = runtime.clone();
    let audit = tokio::spawn(async move {
        let result = match payload {
            Ok(payload) => owner
                .append_id_before(
                    session,
                    Uuid::new_v4(),
                    "audit.note",
                    payload,
                    Some(publication),
                )
                .await
                .map(|_| ()),
            Err(error) => Err(error),
        };
        if result.is_err() {
            owner.poison();
        }
        result
    })
    .await;
    match audit {
        Ok(result) => result,
        Err(_) => {
            runtime.poison();
            Err(problem("root document audit worker lost"))
        }
    }
}

pub(super) struct EffectContext {
    pub(super) workspace: Uuid,
    pub(super) host: Arc<ToolHost>,
    pub(super) source: crate::workspace_roots::RootSource,
}
impl EffectContext {
    pub(super) fn start(
        &self,
        runtime: &RuntimeService,
        session: Uuid,
        name: &str,
        start: crate::tools::StartFn,
        admitted: Arc<OnceLock<Vec<AccessGrant>>>,
    ) -> Result<crate::tools::StartFn, RpcError> {
        let access = runtime
            .history_access
            .get()
            .cloned()
            .ok_or_else(|| problem("workspace roots unavailable"))?;
        let source = self.source.clone();
        let workspace = self.workspace;
        let host = self.host.clone();
        let name = name
            .strip_prefix("root.")
            .ok_or_else(|| problem("invalid root operation"))?
            .to_owned();
        Ok(Box::new(move || {
            start()?;
            let grants = access
                .admit_bound_root_operation(workspace, session, &source, &name, &host)
                .map_err(|_| ToolError::new("workspace_root_scope_revoked", false))?;
            admitted
                .set(grants)
                .map_err(|_| ToolError::new("admission_reused", false))?;
            Ok(())
        }))
    }
}

#[allow(clippy::too_many_arguments)]
async fn call_effect(
    runtime: &Arc<RuntimeService>,
    session: Uuid,
    run: Uuid,
    step: &Step,
    slot: &CallSlot,
    args: Value,
    workspace: Uuid,
) -> Result<(), RpcError> {
    if !super::history_tools::Visibility::current(runtime, session, step).root_allows(&slot.name) {
        return runtime
            .policy_rejection(session, slot, "workspace_root_scope_required")
            .await;
    }
    let mut args = args;
    let root = args
        .as_object_mut()
        .and_then(|m| m.remove("root_id"))
        .and_then(|id| id.as_str().and_then(|s| Uuid::parse_str(s).ok()));
    let Some(root) = root else {
        return runtime
            .tool_rejection(session, slot, "invalid_root_arguments", true)
            .await;
    };
    let name = slot.name.strip_prefix("root.").unwrap_or("").to_owned();
    let args = match decode_wire_arguments(&name, args) {
        Ok(args) => args,
        Err(error) => {
            return runtime
                .tool_rejection(session, slot, error.code, error.format_error)
                .await;
        }
    };
    let access = runtime
        .history_access
        .get()
        .cloned()
        .ok_or_else(|| problem("workspace roots unavailable"))?;
    let (source, host) = match access
        .roots()?
        .tool_host_for(workspace, session, root, &name)
    {
        Ok(value) => value,
        Err(_) => {
            return runtime
                .policy_rejection(session, slot, "workspace_root_scope_required")
                .await;
        }
    };
    let worker_host = host.clone();
    let worker_source = source.clone();
    let call = slot.call_id;
    let worker_runtime = Arc::downgrade(runtime);
    let step_id = step.id;
    let cancel = runtime.token(session, run)?;
    let deadline = Instant::now() + runtime.remaining(session, run)?;
    let prepared = super::tool_loop::prepare_command_on_worker(&cancel, deadline, move |cancel| {
        worker_runtime
            .upgrade()
            .ok_or_else(|| ToolError::new("owner_ended", false))?
            .current(session, run, step_id)
            .map_err(|_| ToolError::new("admission_revoked", false))?;
        access
            .admit_bound_root_operation(workspace, session, &worker_source, &name, &worker_host)
            .map_err(|_| ToolError::new("workspace_root_scope_required", false))?;
        worker_host.prepare_with_limits(call, &name, args, &cancel, deadline)
    })
    .await
    .map_err(|_| problem("root prepare worker failed"))?;
    let prepared = match prepared {
        Ok(value) => value,
        Err(error) => {
            return runtime
                .tool_rejection(session, slot, error.code, error.format_error)
                .await;
        }
    };
    if let Some(outcome) = instructions::write_rejection_for_scopes(runtime, step, &[]).await? {
        return runtime.settle(session, slot, outcome, false, false).await;
    }
    if let Some(outcome) = super::root_rules::write_rejection(
        runtime,
        session,
        run,
        step,
        slot,
        &source,
        host.clone(),
        &prepared,
    )
    .await?
    {
        return runtime.settle(session, slot, outcome, false, false).await;
    }
    runtime
        .execute_prepared(
            session,
            run,
            step,
            slot,
            host.clone(),
            prepared,
            Some(EffectContext {
                workspace,
                source,
                host,
            }),
            None,
            None,
        )
        .await
}

#[cfg(all(test, target_os = "linux"))]
pub(super) mod read_check_test_gate {
    use super::*;
    use std::collections::BTreeMap;
    use std::sync::{LazyLock, Mutex, mpsc};
    use tokio::sync::oneshot;

    #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
    pub(in crate::runtime) enum Boundary {
        Prepare,
        Execute,
    }

    struct Gate {
        reached: oneshot::Sender<()>,
        release: mpsc::Receiver<()>,
    }

    static GATES: LazyLock<Mutex<BTreeMap<(Uuid, Boundary), Gate>>> =
        LazyLock::new(|| Mutex::new(BTreeMap::new()));

    pub(in crate::runtime) fn install(
        call: Uuid,
        boundary: Boundary,
    ) -> (oneshot::Receiver<()>, mpsc::Sender<()>) {
        let (reached, waiting) = oneshot::channel();
        let (resume, release) = mpsc::channel();
        assert!(
            GATES
                .lock()
                .unwrap()
                .insert((call, boundary), Gate { reached, release })
                .is_none()
        );
        (waiting, resume)
    }

    pub(super) fn wait(call: Uuid, boundary: Boundary) {
        let gate = GATES.lock().unwrap().remove(&(call, boundary));
        if let Some(gate) = gate {
            gate.reached.send(()).unwrap();
            gate.release.recv_timeout(Duration::from_secs(5)).unwrap();
        }
    }
}
