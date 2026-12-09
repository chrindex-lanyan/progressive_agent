//! Runtime tool_loop responsibilities.
use super::approval::{ApprovalOutcome, ApprovalRoute};
use super::*;
use crate::permission::PermissionMode;
use crate::tools::PreparedTool;

fn prepared_approval_route(
    prepared: &PreparedTool,
    mode: PermissionMode,
    local: bool,
    force_manual: bool,
    eligible_review: impl FnOnce() -> ApprovalRoute,
) -> ApprovalRoute {
    let full_access_command = local
        && mode == PermissionMode::DangerFullAccess
        && prepared.allows_full_access_host_command();
    if prepared.risk == Risk::Manual && !full_access_command {
        ApprovalRoute::Human("core_manual_policy")
    } else if force_manual {
        ApprovalRoute::Human("format_failure_escalation")
    } else if !local && prepared.risk != Risk::Allow {
        // The local mode never expands attached roots, remote SSH or members.
        ApprovalRoute::Human("cross_workspace_policy")
    } else if full_access_command {
        ApprovalRoute::Rule {
            category: "full_access_policy",
            reason: "local_full_access",
        }
    } else if prepared.risk == Risk::Allow {
        ApprovalRoute::Allow
    } else if let Some(reason) = prepared.workspace_command_rule_reason() {
        ApprovalRoute::Rule {
            category: "workspace_sandbox_policy",
            reason,
        }
    } else if matches!(
        mode,
        PermissionMode::WorkspaceWrite | PermissionMode::DangerFullAccess
    ) && let Some(reason) = prepared.confined_builtin_mutation_reason()
    {
        ApprovalRoute::Rule {
            category: "workspace_builtin_policy",
            reason,
        }
    } else {
        eligible_review()
    }
}

/// Extra Skills roots authorize only `skill.read`; they never widen ordinary
/// file reads. Reject lexical paths inside a root as well as canonical aliases
/// in either direction, so a symlink cannot bridge the boundary. Blocking
/// canonicalization stays on the caller's blocking worker.
fn extra_skill_root_contains(path: &std::path::Path, roots: &[std::path::PathBuf]) -> bool {
    if roots.iter().any(|root| path.starts_with(root)) {
        return true;
    }
    let Ok(canonical) = path.canonicalize() else {
        return false;
    };
    roots.iter().any(|root| {
        canonical.starts_with(root)
            || root
                .canonicalize()
                .is_ok_and(|canonical_root| canonical.starts_with(canonical_root))
    })
}

fn document_read_state(cancel: &CancellationToken, deadline: Instant) -> Result<(), RpcError> {
    if cancel.is_cancelled() {
        return Err(problem("document read cancelled"));
    }
    if Instant::now() >= deadline {
        return Err(problem("document read timed out"));
    }
    Ok(())
}

fn with_document_store<T>(
    storage: &Mutex<Storage>,
    cancel: &CancellationToken,
    deadline: Instant,
    read: impl FnOnce(&Storage, &dyn Fn() -> Result<(), RpcError>) -> Result<T, RpcError>,
) -> Result<T, crate::tools::ToolError> {
    let check = || document_read_state(cancel, deadline);
    let result = loop {
        if let Err(error) = check() {
            break Err(error);
        }
        match storage.try_lock() {
            Ok(store) => break read(&store, &check),
            Err(std::sync::TryLockError::Poisoned(_)) => {
                break Err(problem("storage is unavailable"));
            }
            Err(std::sync::TryLockError::WouldBlock) => {
                std::thread::sleep(
                    deadline
                        .saturating_duration_since(Instant::now())
                        .min(Duration::from_millis(3)),
                );
            }
        }
    };
    result.map_err(|_| {
        let code = if cancel.is_cancelled() {
            "cancelled"
        } else if Instant::now() >= deadline {
            "timeout"
        } else {
            "document_attachment_unavailable"
        };
        crate::tools::ToolError::new(code, false)
    })
}

// Await command preparation only while this turn is live. A blocked syscall
// may finish later, but its worker retains the sandbox scan permit and cannot
// authorize or launch anything after cancellation.
pub(super) async fn prepare_command_on_worker(
    cancel: &CancellationToken,
    deadline: Instant,
    work: impl FnOnce(CancellationToken) -> Result<crate::tools::PreparedTool, crate::tools::ToolError>
    + Send
    + 'static,
) -> Result<Result<crate::tools::PreparedTool, crate::tools::ToolError>, tokio::task::JoinError> {
    let worker_cancel = cancel.child_token();
    let _cancel_worker = worker_cancel.clone().drop_guard();
    let worker = tokio::task::spawn_blocking(move || work(worker_cancel));
    tokio::select! { biased;
        _ = cancel.cancelled() => Ok(Err(crate::tools::ToolError::new("cancelled", false))),
        _ = tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)) =>
            Ok(Err(crate::tools::ToolError::new("timeout", false))),
        result = worker => result,
    }
}

impl RuntimeService {
    #[cfg(test)]
    pub(super) async fn call(
        self: &Arc<Self>,
        session: Uuid,
        run: Uuid,
        step: &Step,
        slot: &CallSlot,
    ) -> Result<(), RpcError> {
        self.call_from_snapshot(session, run, step, slot, None)
            .await
    }

