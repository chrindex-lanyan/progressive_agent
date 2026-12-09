//! Direct team lifecycle primitives (`team.spawn`, `team.archive`), session
//! team mode control, and single-turn legacy RPC member invocation.
use super::*;

pub(super) use crate::team::{ARCHIVE_TOOL, LEGACY_CREATION_TOOL, SPAWN_TOOL};

pub(super) const TEAM_MGMT_NAMES: [&str; 2] = [SPAWN_TOOL, ARCHIVE_TOOL];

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

fn has_spawn_or_legacy_creation(tools: &[Value]) -> bool {
    frozen_team_tool(tools, SPAWN_TOOL).is_some()
        || frozen_team_tool(tools, LEGACY_CREATION_TOOL).is_some()
}

pub(super) fn dynamic_team_tools(config: &ProviderConfig) -> bool {
    config.responses_dynamic_tools && crate::providers::continuation::enabled(config)
}

fn protected_team_change() -> RpcError {
    RpcError::new(
        crate::wire::CONFLICT,
        "This session cannot change team tools without invalidating protected continuation; create a new session.",
    )
    .with_data(json!({"code":"team_tools_protected_continuation"}))
}

fn format_available_models(models: &[Value]) -> String {
    let mut parts = Vec::new();
    for model in models.iter().take(24) {
        let Some(provider_id) = model["provider_id"].as_str() else {
            continue;
        };
        let Some(model_id) = model["model_id"].as_str() else {
            continue;
        };
        let mut entry = format!("{provider_id}/{model_id}");
        let mut notes = Vec::new();
        if model["tools"] == false {
            notes.push("text-only".to_owned());
        }
        if let Some(levels) = model["thinking_levels"].as_array()
            && !levels.is_empty()
        {
            let joined: Vec<&str> = levels.iter().filter_map(Value::as_str).collect();
            if !joined.is_empty() {
                notes.push(format!("thinking:{}", joined.join("|")));
            }
        }
        if !notes.is_empty() {
            entry.push_str(&format!(" ({})", notes.join(", ")));
        }
        parts.push(entry);
    }
    parts.join("; ")
}

pub(super) fn spawn_definition(max_members: usize, models: &[Value]) -> Value {
    let limit = max_members.clamp(1, crate::team::MAX_TEAM_MEMBERS);
    let summary = format_available_models(models);
    let description = if summary.is_empty() {
        format!(
            "Spawn a named read-only child agent and immediately start it on `task` (non-blocking; call in parallel, up to {limit} active members). Omit provider_id/model_id to inherit the session model."
        )
    } else {
        format!(
            "Spawn a named read-only child agent and immediately start it on `task` (non-blocking; call in parallel, up to {limit} active members). Omit provider_id/model_id to inherit the session model. Models: {summary}."
        )
    };
    json!({"type":"function","function":{
        "name":SPAWN_TOOL,
        "description":description,
        "parameters":{"type":"object","additionalProperties":false,"required":["name","task"],"properties":{
            "name":{"type":"string","minLength":1,"maxLength":64,"description":"Unique active member name."},
            "task":{"type":"string","minLength":1,"maxLength":32768,"description":"Initial task sent immediately to wake this child agent."},
            "context":{"type":"string","maxLength":8192,"description":"Optional role instructions or specialization."},
            "provider_id":{"type":"string","minLength":1,"maxLength":64,"description":"Optional provider ID (must be paired with model_id)."},
            "model_id":{"type":"string","minLength":1,"maxLength":128,"description":"Optional model ID (must be paired with provider_id)."},
            "thinking_level":{"type":"string","minLength":1,"maxLength":64,"description":"Optional thinking depth supported by the chosen or inherited model."}
        }}
    }})
}

