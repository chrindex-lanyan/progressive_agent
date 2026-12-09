//! One provider request for one member invocation.
//!
//! This is intentionally not the single-agent turn loop: it has no tool
//! execution, no retries, no compaction and no run/owner admission. It uses
//! the caller’s frozen model or resolves a legacy RPC selection, and performs one
//! `ChatClient::complete` attempt.
use super::*;

pub(super) use crate::team::CREATION_TOOL;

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
        "description":"Register a named team member in this session. For workspace inspection, code review, or parallel multi-agent work, omit task here and send instructions via team_message_send so each member runs concurrently with read-only workspace tools (file_read, file_list, file_glob, file_search, KB). Supplying task runs one synchronous text-only standalone sub-question with no tools.",
        "parameters":{"type":"object","additionalProperties":false,"required":["name"],"properties":{
            "name":{"type":"string","maxLength":64},
            "context":{"type":"string","maxLength":8192},
            "task":{"type":"string","minLength":1,"maxLength":8192,"description":"Optional synchronous text-only task (no tools). Omit task if you will dispatch work via team_message_send with workspace tools. Do not include credentials, private history, or requests for harmful activity."}
        }}
    }})
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateMemberArgs {
    name: String,
    #[serde(default)]
    context: String,
    task: Option<String>,
}