    pub(super) async fn call_from_snapshot(
        self: &Arc<Self>,
        session: Uuid,
        run: Uuid,
        step: &Step,
        slot: &CallSlot,
        snapshot: Option<(Uuid, bool)>,
    ) -> Result<(), RpcError> {
        // The bool is only the owning frozen schema's decoration requirement,
        // never execution authority or a session-default policy.
        let (snapshot, description_required) =
            snapshot.map_or((None, false), |(id, required)| (Some(id), required));
        self.wait_control(session, run, step.id).await?;
        if let Some(workspace) = self.ensure_history_dependencies(session).await? {
            let access = self
                .history_access
                .get()
                .expect("installed history registry");
            access.check_consumer(workspace, session)?;
            access.check_managed_sources(session)?;
        }
        let exhausted = {
            let c = self.lock();
            let o = c
                .sessions
                .get(&session)
                .and_then(|s| s.owner.as_ref())
                .ok_or_else(|| problem("owner ended"))?;
            step.settings.max_tool_calls != 0 && o.tools >= u64::from(step.settings.max_tool_calls)
        };
        if exhausted {
            self.flag(session, ControlFlag::BudgetExhausted).await?;
            return Err(problem("tool budget exhausted")
                .with_data(json!({"reason":"turn_tool_call_limit"})));
        }
        // Count every attempted tool slot, including malformed/denied calls.
        {
            let mut c = self.lock();
            c.sessions
                .get_mut(&session)
                .unwrap()
                .owner
                .as_mut()
                .unwrap()
                .tools += 1;
        }
        let read_only = self.session_team_read_only(session);
        if read_only
            && !self.team_read_only_tool_allowed(&slot.name)
            && !(slot.name == super::skills::TOOL_NAME && step.skills.available())
        {
            return self
                .policy_rejection(session, slot, "team_message_read_only")
                .await;
        }
        let (business, description) = tool_description::split(&slot.raw_arguments);
        if description_required
            && description.is_none()
            // Check syntax without interpreting numeric values. An out-of-range
            // number can appear in the description and be stripped from the plan.
            && serde_json::from_str::<&serde_json::value::RawValue>(&slot.raw_arguments).is_ok()
        {
            return self
                .tool_rejection(session, slot, "invalid_tool_description", true)
                .await;
        }
        if super::ssh_tools::is_ssh_tool(&slot.name) {
            return super::ssh_tools::call(self, session, run, step, slot).await;
        }
        if slot.name == super::root_image_tools::NAME {
            return super::root_image_tools::call(self, session, run, step, slot).await;
        }
        if slot.name == super::web_read_tools::NAME {
            return super::web_read_tools::call(self, session, run, step, slot).await;
        }
        let args = match serde_json::from_str::<Value>(&business) {
            Ok(v) => v,
            Err(_) => {
                return self
                    .tool_rejection(session, slot, "invalid_arguments_json", true)
                    .await;
            }
        };
        if slot.name == super::subagent::NAME {
            return super::subagent::call(self, session, run, step, slot, snapshot, args).await;
        }
        if matches!(
            slot.name.as_str(),
            blackboard_tools::GET | blackboard_tools::PUT
        ) {
            return blackboard_tools::call(self, session, run, step, slot, snapshot, args).await;
        }
        if slot.name == super::title_tools::NAME {
            return super::title_tools::call(self, session, run, step, slot, snapshot, args).await;
        }
        if super::plugin_tools::is_plugin_tool(&slot.name) {
            return super::plugin_tools::call(self, session, run, step, slot, snapshot, args).await;
        }
        if super::team::TEAM_MGMT_NAMES.contains(&slot.name.as_str())
            || super::team_messaging::LEADER_NAMES.contains(&slot.name.as_str())
        {
            let Some(snapshot) = snapshot else {
                return self
                    .policy_rejection(session, slot, "team_tool_not_in_snapshot")
                    .await;
            };
            let tool_name = slot.name.clone();
            let offered = self
                .db(move |store| {
                    let event = store
                        .event_status(session, snapshot)?
                        .filter(|event| event.kind == "request.snapshot")
                        .ok_or_else(|| problem("missing team tool snapshot"))?;
                    Ok(super::tool_description::frozen_tools(store, &event)?
                        .iter()
                        .any(|entry| {
                            entry["function"]["name"]
                                .as_str()
                                .is_some_and(|name| core_tool_name(name) == tool_name)
                        }))
                })
                .await?;
            if !offered {
                return self
                    .policy_rejection(session, slot, "team_tool_not_in_snapshot")
                    .await;
            }
            return if super::team::TEAM_MGMT_NAMES.contains(&slot.name.as_str()) {
                super::team::call_management(self, session, run, step, slot, args).await
            } else {
                super::team_messaging::call_leader(self, session, run, step, slot, args).await
            };
        }
        let (args, help_result) = if slot.name != "help" {
            (args, None)
        } else if let Some(snapshot) = snapshot {
            let help =
                match super::plan_tools::frozen_help(self, session, run, step.id, snapshot, &args)
                    .await?
                {
                    Ok(help) => help,
                    Err(code) => return self.tool_rejection(session, slot, code, true).await,
                };
            let Some(host_args) = help.host_args else {
                return super::plan_tools::call_help_tool(
                    self,
                    session,
                    run,
                    step,
                    slot,
                    args,
                    Some(help.outcome),
                )
                .await;
            };
            (
                host_args,
                Some(super::plan_tools::HelpResult::Frozen(help.outcome)),
            )
        } else {
            if super::plan_tools::help_selects_plan(&args)
                || (self.kb_available() && super::kb_tools::help_selects_kb(&args))
                || super::kb_tools::global::help_selected(&args)
                || (super::search_tools::available(self)
                    && super::search_tools::help_selected(&args))
                || super::web_read_tools::help_selected(&args)
                || super::root_image_tools::help_selected(&args)
                || super::ssh_tools::help_selected(&args)
                || super::skills::help_selected(&args)
                || super::questions::help_selected(&args)
                || super::progress::help_selected(&args)
                || super::goal_tools::help_selected(&args)
                || super::recall_tools::help_selected(&args)
                || super::history_tools::help_selected(&args)
                || super::root_tools::help_selected(&args)
            {
                return super::plan_tools::call_help_tool(
                    self, session, run, step, slot, args, None,
                )
                .await;
            }
            (
                args.clone(),
                Some(super::plan_tools::HelpResult::Legacy(args)),
            )
        };
        if super::root_tools::NAMES.contains(&slot.name.as_str()) {
            return super::root_tools::call(self, session, run, step, slot, args).await;
        }
        if matches!(
            slot.name.as_str(),
            crate::history_access::shared_context::OPEN
                | crate::history_access::shared_context::GET
        ) {
            return super::shared_context::call(self, session, run, step, slot, snapshot, args)
                .await;
        }
        if super::history_tools::NAMES.contains(&slot.name.as_str()) {
            return super::history_tools::call(self, session, run, step, slot, snapshot, args)
                .await;
        }
        if crate::recall::NAMES.contains(&slot.name.as_str()) {
            if !step.settings.compaction.enabled {
                return self
                    .tool_rejection(session, slot, "recall_disabled", false)
                    .await;
            }
            return super::recall_tools::call(self, session, run, step, slot, args).await;
        }
        if super::goal_tools::NAMES.contains(&slot.name.as_str()) {
            if !step.goal_available {
                return self
                    .tool_rejection(session, slot, "unknown_tool", true)
                    .await;
            }
            return super::goal_tools::call(self, session, run, step, slot, args).await;
        }
        if super::progress::NAMES.contains(&slot.name.as_str()) {
            return super::progress::call(self, session, run, step, slot, args).await;
        }
        if matches!(slot.name.as_str(), "task.plan.get" | "task.plan.set") {
            // Plan tools are owned by RuntimeService and audited through the
            // same intent/started/result chain, but never reach ToolHost.
            return super::plan_tools::call_plan_tool(self, session, run, step, slot, args).await;
        }
        if super::kb_tools::KB_TOOL_NAMES.contains(&slot.name.as_str())
            || super::kb_tools::global::NAMES.contains(&slot.name.as_str())
            || super::kb_tools::global::WRITE_NAMES.contains(&slot.name.as_str())
        {
            // Runtime owns KB audit and admission. Model-facing KB tools
            // only read or stage candidates for individual human review.
            if !self.kb_available() {
                return self
                    .tool_rejection(session, slot, "unknown_tool", true)
                    .await;
            }
            return super::kb_tools::call(self, session, run, step, slot, args).await;
        }
        if slot.name == "web.search" {
            return super::search_tools::call(self, session, run, step, slot, args).await;
        }
        if slot.name == super::skills::TOOL_NAME {
            if !step.skills.available() {
                return self
                    .tool_rejection(session, slot, "unknown_tool", true)
                    .await;
            }
            return super::skills::call(self, session, run, step, slot, args).await;
        }
        // Frozen built-in help passed the owning snapshot's name mapping and
        // already carries canonical ToolHost arguments.
        let args = if matches!(&help_result, Some(super::plan_tools::HelpResult::Frozen(_))) {
            args
        } else {
            match decode_wire_arguments(&slot.name, args) {
                Ok(value) => value,
                Err(error) => {
                    return self
                        .tool_rejection(session, slot, error.code, error.format_error)
                        .await;
                }
            }
        };
        if slot.name == super::questions::TOOL_NAME {
            return super::questions::call(self, session, run, step, slot, args).await;
        }
        if slot.name == "job.read" {
            return super::job_tools::call(self, session, run, step, slot, args).await;
        }
        let host = if !step.approval_only
            && !self.session_team_read_only(session)
            && matches!(slot.name.as_str(), "file.read" | "document.inspect")
            && let Some(path) = args["path"].as_str().map(std::path::PathBuf::from)
            && self.tools.outside_workspace(&path)
        {
            let tools = self.tools.clone();
            let extra_roots = step
                .settings
                .skills
                .extra_dirs
                .values()
                .cloned()
                .collect::<Vec<_>>();
            match tokio::task::spawn_blocking(move || {
                if extra_skill_root_contains(&path, &extra_roots) {
                    return Err(crate::tools::ToolError::new("sensitive_path_denied", false));
                }
                tools.selected_file_reader(&path)
            })
            .await
            .map_err(|_| problem("file read preparation failed"))?
            {
                Ok(reader) => Arc::new(reader),
                Err(error) => {
                    return self
                        .settle_tool_rejection(
                            session,
                            slot,
                            error.rejection_result(),
                            error.format_error,
                        )
                        .await;
                }
            }
        } else {
            self.tools.clone()
        };
        let tools = host.clone();
        let call_id = slot.call_id;
        let name = slot.name.clone();
        let prepared = if name == "document.inspect" && args.get("document_id").is_some() {
            if !step.document_sources || step.approval_only || !step.model.capabilities.tools {
                return self
                    .tool_rejection(session, slot, "document_attachment_unavailable", false)
                    .await;
            }
            let cancel = self.token(session, run)?;
            let deadline = Instant::now() + self.remaining(session, run)?;
            let store = self.store.clone();
            let workspace = self.workspace_gate.clone();
            let access = self.history_access.get().cloned();
            tokio::task::spawn_blocking(move || {
                let document = tools.document_inspect_id(&args)?.ok_or_else(|| {
                    crate::tools::ToolError::new("document_attachment_unavailable", false)
                })?;
                let (bound, shared) =
                    with_document_store(&store, &cancel, deadline, |store, check| {
                        let selected = match &access {
                            Some(a) => a.discovered_document(session, document)?,
                            None => None,
                        };
                        let owner = selected.as_ref().map_or(session, |(source, _)| *source);
                        let bound = store.bind_consumed_input_document(owner, document, check)?;
                        if selected
                            .as_ref()
                            .is_some_and(|(_, digest)| *digest != bound.document.asset.sha256)
                        {
                            return Err(crate::document_uploads::unavailable());
                        }
                        Ok((bound, selected))
                    })?;
                let source = bound.clone();
                let read = Box::new(move |cancel: &CancellationToken, deadline| {
                    let lease = workspace.execute().map_err(|_| {
                        crate::tools::ToolError::new("document_attachment_unavailable", false)
                    })?;
                    let bytes = with_document_store(&store, cancel, deadline, |store, check| {
                        store.read_bound_input_document(&source, &|| {
                            check()?;
                            if let Some(selected) = &shared
                                && access
                                    .as_ref()
                                    .ok_or_else(crate::document_uploads::unavailable)?
                                    .discovered_document(session, document)?
                                    .as_ref()
                                    != Some(selected)
                            {
                                return Err(crate::document_uploads::unavailable());
                            }
                            Ok(())
                        })
                    })?;
                    Ok((bytes, lease))
                });
                tools.prepare_bound_document_inspect(call_id, args, bound, read)
            })
            .await
        } else {
            // Preparation may inspect metadata but cannot create/truncate targets.
            if matches!(name.as_str(), "command.execute" | "job.start") {
                let cancel = self.token(session, run)?;
                let deadline = Instant::now() + self.remaining(session, run)?;
                let mode = self.session_permission_mode(session);
                prepare_command_on_worker(&cancel, deadline, move |cancel| {
                    tools.prepare_with_mode(call_id, &name, args, mode, &cancel, deadline)
                })
                .await
            } else {
                tokio::task::spawn_blocking(move || tools.prepare(call_id, &name, args)).await
            }
        }
        .map_err(|_| problem("tool prepare worker failed"))?;
        let prepared = match prepared {
            Ok(p) => p,
            Err(e) => {
                return self
                    .settle_tool_rejection(session, slot, e.rejection_result(), e.format_error)
                    .await;
            }
        };
        self.execute_prepared(
            session,
            run,
            step,
            slot,
            host,
            prepared,
            None,
            help_result,
            None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn execute_prepared(
        self: &Arc<Self>,
        session: Uuid,
        run: Uuid,
        step: &Step,
        slot: &CallSlot,
        host: Arc<ToolHost>,
        prepared: crate::tools::PreparedTool,
        root: Option<super::root_tools::EffectContext>,
        help_result: Option<super::plan_tools::HelpResult>,
        remote: Option<crate::remote_ssh::CapturedRemoteSsh>,
    ) -> Result<(), RpcError> {
        let call_id = slot.call_id;
        let read_only = self.session_team_read_only(session);
        // Fail closed before intent or approval when the target introduces a
        // new/changed/removed rule set. This denial has no execution effect.
        if root.is_none()
            && remote.is_none()
            && let Some(outcome) = instructions::write_rejection(self, step, &prepared).await?
        {
            return self.settle(session, slot, outcome, false, false).await;
        }
        let hash = if let Some(root) = &root {
            crate::compaction::digest(&encode(
                &json!({"root":root.source,"tool":slot.name,"arguments":tool_description::business_arguments(&slot.raw_arguments),"base_plan_hash":prepared.digest}),
            )?)
        } else {
            prepared.digest.clone()
        };
        let mut plan = json!({"call_id":call_id,"name":slot.name,"arguments":prepared.arguments,"risk":prepared.risk,"risk_reasons":prepared.risk_reasons,"summary":prepared.summary,"plan_hash":hash});
        let mut intent = json!({"run_id":run,"step_id":step.id,"call_id":call_id,"plan_hash":hash});
        if let Some(root) = &root {
            plan["root"] = json!(root.source);
            plan["arguments"]["root_id"] = json!(root.source.root_id);
            intent["root_instruction_scopes"] = json!(super::root_rules::Observation {
                source: root.source.clone(),
                scopes: instructions::durable_scopes(&prepared)
            });
        } else {
            intent["instruction_scopes"] = json!(instructions::durable_scopes(&prepared));
        }
        if let Some(capture) = &remote {
            plan["ssh"] = json!(capture.source);
        }
        // The prepared command seal already binds these resolved directories and execution boundaries.
        if let Some(boundaries) = host.approval_command_execution_boundaries(&prepared) {
            plan["command_execution_boundaries"] = json!(boundaries);
        }
        if let Some(cwds) = host.approval_command_cwds(&prepared) {
            plan["command_cwds"] = json!(cwds.iter().map(|p| p.to_str()).collect::<Vec<_>>());
        }
        let mode = self.session_permission_mode(session);
        if root.is_none() && remote.is_none() {
            plan["permission_mode"] = json!(mode);
        }
        intent["plan"] = plan.clone();
        self.append(session, "tool.intent", intent).await?;

        let force_manual = {
            let c = self.lock();
            c.sessions.get(&session).is_some_and(|s| s.force_manual)
        };
        let local = root.is_none() && remote.is_none() && !read_only;
        let route = prepared_approval_route(&prepared, mode, local, force_manual, || {
            self.eligible_review(session, step)
        });
        let ApprovalOutcome {
            allowed,
            human,
            format_rejected,
        } = self
            .approve_plan(session, run, step, slot, &plan, route)
            .await?;
        if !allowed {
            return self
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
                    // approval_evaluation already owns the format count.
                    false,
                )
                .await;
        }
        if let Some(root) = &root {
            let access = self
                .history_access
                .get()
                .ok_or_else(|| problem("workspace roots unavailable"))?;
            if access
                .admit_bound_root_operation(
                    root.workspace,
                    session,
                    &root.source,
                    prepared.name.as_str(),
                    &host,
                )
                .is_err()
            {
                return self
                    .policy_rejection(session, slot, "workspace_root_scope_revoked")
                    .await;
            }
            // Human/automatic approval can take time. It authorizes the frozen
            // plan, never rules added or changed while approval was pending.
            if let Some(outcome) = instructions::write_rejection_for_scopes(self, step, &[]).await?
            {
                return self.settle(session, slot, outcome, false, false).await;
            }
            if let Some(outcome) = super::root_rules::write_rejection(
                self,
                session,
                run,
                step,
                slot,
                &root.source,
                host.clone(),
                &prepared,
            )
            .await?
            {
                return self.settle(session, slot, outcome, false, false).await;
            }
        }
        if let Some(capture) = &remote {
            self.history_access
                .get()
                .ok_or_else(|| problem("SSH authority unavailable"))?
                .check_bound_remote_ssh(capture.source.workspace_id, session, capture)?;
        }
        // Automatic approval may have escalated since the initial policy check.
        let manual = {
            let c = self.lock();
            c.sessions.get(&session).is_some_and(|s| s.force_manual)
        };
        // Help is never an escape hatch for the forced-manual state.
        if human && slot.name != "help" && manual {
            self.append(
                session,
                "audit.note",
                json!({"action":"manual_escalation_cleared","call_id":call_id,"run_id":run}),
            )
            .await?;
            let mut c = self.lock();
            let s = c.sessions.get_mut(&session).unwrap();
            s.force_manual = false;
            s.format_failures = 0;
        }
        self.wait_control(session, run, step.id).await?;
        // Approval authorizes the frozen plan. A rule can change while the
        // operator or approval model is deciding.
        if root.is_none()
            && remote.is_none()
            && (human || prepared.risk != Risk::Allow)
            && let Some(outcome) = instructions::write_rejection(self, step, &prepared).await?
        {
            return self.settle(session, slot, outcome, false, false).await;
        }
        self.append(session,"tool.started",json!({"run_id":run,"step_id":step.id,"call_id":call_id,
            "generation":self.generation,"plan_hash":hash,"meaning":"durable_admission_may_start_not_effect_proof"})).await?;
        self.wait_control(session, run, step.id).await?;
        {
            let mut c = self.lock();
            c.sessions
                .get_mut(&session)
                .unwrap()
                .owner
                .as_mut()
                .unwrap()
                .permits
                .insert(call_id, hash.clone());
        }
        let start = self.tool_start(
            session,
            run,
            step.id,
            call_id,
            hash,
            slot.name == "job.start",
        );
        let admitted = Arc::new(OnceLock::new());
        let start = if let Some(root) = &root {
            root.start(self, session, &slot.name, start, admitted.clone())?
        } else {
            start
        };
        let start = if let Some(capture) = &remote {
            super::ssh_tools::start(self, session, capture.clone(), start)?
        } else {
            start
        };
        if slot.name == "job.start" {
            let outcome = match self.jobs() {
                Some(jobs) => match jobs.start(session, prepared, start).await {
                    Ok(job) => ToolOutcome {
                        status: "completed".into(),
                        effect: "confirmed".into(),
                        result: json!({"code":"job_accepted","job":job}),
                        artifacts: Vec::new(),
                    },
                    Err(error) if error.code == STORAGE_ERROR => return Err(error),
                    Err(error) => ToolOutcome {
                        status: "failed".into(),
                        effect: "none".into(),
                        result: json!({"code":"job_start_rejected","reason":error.message}),
                        artifacts: Vec::new(),
                    },
                },
                None => synthetic("background_jobs_unavailable", "none"),
            };
            return self.settle(session, slot, outcome, false, false).await;
        }
        let cancel = self.token(session, run)?;
        // Sample before querying remaining so lock/dispatch delay cannot extend the budget.
        let sampled_at = Instant::now();
        let remaining = self.remaining(session, run)?;
        let not_after = sampled_at
            .checked_add(remaining)
            .ok_or_else(|| problem("turn deadline cannot be represented"))?;
        let remote_lease = if remote.is_some() {
            Some(Arc::new(self.workspace_gate.observe()?))
        } else {
            None
        };
        let execute = async {
            if let Some(capture) = &remote {
                let execution = crate::tools::SshReadOnlyExecution {
                    cancel: cancel.clone(),
                    start,
                    check: super::ssh_tools::check(
                        self,
                        session,
                        run,
                        step.id,
                        capture.clone(),
                        cancel.clone(),
                        not_after,
                    )?,
                    run_not_after: not_after,
                    workspace: remote_lease.as_ref().unwrap().clone(),
                };
                match slot.name.as_str() {
                    "ssh.exec" => Ok(host.execute_ssh_exec(prepared, execution).await),
                    "ssh.write" => Ok(host.execute_ssh_write(prepared, execution).await),
                    _ => Ok(host.execute_ssh_readonly(prepared, execution).await),
                }
            } else if slot.name == "command.execute" && root.is_none() && self.jobs().is_some() {
                match self
                    .jobs()
                    .unwrap()
                    .foreground(
                        session,
                        prepared,
                        start,
                        cancel.clone(),
                        not_after,
                        crate::jobs::FOREGROUND_WAIT,
                    )
                    .await
                {
                    Ok(outcome) => Ok(outcome),
                    Err(error) if error.code == STORAGE_ERROR => Err(error),
                    Err(error) => Ok(ToolOutcome {
                        status: "failed".into(),
                        effect: "none".into(),
                        result: json!({"code":"command_start_rejected","reason":error.message}),
                        artifacts: Vec::new(),
                    }),
                }
            } else {
                Ok(host
                    .execute_with_deadline_and_revocation(
                        prepared,
                        cancel.clone(),
                        start,
                        not_after,
                        self.storage_poisoned.clone(),
                    )
                    .await)
            }
        };
        tokio::pin!(execute);
        // Do not drop ToolHost on cancellation: collect its factual outcome and
        // artifacts. The tool owns bounded cancellation/child cleanup.
        let (mut outcome, timer_recorded_budget) = tokio::select! {
            result=&mut execute=>(result?,false),
            _=tokio::time::sleep_until(tokio::time::Instant::from_std(not_after))=>{
                self.flag(session,ControlFlag::BudgetExhausted).await?;cancel.cancel();(execute.await?,true)
            }
        };
        if !timer_recorded_budget && Instant::now() >= not_after {
            self.flag(session, ControlFlag::BudgetExhausted).await?;
        }
        if let Some(super::plan_tools::HelpResult::Frozen(frozen)) = help_result {
            if outcome.status == "completed" {
                outcome = frozen;
            }
        } else if let Some(super::plan_tools::HelpResult::Legacy(help_args)) = help_result {
            let web_read_available = !read_only
                && super::web_read_tools::visible_for_step(self, session, run, step).await?;
            let ssh_available = super::ssh_tools::available_for_step(self, session, step);
            super::plan_tools::augment_generic_help(
                self,
                &mut outcome,
                &help_args,
                read_only,
                step.goal_available,
                step.skills.available(),
                step.settings.compaction.enabled,
                super::history_tools::Visibility::current(self, session, step),
                web_read_available,
                if !read_only
                    && super::root_image_tools::visible_for_step(self, session, run, step).await?
                {
                    step.root_image_read
                } else {
                    None
                },
                ssh_available,
                ssh_available && step.ssh_exec,
                ssh_available && step.ssh_write,
            );
            if !read_only
                && step.document_sources
                && let Some(tools) = outcome
                    .result
                    .get_mut("tools")
                    .and_then(Value::as_array_mut)
            {
                crate::tools::enable_document_inspect_attachment(tools);
            }
            super::plan_tools::wire_legacy_help(&mut outcome);
        }
        if let Some(root) = &root
            && let Some(grants) = admitted.get()
        {
            let mut bytes = encode(&outcome.result)?;
            if bytes.len() > 65536 {
                // JSON escaping can make two bounded stream previews exceed
                // the result limit. Preserve business/exit/cleanup facts, and
                // spill any complete preview that lacks an existing artifact.
                if let Some(scripts) = outcome.result["scripts"].as_array_mut() {
                    for script in scripts {
                        for name in ["stdout", "stderr"] {
                            let stream = &mut script[name];
                            if let Some(preview) = stream["preview"].as_str() {
                                if stream.get("artifact").is_none()
                                    && stream["bytes"].as_u64() == Some(preview.len() as u64)
                                    && stream["sha256"]
                                        == json!(crate::compaction::digest(preview.as_bytes()))
                                {
                                    let artifact = crate::tools::Artifact {
                                        bytes: preview.as_bytes().to_vec(),
                                        sha256: crate::compaction::digest(preview.as_bytes()),
                                        media_type: "text/plain; charset=utf-8".into(),
                                    };
                                    stream["artifact"] = json!({"sha256":artifact.sha256,"bytes":artifact.bytes.len(),"media_type":artifact.media_type});
                                    outcome.artifacts.push(artifact);
                                }
                                stream["preview"] = json!("");
                                stream["preview_truncated"] = json!(true);
                            }
                        }
                    }
                }
                outcome.result["result_preview_omitted"] = json!(true);
                outcome.result["original_result_sha256"] = json!(crate::compaction::digest(&bytes));
                outcome.result["original_result_bytes"] = json!(bytes.len());
                bytes = encode(&outcome.result)?;
                if bytes.len() > 65536 {
                    return Err(problem("attached-root result metadata exceeds its bound"));
                }
            }
            super::root_rules::record(
                self,
                session,
                run,
                step.id,
                call_id,
                &slot.name,
                root.workspace,
                [crate::history_access::SourcePermission::Root(
                    root.source.clone(),
                )]
                .into(),
                grants,
                &bytes,
            )
            .await?;
        }
        if let Some(capture) = remote.clone()
            && outcome.status == "completed"
        {
            return super::ssh_tools::publish(
                self,
                session,
                run,
                step,
                slot,
                vec![capture],
                outcome,
                cancel.clone(),
                not_after,
            )
            .await;
        }
        let format_error = outcome.result["format_error"] == true;
        let layer_failure = outcome.status == "failed";
        self.settle(session, slot, outcome, layer_failure, format_error)
            .await
    }

    pub(crate) fn foreground_promotion_blocked(&self, session: Uuid) -> bool {
        self.lock()
            .sessions
            .get(&session)
            .is_none_or(|state| state.controls.user_stopped || !state.is_active())
    }

    // This callback is consumed by ToolHost at the actual read/write/spawn boundary.
    pub(super) fn tool_start(
        self: &Arc<Self>,
        session: Uuid,
        run: Uuid,
        step_id: Uuid,
        call_id: Uuid,
        hash: String,
        background: bool,
    ) -> crate::tools::StartFn {
        let service = self.clone();
        let generation = self.generation;
        Box::new(move || {
            // Synchronous, one-shot, no fsync/await. ToolHost invokes this at the
            // actual read/write/spawn boundary, not when its future is queued.
            if !service.available() {
                return Err(ToolError::new("runtime_unavailable", false));
            }
            if let Some(access) = service.history_access.get() {
                access
                    .check_loaded_consumer(session)
                    .map_err(|_| ToolError::new("session_history_context_revoked", false))?;
            }
            let mut c = service.lock();
            let s = c
                .sessions
                .get_mut(&session)
                .ok_or_else(|| ToolError::new("owner_ended", false))?;
            let lifecycle_active = s.is_active();
            let o = s
                .owner
                .as_mut()
                .ok_or_else(|| ToolError::new("owner_ended", false))?;
            if service.is_poisoned()
                || o.run != run
                || o.generation != generation
                || o.step != Some(step_id)
                || o.cancel.is_cancelled()
                || s.control_pending
                || s.management.is_some()
                || !lifecycle_active
                || s.controls.needs_review
                || s.controls.budget_exhausted
                || (background && s.controls.user_stopped)
                || (s.controls.user_stopped
                    && !(s.stop == Some(StopMode::Boundary) && s.stop_after == Some(step_id)))
                || o.elapsed() >= Duration::from_secs(o.settings.max_turn_seconds)
                || (o.settings.max_tool_calls != 0
                    && o.tools > u64::from(o.settings.max_tool_calls))
            {
                return Err(ToolError::new("admission_revoked", false));
            }
            if o.permits.remove(&call_id).as_deref() != Some(hash.as_str()) {
                return Err(ToolError::new("invalid_one_shot_plan", false));
            }
            Ok(())
        })
    }

    pub(super) async fn tool_rejection(
        &self,
        session: Uuid,
        slot: &CallSlot,
        code: &str,
        format_error: bool,
    ) -> Result<(), RpcError> {
        self.settle_tool_rejection(
            session,
            slot,
            json!({"code":code,"format_error":format_error}),
            format_error,
        )
        .await
    }

    async fn settle_tool_rejection(
        &self,
        session: Uuid,
        slot: &CallSlot,
        result: Value,
        format_error: bool,
    ) -> Result<(), RpcError> {
        self.settle(
            session,
            slot,
            ToolOutcome {
                status: "failed".into(),
                effect: "none".into(),
                result,
                artifacts: Vec::new(),
            },
            true,
            format_error,
        )
        .await
    }

    /// A policy denial is not a malformed tool call and must not contribute to
    /// the layer-failure/format-failure/force-manual counters.
    pub(super) async fn policy_rejection(
        &self,
        session: Uuid,
        slot: &CallSlot,
        code: &str,
    ) -> Result<(), RpcError> {
        self.settle(
            session,
            slot,
            ToolOutcome {
                status: "denied".into(),
                effect: "none".into(),
                result: json!({"code":code,"format_error":false}),
                artifacts: Vec::new(),
            },
            false,
            false,
        )
        .await
    }

    pub(super) async fn settle(
        &self,
        session: Uuid,
        slot: &CallSlot,
        outcome: ToolOutcome,
        layer_failure: bool,
        format_error: bool,
    ) -> Result<(), RpcError> {
        self.settle_inner(session, slot, outcome, layer_failure, format_error, None)
            .await
    }

    pub(super) async fn settle_root_document(
        &self,
        session: Uuid,
        slot: &CallSlot,
        outcome: ToolOutcome,
        publication: RootDocumentPublication,
    ) -> Result<(), RpcError> {
        self.settle_inner(session, slot, outcome, false, false, Some(publication))
            .await
    }

    async fn settle_inner(
        &self,
        session: Uuid,
        slot: &CallSlot,
        outcome: ToolOutcome,
        layer_failure: bool,
        format_error: bool,
        publication: Option<RootDocumentPublication>,
    ) -> Result<(), RpcError> {
        let id = slot.primary_result_event_id;
        let existing = self.db(move |s| s.event_status(session, id)).await?;
        if publication.is_some() && (existing.is_some() || !outcome.artifacts.is_empty()) {
            self.poison();
            return Err(problem(
                "root document result identity or artifact conflict",
            ));
        }
        let mut assets = Vec::new();
        for artifact in outcome.artifacts {
            if digest(&artifact.bytes) != artifact.sha256 {
                self.poison();
                return Err(problem("tool artifact hash mismatch"));
            }
            let reference = self.asset(artifact.bytes).await?;
            if reference.sha256 != artifact.sha256 {
                self.poison();
                return Err(problem("persisted artifact hash mismatch"));
            }
            assets.push(json!({"asset":reference,"media_type":artifact.media_type}));
        }
        let result = outcome.result;
        let instruction_scopes = result.pointer("/project_instructions/scope_dirs").cloned();
        let root_instruction_scopes = result.get("root_instruction_scopes").cloned();
        let normalized = json!({"status":outcome.status,"effect":outcome.effect,"result":result,"artifacts":assets});
        if let Some(existing) = existing {
            if existing.kind != "tool.result"
                || existing.payload["call_id"] != slot.call_id.to_string()
            {
                self.poison();
                return Err(problem("primary result identity conflict"));
            }
            self.append(
                session,
                "tool.late_evidence",
                json!({"call_id":slot.call_id,"primary_result_event_id":id,"evidence":normalized}),
            )
            .await?;
            if outcome.effect == "unknown" {
                self.flag(session, ControlFlag::NeedsReview).await?;
            }
            return Ok(());
        }
        let message = json!({"role":"tool","tool_call_id":slot.provider_tool_id,
            "content":serde_json::to_string(&normalized).map_err(|_|problem("result encoding"))?});
        let mut payload = json!({"call_id":slot.call_id,"primary_result_event_id":id,"provider_tool_id":slot.provider_tool_id,
            "status":outcome.status,"effect":outcome.effect,"tool_layer_failure":layer_failure,"format_error":format_error});
        if slot.name == "history.artifact.get"
            && outcome.status == "completed"
            && let Some(receipt) = normalized["result"].get("original_image_receipt")
        {
            payload["original_image_receipt"] = receipt.clone();
        }
        if let Some(scopes) = instruction_scopes {
            payload["instruction_scopes"] = scopes;
        }
        if let Some(scopes) = root_instruction_scopes {
            payload["root_instruction_scopes"] = scopes;
        }
        if publication.is_some() {
            // Bounded root document results stay inline. A missed publication
            // deadline must not leave a parsed body in an unreferenced asset.
            payload["message"] = message;
        } else {
            self.attach_message(&mut payload, message).await?;
        }
        self.append_id_before(session, id, "tool.result", payload, publication)
            .await?;
        if slot.name == "job.read" {
            // A receipt, not an in-memory read, acknowledges a terminal job.
            // This also replays during recovery if we crash immediately above.
            self.db(move |store| store.reconcile_job_notice_reads(session))
                .await?;
        }
        {
            let mut c = self.lock();
            let s = c.sessions.entry(session).or_default();
            if layer_failure {
                s.failures = s.failures.saturating_add(1);
            } else if outcome.status == "completed" {
                // Successful tool-layer settlement breaks the streak, even
                // when the command's business result is a nonzero exit code.
                // Denials/cancellations are neutral, not successful execution.
                s.failures = 0;
                s.help_reminded_failures = 0;
            }
            if format_error {
                s.format_failures = s.format_failures.saturating_add(1);
                if s.format_failures >= 3 {
                    s.force_manual = true;
                }
            }
        }
        if outcome.effect == "unknown" {
            self.flag(session, ControlFlag::NeedsReview).await?;
        }
        Ok(())
    }
}

#[cfg(all(test, target_os = "linux", not(target_env = "uclibc")))]
mod tests {
    use super::*;
    use crate::tools::{ExecutorSpec, ToolSettings};