pub(super) fn archive_definition() -> Value {
    json!({"type":"function","function":{
        "name":ARCHIVE_TOOL,
        "description":"Archive and cancel an idle child agent, freeing its active member slot and name while preserving read-only history. Rejects busy members.",
        "parameters":{"type":"object","additionalProperties":false,"required":["member_id"],"properties":{
            "member_id":{"type":"string","description":"UUID of an idle active child agent."}
        }}
    }})
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct SpawnArgs {
    name: String,
    task: String,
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
struct ArchiveArgs {
    member_id: Uuid,
}

pub(super) async fn call_management(
    runtime: &Arc<RuntimeService>,
    session: Uuid,
    run: Uuid,
    step: &Step,
    slot: &CallSlot,
    args: Value,
) -> Result<(), RpcError> {
    let force_manual = runtime
        .lock()
        .sessions
        .get(&session)
        .is_some_and(|state| state.force_manual);
    if !step.model.capabilities.tools
        || force_manual
        || runtime.session_team_read_only(session)
        || !runtime.db(move |store| store.team_mode(session)).await?
    {
        let code = if matches!(slot.name.as_str(), SPAWN_TOOL | LEGACY_CREATION_TOOL) {
            "team_creation_disabled"
        } else {
            "team_management_disabled"
        };
        return runtime.policy_rejection(session, slot, code).await;
    }

    match slot.name.as_str() {
        SPAWN_TOOL => call_team_spawn(runtime, session, run, step, slot, args).await,
        ARCHIVE_TOOL => call_team_archive(runtime, session, run, step, slot, args).await,
        _ => {
            runtime
                .policy_rejection(session, slot, "team_tool_not_in_snapshot")
                .await
        }
    }
}

async fn call_team_spawn(
    runtime: &Arc<RuntimeService>,
    session: Uuid,
    run: Uuid,
    step: &Step,
    slot: &CallSlot,
    args: Value,
) -> Result<(), RpcError> {
    let Ok(req) = serde_json::from_value::<SpawnArgs>(args.clone()) else {
        return runtime
            .tool_rejection(session, slot, "invalid_team_spawn_arguments", true)
            .await;
    };
    let explicit_selection = match (req.provider_id, req.model_id) {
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
    if let Err(error) =
        runtime.validate_selection_with_thinking(effective_selection, req.thinking_level.as_deref())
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
    let max_members =
        (runtime.live_settings().max_team_members as usize).clamp(1, crate::team::MAX_TEAM_MEMBERS);
    let operation = slot.call_id;
    let hash = crate::compaction::digest(&encode(&(SPAWN_TOOL, &args))?);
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
                    "name": SPAWN_TOOL,
                    "arguments": args,
                    "risk": "allow",
                    "risk_reasons": ["explicit session team mode"],
                    "summary": "Spawn a child agent and start it on the given task",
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
                "meaning": "session-local child agent spawn",
            }),
        )
        .await?;
    let name = req.name;
    let task = req.task;
    let context = req.context;
    let thinking_level = req.thinking_level;
    let result = super::plan_tools::guarded_data(
        runtime,
        session,
        run,
        step.id,
        operation,
        super::plan_tools::DataGuard {
            plan_hash: &hash,
            write: true,
        },
        async {
            let (saved, message, inserted, roster, active_workers) = runtime
                .db(move |store| {
                    let (saved, message, inserted) = store.spawn_member_from_main(
                        session,
                        &name,
                        explicit_selection.as_ref(),
                        thinking_level.as_deref(),
                        &context,
                        &task,
                        max_members,
                        operation,
                    )?;
                    let (roster, active) = store.team_roster_summary(session)?;
                    Ok((saved, message, inserted, roster, active))
                })
                .await?;
            let _ = runtime.events.send(crate::wire::notification(
                "team.activity",
                json!({"session_id":session,"kind":"member","member_id":saved.id,"status":"created"}),
            ));
            runtime.member_message_committed(session, &message, inserted);
            runtime.notify_member_inbox(session);
            Ok(json!({
                "member_id": saved.id,
                "name": saved.name,
                "message_id": message.id,
                "status": "running",
                "model_selection": saved.model_selection,
                "thinking_level": saved.thinking_level,
                "quota": {"active": active_workers, "max": max_members},
                "roster": roster,
            }))
        },
    )
    .await;
    settle_team_result(runtime, session, slot, result, true, "team_spawn_rejected").await
}