pub(super) async fn call_creation(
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
    if force_manual
        || !step.model.capabilities.tools
        || runtime.session_team_read_only(session)
        || !runtime.db(move |store| store.team_mode(session)).await?
    {
        return runtime
            .policy_rejection(session, slot, "team_creation_disabled")
            .await;
    }
    let Ok(member) = serde_json::from_value::<CreateMemberArgs>(args.clone()) else {
        return runtime
            .tool_rejection(session, slot, "invalid_team_member_arguments", true)
            .await;
    };
    if member
        .task
        .as_ref()
        .is_some_and(|task| task.len() > 8192 || !crate::team::valid_message(task))
    {
        return runtime
            .tool_rejection(session, slot, "invalid_team_member_task", true)
            .await;
    }
    runtime.wait_control(session, run, step.id).await?;
    let model = step.model.clone();
    let parent = runtime.token(session, run)?;
    let deadline = Instant::now()
        .checked_add(runtime.remaining(session, run)?)
        .ok_or_else(|| problem("team task deadline overflow"))?;
    let hash = crate::compaction::digest(&encode(&(CREATION_TOOL, &args))?);
    runtime.append(session, "tool.intent", json!({"run_id":run,"step_id":step.id,"call_id":slot.call_id,
        "plan":{"call_id":slot.call_id,"name":CREATION_TOOL,"arguments":args,"risk":"allow","risk_reasons":["explicit session team mode; optional tool-free task"],"summary":"Register a child member; execute at most one explicitly specified text-only task","plan_hash":hash},"plan_hash":hash})).await?;
    runtime.append(session, "tool.started", json!({"run_id":run,"step_id":step.id,"call_id":slot.call_id,
        "generation":runtime.generation,"plan_hash":hash,"meaning":"bounded session-local registration with optional tool-free child request"})).await?;
    let task = member.task;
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
                .db(move |store| {
                    store.create_member_from_main(session, &member.name, &member.context)
                })
                .await?;
            let _ = runtime.events.send(crate::wire::notification(
                "team.activity",
                json!({
                    "session_id":session,"kind":"member","member_id":saved.id,"status":"created"
                }),
            ));
            let delegation = match task {
                Some(task) => match runtime.run_created_member(session, saved.id, &saved.context, task, model, parent.child_token(), deadline).await {
                    Ok(result) => result,
                    Err(error) => json!({"status":"unavailable","code":error.data.as_ref().and_then(|d| d.get("code")).and_then(Value::as_str).unwrap_or("member_run_unavailable")}),
                },
                None => Value::Null,
            };
            Ok(json!({"member":{"id":saved.id,"name":saved.name,"status":saved.status},"delegation":delegation}))
        },
    )
    .await;
    let (outcome, format_error) = match result {
        Err(outcome) => (outcome, false),
        Ok(Ok(result)) => (
            ToolOutcome {
                status: "completed".into(),
                effect: "write".into(),
                result,
                artifacts: Vec::new(),
            },
            false,
        ),
        Ok(Err(error)) => {
            let uncertain = error.code == STORAGE_ERROR;
            (
                ToolOutcome {
                    status: if uncertain { "unknown" } else { "failed" }.into(),
                    effect: if uncertain { "unknown" } else { "none" }.into(),
                    result: json!({"code":if uncertain {"team_member_storage_uncertain"} else {"team_member_rejected"},"message":error.message}),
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

fn finalize_created_member(
    store: &mut crate::storage::Storage,
    runs: &ActiveRunRegistry,
    (session, run, member): (Uuid, Uuid, Uuid),
    token: &CancellationToken,
    deadline: Instant,
    final_source_allowed: bool,
    response: Result<(ModelSelection, Completion), RpcError>,
) -> Result<(crate::team::FinalizedRun, Option<String>), RpcError> {
    runs.with_terminal_gate(|| {
        if token.is_cancelled() || Instant::now() >= deadline {
            return store
                .fail_member_run_v2(
                    session,
                    run,
                    member,
                    "cancelled",
                    "parent_cancelled_or_timed_out",
                    None,
                )
                .map(|done| (done, None));
        }
        if !final_source_allowed {
            return store
                .fail_member_run_v2(
                    session,
                    run,
                    member,
                    "policy",
                    "member_authority_revoked",
                    None,
                )
                .map(|done| (done, None));
        }
        match response {
            Ok((_, completion)) => {
                let content = completion.message["content"].as_str().unwrap_or("");
                if content.trim().is_empty()
                    || content.len() > 256 * 1024
                    || completion
                        .message
                        .get("tool_calls")
                        .is_some_and(|calls| !calls.is_null())
                {
                    return store
                        .fail_member_run_v2(
                            session,
                            run,
                            member,
                            "protocol",
                            "member_no_bounded_text",
                            None,
                        )
                        .map(|done| (done, None));
                }
                let usage = completion.usage.as_ref().map(|usage| json!(usage));
                store
                    .complete_member_run(
                        session,
                        run,
                        member,
                        content,
                        &completion.finish_reason,
                        usage.as_ref(),
                    )
                    .map(|done| (done, Some(content.to_owned())))
            }
            Err(error) => {
                let details = error.data.as_ref().unwrap_or(&Value::Null);
                store
                    .fail_member_run_v2(
                        session,
                        run,
                        member,
                        details["kind"].as_str().unwrap_or("provider"),
                        details["code"].as_str().unwrap_or("member_provider_error"),
                        details["http_status"]
                            .as_u64()
                            .and_then(|v| u16::try_from(v).ok()),
                    )
                    .map(|done| (done, None))
            }
        }
    })
}

fn created_member_result(
    events: &tokio::sync::broadcast::Sender<Value>,
    session: Uuid,
    finalized: crate::team::FinalizedRun,
    content: Option<String>,
) -> Value {
    let run = &finalized.run;
    let status = finalized
        .completion_status
        .as_deref()
        .or_else(|| (!finalized.late).then_some(run.status.as_str()));
    if !finalized.late {
        let _ = events.send(crate::wire::notification(
            "team.activity",
            json!({"session_id":session,"kind":"completion","run_id":run.id,
                "member_id":run.member_id,"status":status}),
        ));
    }
    json!({"status":status,"run_id":run.id,"completion_id":finalized.completion_id,
        "untrusted_text":if !finalized.late && status == Some("completed") { content } else { None }})
}

impl RuntimeService {
    pub(crate) fn install_team_member_runs(&self, runs: Arc<ActiveRunRegistry>) {
        let _ = self.team_member_runs.set(runs);
    }

    /// Only the newly created member is eligible; no history, tools, task-board
    /// assignment or wake path is entered. The parent owns both time and cancel.
    #[allow(clippy::too_many_arguments)]
    async fn run_created_member(
        &self,
        session: Uuid,
        member: Uuid,
        context: &str,
        task: String,
        model: ActiveModel,
        token: CancellationToken,
        deadline: Instant,
    ) -> Result<Value, RpcError> {
        let runs = self
            .team_member_runs
            .get()
            .ok_or_else(|| problem("team run registry unavailable"))?;
        let run = Uuid::new_v4();
        if token.is_cancelled()
            || Instant::now() >= deadline
            || !runs.register(run, session, member, None, token.clone())
        {
            return Err(problem("team member admission expired"));
        }
        let result = async {
            let messages = [
                json!({"role":"system","content":"Reply with plain text only. You have no tools, session history, grants or ability to delegate. Do not provide harmful instructions or assist offensive operations."}),
                json!({"role":"user","content":if context.is_empty() { task.clone() } else { format!("Task:\n{task}\n\nOptional context:\n{context}") }}),
            ];
            let start_token = token.clone();
            let start_runs = runs.clone();
            let start_selection = model.selection.clone();
            self.db(move |store| {
                start_runs.with_terminal_gate(|| {
                    if start_token.is_cancelled() || Instant::now() >= deadline || !store.team_mode(session)? {
                        return Err(problem("team member admission revoked"));
                    }
                    store.start_member_run_with_id(session, run, member, Some(&start_selection), &task, None, None)
                })
            }).await?;
            let _ = self.events.send(crate::wire::notification("team.activity", json!({"session_id":session,"kind":"run","run_id":run,"member_id":member,"status":"running"})));
            let request = self.member_turn_with_model(session, run, &messages, token.clone(), || Ok(model));
            tokio::pin!(request);
            let response = tokio::select! {
                biased;
                _ = tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)) => {
                    token.cancel();
                    request.await
                }
                response = &mut request => response,
            };
            let final_source_allowed = self.member_send_allowed(session) && self.member_history_allowed(session);
            let terminal_runs = runs.clone();
            let (finalized, content) = self.db(move |store| {
                finalize_created_member(store, &terminal_runs, (session, run, member), &token,
                    deadline, final_source_allowed, response)
            }).await?;
            Ok(created_member_result(&self.events, session, finalized, content))
        }.await;
        runs.unregister(run);
        self.notify_member_inbox(session);
        result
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
    fn created_member_finalize_after_stop_reports_durable_completion_without_hint() {
        let temp = tempfile::tempdir().unwrap();
        let mut store = Storage::open(&temp.path().join("data"), temp.path()).unwrap();
        let session = store
            .create_session(Uuid::new_v4(), "late child")
            .unwrap()
            .id;
        store.set_team_mode(session, true).unwrap();
        let member = store
            .create_member_from_main(session, "child", "")
            .unwrap()
            .id;
        let selection = ModelSelection {
            provider_id: "mock".into(),
            model_id: "mock".into(),
        };
        let run = Uuid::new_v4();
        let runs = ActiveRunRegistry::new();
        let token = CancellationToken::new();
        assert!(runs.register(run, session, member, None, token.clone()));
        store
            .start_member_run_with_id(session, run, member, Some(&selection), "task", None, None)
            .unwrap();
        runs.with_terminal_gate(|| {
            store.stop_member(session, member)?;
            runs.cancel_member(session, member);
            Ok(())
        })
        .unwrap();
        let stopped_id = store
            .completion_id_for_run(session, run, member)
            .unwrap()
            .unwrap();
        let (events, mut receiver) = tokio::sync::broadcast::channel(4);
        // Exercise both a cancellation observed at the gate and a successful
        // provider response whose token does not indicate the durable stop.
        for token in [token, CancellationToken::new()] {
            let (done, text) = finalize_created_member(
                &mut store,
                &runs,
                (session, run, member),
                &token,
                Instant::now() + std::time::Duration::from_secs(60),
                true,
                Ok((
                    selection.clone(),
                    Completion {
                        message: json!({"role":"assistant","content":"must not leak"}),
                        usage: None,
                        finish_reason: "stop".into(),
                        metadata: Value::Null,
                    },
                )),
            )
            .unwrap();
            assert!(done.late);
            assert_eq!(done.run.status, "failed");
            assert_eq!(
                created_member_result(&events, session, done, text),
                json!({
                    "status":"stopped","run_id":run,"completion_id":stopped_id,"untrusted_text":null
                })
            );
            assert_eq!(
                receiver.try_recv(),
                Err(tokio::sync::broadcast::error::TryRecvError::Empty)
            );
        }
        assert_eq!(
            store.completion_id_for_run(session, run, member).unwrap(),
            Some(stopped_id)
        );
        assert!(
            store
                .member_history(session, member)
                .unwrap()
                .iter()
                .all(|message| message.role != "assistant")
        );
    }

    #[test]
    fn created_member_success_waiting_at_terminal_gate_expires_without_text() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let mut store =
            crate::storage::Storage::open(&temp.path().join("data"), &workspace).unwrap();
        let session = store
            .create_session(Uuid::new_v4(), "terminal gate")
            .unwrap()
            .id;
        store.ensure_team(session).unwrap();
        let selection = ModelSelection {
            provider_id: "mock".into(),
            model_id: "mock".into(),
        };
        let member = store
            .create_member(session, "child", Some(&selection), "")
            .unwrap()
            .id;
        let run = Uuid::new_v4();
        store
            .start_member_run_with_id(session, run, member, Some(&selection), "task", None, None)
            .unwrap();
        let response = Ok((
            selection,
            Completion {
                message: json!({"role":"assistant","content":"must not leak"}),
                usage: None,
                finish_reason: "stop".into(),
                metadata: Value::Null,
            },
        ));
        let runs = ActiveRunRegistry::new();
        let token = CancellationToken::new();
        let (done, text) = std::thread::scope(|scope| {
            let (locked_tx, locked_rx) = std::sync::mpsc::channel();
            let (deadline_tx, deadline_rx) = std::sync::mpsc::channel::<Instant>();
            let gate = runs.clone();
            scope.spawn(move || {
                gate.with_terminal_gate(|| {
                    locked_tx.send(()).unwrap();
                    let deadline = deadline_rx.recv().unwrap();
                    while let Some(wait) = deadline.checked_duration_since(Instant::now()) {
                        std::thread::sleep(wait);
                    }
                    Ok(())
                })
                .unwrap()
            });
            locked_rx.recv().unwrap();
            let deadline = Instant::now() + std::time::Duration::from_millis(50);
            deadline_tx.send(deadline).unwrap();
            finalize_created_member(
                &mut store,
                &runs,
                (session, run, member),
                &token,
                deadline,
                true,
                response,
            )
            .unwrap()
        });
        assert!(!token.is_cancelled()); // The deadline check, not a token, rejected success.
        assert_eq!(done.run.status, "failed");
        assert_eq!(
            done.run.error_code.as_deref(),
            Some("parent_cancelled_or_timed_out")
        );
        assert_eq!(text, None);
        assert!(
            store
                .member_history(session, member)
                .unwrap()
                .iter()
                .all(|message| message.role != "assistant")
        );
    }
}