    #[test]
    fn bash_view_keeps_core_approval_precedence() {
        let project = tempfile::tempdir().unwrap();
        let mut settings = ToolSettings::default();
        for name in ["bash", "printf"] {
            settings.executors.insert(
                name.into(),
                ExecutorSpec {
                    program: std::path::Path::new("/usr/bin").join(name),
                    env_allowlist: vec![],
                },
            );
        }
        let host = ToolHost::new(project.path(), settings).unwrap();
        if host.context_info()["local_command_os_sandbox_available"] != true
            || !crate::sandbox_launch_fds::bwrap_advertises_read_only_fd_mounts()
        {
            eprintln!(
                "Bubblewrap runtime or --ro-bind-fd unavailable: skipping Bash view Core test"
            );
            return;
        }
        let bash = json!({"executor":"bash", "args":["-lc","printf '%s' fixture | wc -c"]});
        let prepare = |name, mode, scripts| {
            host.prepare_with_mode(
                Uuid::new_v4(),
                name,
                json!({"scripts":scripts}),
                mode,
                &CancellationToken::new(),
                Instant::now() + Duration::from_secs(10),
            )
            .unwrap()
        };
        let route = |plan: &PreparedTool, mode, local, force_manual| {
            prepared_approval_route(plan, mode, local, force_manual, || {
                panic!("a Core policy route, not AI review, must decide")
            })
        };
        for (tool, mode, expected) in [
            (
                "command.execute",
                PermissionMode::ReadOnly,
                "os_sandboxed_read_only_workspace_command",
            ),
            (
                "job.start",
                PermissionMode::WorkspaceWrite,
                "os_sandboxed_workspace_command",
            ),
        ] {
            let plan = prepare(tool, mode, json!([bash]));
            assert!(matches!(
                route(&plan, mode, true, false),
                ApprovalRoute::Rule { category: "workspace_sandbox_policy", reason }
                    if reason == expected
            ));
            assert!(matches!(
                route(&plan, mode, true, true),
                ApprovalRoute::Human("format_failure_escalation")
            ));
            assert!(matches!(
                route(&plan, mode, false, false),
                ApprovalRoute::Human("cross_workspace_policy")
            ));
        }
        let mode = PermissionMode::WorkspaceWrite;
        let mixed = prepare(
            "job.start",
            mode,
            json!([bash, {"executor":"printf", "args":["credential"]}]),
        );
        assert!(matches!(
            route(&mixed, mode, true, false),
            ApprovalRoute::Human("core_manual_policy")
        ));
    }