async fn call_team_archive(
    runtime: &Arc<RuntimeService>,
    session: Uuid,
    run: Uuid,
    step: &Step,
    slot: &CallSlot,
    args: Value,
) -> Result<(), RpcError> {
    let Ok(req) = serde_json::from_value::<ArchiveArgs>(args.clone()) else {
        return runtime
            .tool_rejection(session, slot, "invalid_team_archive_arguments", true)
            .await;
    };
    if req.member_id.is_nil() {
        return runtime
            .tool_rejection(session, slot, "invalid_team_archive_arguments", true)
            .await;
    }
    runtime.wait_control(session, run, step.id).await?;
    let max_members =
        (runtime.live_settings().max_team_members as usize).clamp(1, crate::team::MAX_TEAM_MEMBERS);
    let hash = crate::compaction::digest(&encode(&(ARCHIVE_TOOL, &args))?);
    runtime
        .append(
            session,
            "tool.intent",
            json!({
                "run_id": run,
                "step_id": step.id,
                "call_id": slot.call_id,
                "plan": {
                    "call_id": slot.call_id,
                    "name": ARCHIVE_TOOL,
                    "arguments": args,
                    "risk": "allow",
                    "risk_reasons": ["explicit session team mode"],
                    "summary": "Archive and cancel an idle child member",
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
                "call_id": slot.call_id,
                "generation": runtime.generation,
                "plan_hash": hash,
                "meaning": "session-local idle member archival",
            }),
        )
        .await?;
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
            let (archived, roster, active_workers) = runtime
                .db(move |store| {
                    let archived = store.archive_idle_member_from_main(session, member_id)?;
                    let (roster, active) = store.team_roster_summary(session)?;
                    Ok((archived, roster, active))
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
                "member_id": archived.id,
                "name": archived.name,
                "status": "archived",
                "quota": {"active": active_workers, "max": max_members},
                "roster": roster,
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
        "team_archive_rejected",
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
                if has_spawn_or_legacy_creation(&tools) != enabled {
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
                    return Err(protected_team_change());
                }
                let protected = protected_main_snapshot(store, &history, |_| true)?;
                let tool_changed = running.is_none()
                    && !runtime.session_team_read_only(session)
                    && model.as_ref().is_some_and(|model| model.capabilities.tools);
                let may_expose_tools = model.as_ref().is_none_or(|model| model.capabilities.tools);
                if may_expose_tools && let Some((snapshot, message)) = protected {
                    let tools = super::tool_description::frozen_tools(store, snapshot)?;
                    let offered = has_spawn_or_legacy_creation(&tools);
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
        if matches!(
            self.db(move |store| store.has_pending_inputs(session))
                .await,
            Ok(true)
        ) {
            self.kick(session);
        }
        result
    }

    /// Sample spawn, the anchored help entry, and leader communication from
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
            let spawn = mode && !read_only;
            return Ok((spawn, spawn, dispatch && mode));
        }

        let dynamic = dynamic_team_tools(config);
        self.db(move |store| {
            let history = all_events(store, session)?;
            let mode = store.team_mode_from_history(session, &history)?;
            let spawn = mode && !read_only;
            let help = if dynamic && !read_only {
                if let Some((snapshot, _)) = protected_main_snapshot(store, &history, |snapshot| {
                    snapshot.payload["tool_name_mapping"]["help"] == "help"
                })? {
                    let tools = super::tool_description::frozen_tools(store, snapshot)?;
                    frozen_team_tool(&tools, "help")
                        .and_then(|index| tools[index].pointer(TEAM_HELP_ENUM))
                        .and_then(Value::as_array)
                        .is_some_and(|names| {
                            names.iter().any(|wire| {
                                wire.as_str().is_some_and(|name| {
                                    matches!(
                                        core_tool_name(name),
                                        SPAWN_TOOL | LEGACY_CREATION_TOOL
                                    )
                                })
                            })
                        })
                } else {
                    false
                }
            } else {
                spawn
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
            Ok((spawn, help, communication))
        })
        .await
    }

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
    fn spawn_and_archive_enforce_quota_and_idempotency() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let mut store = Storage::open(&temp.path().join("data"), &workspace).unwrap();
        let session = store
            .create_session(Uuid::new_v4(), "team spawn quota")
            .unwrap()
            .id;
        store.set_team_mode(session, true).unwrap();
        let selection = ModelSelection {
            provider_id: "mock".into(),
            model_id: "mock-fast".into(),
        };
        let op = Uuid::new_v4();
        let (first, msg, inserted) = store
            .spawn_member_from_main(
                session,
                "analyst",
                Some(&selection),
                Some("high"),
                "read code",
                "audit src/lib.rs",
                1,
                op,
            )
            .unwrap();
        assert!(inserted);
        assert_eq!(first.thinking_level.as_deref(), Some("high"));
        assert_eq!(msg.content, "audit src/lib.rs");

        // Idempotent retry on same operation_id returns the exact member & message.
        let (retry, retry_msg, retry_inserted) = store
            .spawn_member_from_main(
                session,
                "analyst",
                Some(&selection),
                Some("high"),
                "read code",
                "audit src/lib.rs",
                1,
                op,
            )
            .unwrap();
        assert!(!retry_inserted);
        assert_eq!(retry.id, first.id);
        assert_eq!(retry_msg.id, msg.id);

        // Quota of 1 active worker rejects a second active worker.
        let err = store
            .spawn_member_from_main(
                session,
                "reviewer",
                None,
                None,
                "",
                "audit tests",
                1,
                Uuid::new_v4(),
            )
            .unwrap_err();
        assert_eq!(err.code, crate::wire::CONFLICT);

        // Pending queued delivery makes member busy -> archive rejected.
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

        // Bind and complete the run, then archive frees both quota and name.
        let limits = serde_json::to_value(RuntimeSettings::default().unattended_limits()).unwrap();
        let run = Uuid::new_v4();
        store
            .start_member_message_run(session, run, first.id, &selection, &limits, msg.id)
            .unwrap();
        store
            .complete_member_run_progress(
                session,
                run,
                first.id,
                "done",
                "stop",
                None,
                &crate::team::MemberRunProgress {
                    steps_used: 1,
                    requests_used: 1,
                    tools_used: 0,
                    active_ms: 1,
                },
            )
            .unwrap();
        let archived = store
            .archive_idle_member_from_main(session, first.id)
            .unwrap();
        assert_eq!(archived.status, crate::team::MEMBER_STATUS_STOPPED);

        let (reused, _, _) = store
            .spawn_member_from_main(
                session,
                "analyst",
                None,
                None,
                "round 2",
                "second pass",
                1,
                Uuid::new_v4(),
            )
            .unwrap();
        assert_ne!(reused.id, first.id);
        assert_eq!(reused.name, "analyst");
        assert_eq!(reused.status, crate::team::MEMBER_STATUS_ACTIVE);
    }

    #[test]
    fn spawn_definition_requires_name_and_task_and_lists_models() {
        let def = spawn_definition(
            4,
            &[json!({
                "provider_id": "p",
                "model_id": "m",
                "tools": true,
                "thinking_levels": ["low", "high"],
            })],
        );
        assert_eq!(def["function"]["name"], SPAWN_TOOL);
        assert_eq!(
            def["function"]["parameters"]["required"],
            json!(["name", "task"])
        );
        let desc = def["function"]["description"].as_str().unwrap();
        assert!(desc.contains("up to 4 active members"));
        assert!(desc.contains("p/m (thinking:low|high)"));
    }
}