    #[test]
    fn full_access_waives_only_ordinary_local_host_approval() {
        let project = tempfile::tempdir().unwrap();
        let protected = project.path().join("fixture-protected");
        std::fs::create_dir(&protected).unwrap();
        let mut settings = ToolSettings::default();
        settings.executors.insert(
            "printf".into(),
            ExecutorSpec {
                program: "/usr/bin/printf".into(),
                env_allowlist: vec![],
            },
        );
        let mut host = ToolHost::new(project.path(), settings).unwrap();
        host.protect(&protected).unwrap();
        let mode = PermissionMode::DangerFullAccess;
        let prepare = |name, scripts| {
            host.prepare_with_mode(
                Uuid::new_v4(),
                name,
                json!({"scripts": scripts}),
                mode,
                &CancellationToken::new(),
                Instant::now() + Duration::from_secs(10),
            )
            .unwrap()
        };
        let route = |plan: &PreparedTool, local, force_manual| {
            prepared_approval_route(plan, mode, local, force_manual, || {
                panic!("fixture must take a Core policy route")
            })
        };
        let script = |arg| json!({"executor": "printf", "args": [arg]});
        for name in ["command.execute", "job.start"] {
            let ordinary = prepare(name, json!([script("fixture")]));
            assert!(matches!(
                route(&ordinary, true, false),
                ApprovalRoute::Rule {
                    category: "full_access_policy",
                    reason: "local_full_access"
                }
            ));
            assert!(matches!(
                route(&ordinary, true, true),
                ApprovalRoute::Human("format_failure_escalation")
            ));
            assert!(matches!(
                route(&ordinary, false, false),
                ApprovalRoute::Human("core_manual_policy")
            ));

            // These are inert printf arguments. The tests only prepare and
            // select a route, never start a subprocess or contact a model.
            for (arg, reason) in [
                ("delete", "command_deletion"),
                ("../fixture-only", "command_cross_workspace"),
                ("credential", "command_credentials"),
                ("fixture-protected/sentinel", "command_protected_target"),
                ("chmod", "command_privilege_or_permissions"),
            ] {
                let mixed = prepare(name, json!([script("fixture"), script(arg)]));
                assert!(
                    mixed.risk_reasons.iter().any(|item| item == reason),
                    "{name}: {reason}"
                );
                for force_manual in [false, true] {
                    assert!(
                        matches!(
                            route(&mixed, true, force_manual),
                            ApprovalRoute::Human("core_manual_policy")
                        ),
                        "{name}: {reason}"
                    );
                }
            }
        }

        let confined = host
            .prepare(
                Uuid::new_v4(),
                "file.write",
                json!({"path": "fixture.txt", "content": "fixture", "create_new": true}),
            )
            .unwrap();
        assert!(matches!(
            route(&confined, true, false),
            ApprovalRoute::Rule {
                category: "workspace_builtin_policy",
                ..
            }
        ));
        assert!(matches!(
            route(&confined, false, false),
            ApprovalRoute::Human("cross_workspace_policy")
        ));
    }
}
