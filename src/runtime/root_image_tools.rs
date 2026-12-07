//! Primary workspace and explicitly granted attached-root image reads and transient prospective request admission.
use super::*;
use crate::history_access::{AUDIT_ACTION, AccessAudit, SourcePermission};
use crate::root_images::{BoundRootImage, RootImageRecord};
use crate::tools::{CheckRootImage, RootImageExecution, RootImageSourceGate};
use std::collections::BTreeSet;
use std::sync::OnceLock;

pub(super) const NAME: &str = "root.image.read";

pub(super) fn supported(config: &chat::ProviderConfig) -> bool {
    cfg!(target_os = "linux")
        && config.vision_enabled
        && matches!(
            config.profile,
            chat::Profile::OpenAi
                | chat::Profile::OpenAiResponses
                | chat::Profile::AnthropicMessages
        )
        && !config.responses_configuration_updates
}

pub(super) fn definitions(primary: bool) -> Vec<Value> {
    vec![json!({"type":"function","function":{"name":NAME,
        "description":if primary { "Read one PNG or JPEG by relative path from the main workspace. Omit root_id for the main workspace; an attached root requires its explicit image grant and root_id. Saves a private normalized copy for this same session. Call this tool alone." } else { "Read one PNG or JPEG image from an explicitly image-enabled attached root. Relative path only. Saves a private normalized copy for this same main session. Use a smaller image or a new session when context is full." },
        "parameters":{"type":"object","additionalProperties":false,"required":if primary { json!(["path"]) } else { json!(["root_id","path"]) },
            "properties":{"root_id":{"type":"string","format":"uuid"},"path":{"type":"string"}}}}})]
}

pub(super) fn help_selected(args: &Value) -> bool {
    args["names"].as_array().is_some_and(|names| {
        names
            .iter()
            .any(|name| name == NAME || name == "root_image_read")
    })
}

pub(crate) fn frozen_exposed(
    read: &dyn Fn(&AssetRef) -> Result<Vec<u8>, RpcError>,
    snapshot: &JournalEvent,
) -> Result<Option<bool>, RpcError> {
    if snapshot.payload["tool_name_mapping"]["root_image_read"] != NAME {
        return Ok(None);
    }
    let reference: AssetRef = parse(snapshot.payload["tools_asset"].clone())?;
    let tools: Vec<Value> =
        serde_json::from_slice(&crate::projection::verified_asset(read, &reference)?)
            .map_err(|_| problem("root image tools asset is invalid"))?;
    let mut matching = tools
        .iter()
        .filter(|tool| tool["function"]["name"] == "root_image_read");
    let Some(tool) = matching.next() else {
        return Ok(None);
    };
    if matching.next().is_some() {
        return Ok(None);
    }
    use tool_description::Version::{Legacy, RequiredV1};
    let marker = tool_description::Version::from_marker(&snapshot.payload)?;
    let versions = marker
        .as_ref()
        .map_or(&[Legacy, RequiredV1][..], std::slice::from_ref);
    for primary in [false, true] {
        for &version in versions {
            if wire_definitions_with_version(definitions(primary), version).last() == Some(tool) {
                return Ok(Some(primary));
            }
        }
    }
    Ok(None)
}

pub(super) async fn visible_for_prefix(
    runtime: &RuntimeService,
    session: Uuid,
    config: &chat::ProviderConfig,
) -> Result<Option<bool>, RpcError> {
    if !supported(config) || runtime.session_team_read_only(session) {
        return Ok(None);
    }
    if crate::providers::continuation::enabled(config) {
        let profile = config.profile;
        let frozen = runtime
            .db(move |store| {
                let history = all_events(store, session)?;
                history
                    .iter()
                    .rev()
                    .find(|event| {
                        event.kind == "request.snapshot"
                            && event.payload["purpose"] == "main"
                            && serde_json::from_value::<chat::ProviderConfig>(
                                event.payload["provider_config"].clone(),
                            )
                            .is_ok_and(|old| {
                                old.profile == profile
                                    && crate::providers::continuation::enabled(&old)
                            })
                    })
                    .map(|snapshot| {
                        frozen_exposed(&|reference| store.read_asset(reference), snapshot)
                    })
                    .transpose()
            })
            .await?;
        if let Some(exposed) = frozen {
            return Ok(exposed);
        }
    }
    Ok(runtime
        .history_access
        .get()
        .and_then(|access| access.roots().ok())
        .map(|_| true))
}

pub(super) async fn visible_for_step(
    runtime: &RuntimeService,
    session: Uuid,
    run: Uuid,
    step: &Step,
) -> Result<bool, RpcError> {
    if step.root_image_read.is_none()
        || step.approval_only
        || !step.model.capabilities.tools
        || !supported(&step.model.config)
        || runtime.session_team_read_only(session)
    {
        return Ok(false);
    }
    let step_id = step.id;
    let mode = step.root_image_read;
    runtime
        .db(move |store| {
            let history = all_events(store, session)?;
            let Some(snapshot) = history.iter().rev().find(|event| {
                event.kind == "request.snapshot" && event.payload["purpose"] == "main"
            }) else {
                return Ok(false);
            };
            Ok(snapshot.payload["run_id"] == json!(run)
                && snapshot.payload["step_id"] == json!(step_id)
                && frozen_exposed(&|reference| store.read_asset(reference), snapshot)? == mode)
        })
        .await
}

pub(super) struct ProjectionAuthority {
    access: Option<Arc<crate::history_access::HistoryAccess>>,
    workspace: Arc<crate::workspace_gate::WorkspaceGate>,
}

pub(super) fn authority(runtime: &RuntimeService) -> ProjectionAuthority {
    ProjectionAuthority {
        access: runtime.history_access.get().cloned(),
        workspace: runtime.workspace_gate.clone(),
    }
}

impl ProjectionAuthority {
    fn read_shared(
        &self,
        store: &Storage,
        session: Uuid,
        image: &crate::projection::shared_images::OriginalImage,
    ) -> Result<Vec<u8>, RpcError> {
        let access = self
            .access
            .as_ref()
            .ok_or_else(|| problem("shared image authority unavailable"))?;
        let workspace = store.get_session(session)?.workspace_id;
        let check = || {
            if !self.workspace.is_active() {
                return Err(problem("shared image workspace unavailable"));
            }
            access.check_consumer(workspace, session)?;
            if !access
                .sources_scoped(
                    workspace,
                    session,
                    crate::history_access::ReadTarget::SessionArtifacts,
                    None,
                )?
                .iter()
                .any(|p| image.matches(p))
            {
                return Err(problem("shared image permission required"));
            }
            Ok(())
        };
        check()?;
        let generation = access.prepare_generation()?;
        let (source, _) = store.verified_asset_source(
            image.source_session_id,
            &image.source,
            &image.reference.sha256,
            &|| {
                access.check_document_grant_generation(
                    generation,
                    &[session, image.source_session_id],
                )
            },
        )?;
        check()?;
        if source.reference != image.reference {
            return Err(problem("shared image source changed"));
        }
        let bytes = store.read_asset(&source.reference)?;
        check()?;
        Ok(bytes)
    }

    fn check(
        &self,
        store: &Storage,
        session: Uuid,
        required: &BTreeSet<SourcePermission>,
    ) -> Result<(), RpcError> {
        if required.is_empty() {
            return Ok(());
        }
        let metadata = store.session_metadata(session)?;
        if !self.workspace.is_active()
            || metadata.lifecycle != crate::journal::SessionLifecycle::Active
        {
            return Err(problem("root image session is not active"));
        }
        self.access
            .as_ref()
            .ok_or_else(|| problem("root image authority unavailable"))?
            .check_root_image_sources(store.get_session(session)?.workspace_id, session, required)
    }
}

#[cfg(test)]
fn read_counters() -> &'static Mutex<HashMap<Uuid, usize>> {
    static COUNTERS: OnceLock<Mutex<HashMap<Uuid, usize>>> = OnceLock::new();
    COUNTERS.get_or_init(|| Mutex::new(HashMap::new()))
}

#[cfg(test)]
pub(crate) fn private_reads(session: Uuid) -> usize {
    *read_counters().lock().unwrap().get(&session).unwrap_or(&0)
}

fn observe_private_read(session: Uuid) {
    #[cfg(test)]
    {
        *read_counters().lock().unwrap().entry(session).or_default() += 1;
    }
    #[cfg(not(test))]
    let _ = session;
}

/// Auxiliary requests select no pixels. Their journal still verifies in full,
/// and a previous root-image operation still needs its original binding checks.
pub(super) fn snapshot_history(
    store: &Storage,
    session: Uuid,
    selected: &[Uuid],
) -> Result<Vec<JournalEvent>, RpcError> {
    if selected.is_empty() {
        let mut has_private_evidence = false;
        store.visit_observed_journal(session, |event| {
            has_private_evidence |= crate::root_images::has_root_image_evidence(event);
            Ok(())
        })?;
        if !has_private_evidence {
            return Ok(Vec::new());
        }
    }
    all_events(store, session)
}

pub(super) fn load_projection(
    authority: &ProjectionAuthority,
    store: &Storage,
    session: Uuid,
    history: &[JournalEvent],
    selected: &[Uuid],
) -> Result<crate::projection::RootImageProjection, RpcError> {
    let workspace = store.get_session(session)?.workspace_id;
    crate::projection::RootImageProjection::from_history(
        workspace,
        session,
        history,
        selected,
        &|reference| store.read_asset(reference),
        &|bound| {
            let required = [bound.record().permission()].into();
            let check = || authority.check(store, session, &required);
            check()?;
            observe_private_read(session);
            let bytes = store.read_bound_root_image(bound, &check)?;
            check()?;
            Ok(bytes)
        },
        &|image| authority.read_shared(store, session, image),
    )
}

pub(super) fn replay(
    authority: &ProjectionAuthority,
    store: &Storage,
    session: Uuid,
) -> Result<(Value, bool), RpcError> {
    let history = all_events(store, session)?;
    let managed = history.iter().any(|event| {
        event.kind == "audit.note"
            && event.payload["action"] == crate::history_access::AUDIT_ACTION
            && event.payload["method"] == crate::history_access::managed_text::READ
    });
    if managed {
        let access = authority
            .access
            .as_ref()
            .ok_or_else(|| problem("managed text authority unavailable"))?;
        let workspace = store.ensure_history_access_dependencies(access, session)?;
        access.check_consumer(workspace, session)?;
    }
    let workspace = store.get_session(session)?.workspace_id;
    let needed = crate::projection::required_root_image_sources(
        workspace,
        session,
        &history,
        &|reference| store.read_asset(reference),
    )?;
    let check = || authority.check(store, session, &needed);
    check()?;
    let proof = crate::projection::replay_events_with_root_images(
        session,
        workspace,
        &history,
        &|reference| store.read_asset(reference),
        &|bound: &BoundRootImage| {
            check()?;
            observe_private_read(session);
            let bytes = store.read_bound_root_image(bound, &check)?;
            check()?;
            Ok(bytes)
        },
        &|image| authority.read_shared(store, session, image),
    )?;
    check()?;
    Ok((proof, managed))
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Arguments {
    #[serde(default, deserialize_with = "present_root_id")]
    root_id: Option<String>,
    path: String,
}

// Absence selects the primary root; explicit null is never a root selector.
fn present_root_id<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<String>, D::Error> {
    <String as serde::Deserialize>::deserialize(deserializer).map(Some)
}

fn sole_response<'a>(
    store: &Storage,
    history: &'a [JournalEvent],
    session: Uuid,
    run: Uuid,
    step: &Step,
    slot: &CallSlot,
) -> Result<&'a JournalEvent, RpcError> {
    let found: Vec<_> = history
        .iter()
        .filter(|event| {
            event.kind == "model.response"
                && event.payload["call_slots"].as_array().is_some_and(|slots| {
                    slots
                        .iter()
                        .any(|candidate| candidate["call_id"] == json!(slot.call_id))
                })
        })
        .collect();
    let [response] = found.as_slice() else {
        return Err(problem("root image requires one persisted model response"));
    };
    let expected = serde_json::to_value(slot).map_err(|_| problem("root image slot encoding"))?;
    let message = message_from(store, response)?;
    let calls = json!([{"id":slot.provider_tool_id,"type":"function",
        "function":{"name":slot.provider_tool_name,"arguments":slot.raw_arguments}}]);
    if message["role"] != "assistant" || message["tool_calls"] != calls {
        return Err(problem(
            "root image persisted slot disagrees with its assistant message",
        ));
    }
    if response.session_id != session
        || response.payload["purpose"] != "main"
        || response.payload["run_id"] != json!(run)
        || response.payload["step_id"] != json!(step.id)
        || response.payload["call_slots"] != json!([expected])
    {
        return Err(problem("root image must be the sole persisted tool slot"));
    }
    Ok(response)
}

async fn decline(
    runtime: &RuntimeService,
    session: Uuid,
    slot: &CallSlot,
    code: &str,
) -> Result<(), RpcError> {
    runtime.settle(session, slot, ToolOutcome {
        status: "failed".into(), effect: "none".into(),
        result: json!({"code":code,"format_error":false,
            "message":"Use a smaller image or start a new session, then explicitly retry the image read."}),
        artifacts: Vec::new(),
    }, false, false).await
}

fn window(cancel: &CancellationToken, deadline: Instant) -> Result<(), ToolError> {
    if cancel.is_cancelled() {
        return Err(ToolError::new("cancelled", false));
    }
    if Instant::now() >= deadline {
        return Err(ToolError::new("timeout", false));
    }
    Ok(())
}

async fn normalize(
    raw: Vec<u8>,
    cancel: CancellationToken,
    check: CheckRootImage,
    deadline: Instant,
    workspace: Arc<crate::workspace_gate::WorkspaceLease>,
) -> Result<(Vec<u8>, crate::images::ImageInfo), ToolError> {
    static CAPACITY: OnceLock<Arc<tokio::sync::Semaphore>> = OnceLock::new();
    let capacity = CAPACITY
        .get_or_init(|| Arc::new(tokio::sync::Semaphore::new(2)))
        .clone();
    let permit = tokio::select! { biased;
        _ = cancel.cancelled() => return Err(ToolError::new("cancelled", false)),
        _ = tokio::time::sleep_until(deadline.into()) => return Err(ToolError::new("timeout", false)),
        permit = capacity.acquire_owned() => permit.map_err(|_| ToolError::new("image_normalizer_unavailable", false))?,
    };
    window(&cancel, deadline)?;
    check()?;
    let worker_cancel = cancel.clone();
    let mut worker = tokio::task::spawn_blocking(move || {
        let (_permit, _workspace) = (permit, workspace);
        window(&worker_cancel, deadline)?;
        check()?;
        let normalized =
            crate::images::normalize_private(&raw).map_err(|code| ToolError::new(code, false))?;
        drop(raw);
        window(&worker_cancel, deadline)?;
        check()?;
        Ok(normalized)
    });
    tokio::select! { biased;
        _ = cancel.cancelled() => {
            let _ = worker.await;
            Err(ToolError::new("cancelled", false))
        },
        _ = tokio::time::sleep_until(deadline.into()) => {
            cancel.cancel();
            let _ = worker.await;
            Err(ToolError::new("timeout", false))
        },
        result = &mut worker => result.map_err(|_| ToolError::new("image_normalizer_failed", false))?,
    }
}

// Explicit owner, call, candidate and publication authority form one admission check.
#[allow(clippy::too_many_arguments)]
async fn prospective_fits(
    runtime: &Arc<RuntimeService>,
    session: Uuid,
    run: Uuid,
    step: &Step,
    slot: &CallSlot,
    record: RootImageRecord,
    png: Vec<u8>,
    lease: Arc<crate::workspace_gate::WorkspaceLease>,
    check: CheckRootImage,
) -> Result<bool, RpcError> {
    let step = step.clone();
    let slot = slot.clone();
    let authority = authority(runtime);
    // The queued storage worker retains the workspace until actual completion.
    runtime.db(move |store| {
    let _lease = lease;
    check().map_err(|_| problem("root image grant revoked"))?;
    let history = all_events(store, session)?;
    let response = sole_response(store, &history, session, run, &step, &slot)?;
    let snapshot_id: Uuid = parse(response.payload["snapshot_event_id"].clone())?;
    let snapshot = history.iter().find(|event| event.event_id == snapshot_id
        && event.kind == "request.snapshot" && event.payload["purpose"] == "main")
        .ok_or_else(|| problem("root image has no frozen main prefix"))?;
    if snapshot.payload["run_id"] != json!(run) || snapshot.payload["step_id"] != json!(step.id)
        || snapshot.payload["provider_config"] != serde_json::to_value(&step.model.config).map_err(|_| problem("config encoding"))?
    {
        return Err(problem("root image frozen configuration mismatch"));
    }
    let system: AssetRef = parse(snapshot.payload["system_asset"].clone())?;
    let tools: AssetRef = parse(snapshot.payload["tools_asset"].clone())?;
    let read = |reference: &AssetRef| store.read_asset(reference);
    let system = String::from_utf8(crate::projection::verified_asset(&read, &system)?)
        .map_err(|_| problem("root image prefix encoding"))?;
    let tools: Vec<Value> = serde_json::from_slice(&crate::projection::verified_asset(&read, &tools)?)
        .map_err(|_| problem("root image tools encoding"))?;
    if frozen_exposed(&read, snapshot)? != step.root_image_read {
        return Err(problem("root image is absent from the frozen prefix"));
    }
    let bound = bound_history(&history);
    let mut ids = Vec::new();
    let mut messages = vec![crate::projection::frozen_system_message(&system, &snapshot.payload, &step.model.config)];
    for event in history.iter().filter(|event| is_effective_history(event, &bound)) {
        ids.push(event.event_id);
        messages.push(message_from(store, event)?);
    }
    let images = load_projection(&authority, store, session, &history, &ids)?
        .with_candidate(record.clone(), slot.provider_tool_id.clone(), png)?;
    messages.push(json!({"role":"tool","tool_call_id":slot.provider_tool_id,
        "content":serde_json::to_string(&json!({"status":"completed","effect":"read","result":record.result(),"artifacts":[]})).map_err(|_|problem("image result encoding"))?}));
    if let Some(progress) = crate::progress::frozen_message(&read, snapshot, &history)? {
        messages.push(progress);
    }
    if let Some(reminder) = crate::failure_reminder::frozen_input(&snapshot.payload)? {
        messages.push(reminder);
    }
    if let Some(value) = snapshot.payload.get("auxiliary_messages_asset") {
        let reference: AssetRef = parse(value.clone())?;
        let extra: Vec<Value> = serde_json::from_slice(&crate::projection::verified_asset(&read, &reference)?)
            .map_err(|_| problem("image auxiliary source invalid"))?;
        if extra.iter().any(|message| message["role"] != "user" || !message["content"].is_string()
            || message.as_object().is_none_or(|row| row.keys().any(|key| key != "role" && key != "content")))
        {
            return Err(problem("image auxiliary source is not verifiable"));
        }
        messages.extend(extra);
    }
    let built = RuntimeService::build_body_with_root_images(&step, &messages, &tools, &images);
    check().map_err(|_| problem("root image grant revoked"))?;
    let (_, bytes, _) = match built {
        Ok(built) => built,
        Err(error) if error.data.as_ref().is_some_and(|data| data["reason"] == "image_request_limit") => return Ok(false),
        Err(error) => return Err(error),
    };
    Ok(RuntimeService::input_fits(&step, bytes.len()))
    }).await
}

pub(super) async fn call(
    runtime: &Arc<RuntimeService>,
    session: Uuid,
    run: Uuid,
    step: &Step,
    slot: &CallSlot,
) -> Result<(), RpcError> {
    if !visible_for_step(runtime, session, run, step).await? {
        return runtime
            .policy_rejection(session, slot, "root_image_not_available")
            .await;
    }
    let checked_step = step.clone();
    let checked_slot = slot.clone();
    let sole = runtime
        .db(move |store| {
            let history = all_events(store, session)?;
            sole_response(store, &history, session, run, &checked_step, &checked_slot).map(|_| ())
        })
        .await;
    if sole.is_err() {
        return runtime
            .policy_rejection(session, slot, "root_image_requires_sole_slot")
            .await;
    }
    let args: Arguments =
        match serde_json::from_str(&tool_description::business_arguments(&slot.raw_arguments)) {
            Ok(args) => args,
            Err(_) => {
                return runtime
                    .tool_rejection(session, slot, "invalid_root_image_arguments", true)
                    .await;
            }
        };
    let primary = args.root_id.is_none();
    let root_id = match args.root_id {
        None if step.root_image_read == Some(true) => None,
        Some(text) => match Uuid::parse_str(&text)
            .ok()
            .filter(|id| !id.is_nil() && id.to_string() == text)
        {
            Some(id) => Some(id),
            None => {
                return runtime
                    .tool_rejection(session, slot, "invalid_root_image_arguments", true)
                    .await;
            }
        },
        None => {
            return runtime
                .tool_rejection(session, slot, "invalid_root_image_arguments", true)
                .await;
        }
    };
    if (crate::images::ImageSource {
        path: args.path.clone(),
    })
    .validate()
    .is_err()
    {
        return runtime
            .tool_rejection(session, slot, "invalid_root_image_arguments", true)
            .await;
    }
    let workspace = runtime
        .ensure_history_dependencies(session)
        .await?
        .ok_or_else(|| problem("workspace roots unavailable"))?;
    let access = runtime
        .history_access
        .get()
        .ok_or_else(|| problem("workspace roots unavailable"))?
        .clone();
    let roots = access.roots()?;
    let binding = match root_id {
        Some(root_id) => roots.tool_host_for(workspace, session, root_id, "image.read"),
        None => roots.primary_image_host(workspace),
    };
    let (source, host) = match binding {
        Ok(binding) => binding,
        Err(_) => {
            return runtime
                .policy_rejection(session, slot, "workspace_root_not_granted")
                .await;
        }
    };
    let root_id = source.root_id;
    let lease = Arc::new(runtime.workspace_gate.execute()?);
    let cancel = runtime.token(session, run)?.child_token();
    let _cancel_on_drop = cancel.clone().drop_guard();
    let sampled = Instant::now();
    let run_deadline = sampled
        + runtime
            .remaining(session, run)?
            .min(Duration::from_secs(22));
    let source_deadline = sampled + runtime.remaining(session, run)?.min(Duration::from_secs(2));
    let owner = Arc::downgrade(runtime);
    let bound_access = access.clone();
    let bound_source = source.clone();
    let bound_host = host.clone();
    let step_id = step.id;
    let check: CheckRootImage = Arc::new(move || {
        let runtime = owner
            .upgrade()
            .ok_or_else(|| ToolError::new("owner_ended", false))?;
        runtime
            .current(session, run, step_id)
            .map_err(|_| ToolError::new("admission_revoked", false))?;
        if primary && runtime.session_team_read_only(session) {
            return Err(ToolError::new("root_image_not_available", false));
        }
        if primary {
            bound_access.check_primary_image(workspace, session, &bound_source, &bound_host)
        } else {
            bound_access.check_bound_root_image(workspace, session, &bound_source, &bound_host)
        }
        .map_err(|_| ToolError::new("workspace_root_not_granted", false))
    });
    let worker_host = host.clone();
    let worker_lease = lease.clone();
    let worker_cancel = cancel.clone();
    let worker_check = check.clone();
    let call_id = slot.call_id;
    let path = args.path;
    let original = if primary {
        json!({"path":path})
    } else {
        json!({"root_id":root_id,"path":path})
    };
    let prepared = tokio::task::spawn_blocking(move || {
        let _lease = worker_lease;
        worker_host.prepare_root_image_read(
            call_id,
            root_id,
            json!({"path":path}),
            RootImageSourceGate {
                cancel: &worker_cancel,
                check: &worker_check,
                not_after: source_deadline,
            },
        )
    })
    .await
    .map_err(|_| problem("root image prepare worker failed"))?;
    let prepared = match prepared {
        Ok(prepared) => prepared,
        Err(error) => return decline(runtime, session, slot, error.code).await,
    };
    runtime.wait_control(session, run, step.id).await?;
    let hash = digest(&encode(&(NAME, &original, &prepared.digest))?);
    runtime.append(session, "tool.intent", json!({"run_id":run,"step_id":step.id,"call_id":slot.call_id,
        "plan_hash":hash,"plan":{"call_id":slot.call_id,"name":NAME,"arguments":original,"risk":"allow",
        "risk_reasons":[if primary { "same-session primary workspace image read" } else { "explicit attached root image grant" }],"summary":"Read a private workspace image","plan_hash":hash}})).await?;
    runtime.append(session, "tool.started", json!({"run_id":run,"step_id":step.id,"call_id":slot.call_id,
        "generation":runtime.generation,"plan_hash":hash,"meaning":"bound image grant checked at actual read"})).await?;
    runtime
        .lock()
        .sessions
        .get_mut(&session)
        .and_then(|state| state.owner.as_mut())
        .ok_or_else(|| problem("owner ended"))?
        .permits
        .insert(slot.call_id, hash.clone());
    let permit = runtime.tool_start(session, run, step.id, slot.call_id, hash, false);
    let start_check = check.clone();
    let raw = host
        .execute_root_image_read(
            prepared,
            RootImageExecution {
                cancel: cancel.clone(),
                start: Box::new(move || {
                    permit()?;
                    start_check()
                }),
                check: check.clone(),
                run_not_after: run_deadline,
                workspace: lease.clone(),
            },
        )
        .await;
    let raw = match raw {
        Ok(raw) => raw,
        Err(error) => return decline(runtime, session, slot, error.code).await,
    };
    let source_bytes = raw.len() as u64;
    let source_sha256 = digest(&raw);
    let deadline = (Instant::now() + Duration::from_secs(20)).min(run_deadline);
    let (png, info) =
        match normalize(raw, cancel.clone(), check.clone(), deadline, lease.clone()).await {
            Ok(image) => image,
            Err(error) => return decline(runtime, session, slot, error.code).await,
        };
    let record = RootImageRecord {
        version: if primary { 2 } else { 1 },
        workspace_id: workspace,
        session_id: session,
        root: source.clone(),
        path: original["path"]
            .as_str()
            .ok_or_else(|| problem("image path missing"))?
            .to_owned(),
        run_id: run,
        step_id: step.id,
        call_id: slot.call_id,
        primary_result_event_id: slot.primary_result_event_id,
        source_sha256,
        source_bytes,
        normalized_sha256: digest(&png),
        normalized_bytes: png.len() as u64,
        media_type: info.media_type.into(),
        width: info.width,
        height: info.height,
    };
    record.validate()?;
    match prospective_fits(
        runtime,
        session,
        run,
        step,
        slot,
        record.clone(),
        png.clone(),
        lease.clone(),
        check.clone(),
    )
    .await
    {
        Ok(true) => {}
        Ok(false) => return decline(runtime, session, slot, "root_image_context_limit").await,
        Err(error) => return Err(error),
    }
    window(&cancel, deadline).map_err(|_| problem("root image publication expired"))?;
    check().map_err(|_| problem("root image grant revoked"))?;
    let store_runtime = runtime.clone();
    let slot = slot.clone();
    let events = runtime.db(move |store| {
        let _lease = lease;
        let live = || {
            window(&cancel, deadline).map_err(|_| problem("root image publication expired"))?;
            check().map_err(|_| problem("root image grant revoked"))?;
            window(&cancel, deadline).map_err(|_| problem("root image publication expired"))
        };
        live()?;
        if store.event_status(session, record.primary_result_event_id)?.is_some() {
            return Err(problem("root image result already exists"));
        }
        store.put_private_root_image(&record, &png, &live)?;
        live()?;
        let grant = if primary {
            access.admit_primary_image(workspace, session, &source, &host, &cancel, deadline)?
        } else {
            access.admit_bound_root_image(workspace, session, &source, &host, &cancel, deadline)?
        };
        let result_bytes = encode(&record.result())?;
        let audit = AccessAudit {
            action: AUDIT_ACTION.into(), version: 7, workspace_id: workspace, consumer_session_id: session,
            source_session_ids: Vec::new(), source_permissions: Some(vec![grant.source]),
            cross_read_authorizations: None, write_grant_id: None, grant_ids: vec![grant.grant_id],
            run_id: run, step_id, call_id: record.call_id, method: NAME.into(),
            result_bytes: result_bytes.len() as u64, result_sha256: digest(&result_bytes),
        };
        let append = |store: &mut Storage, event_id, kind: &str, payload| {
            if let Err(error) = live() {
                store_runtime.poison();
                return Err(error);
            }
            match store.append(EventDraft { event_id, session_id: session, kind: kind.into(), created_at: now(), payload }) {
                AppendOutcome::Committed(event) => Ok(event),
                AppendOutcome::RejectedBeforeWrite(error) | AppendOutcome::Indeterminate { error, .. } => {
                    store_runtime.poison();
                    Err(error)
                }
            }
        };
        let audit = match serde_json::to_value(audit) {
            Ok(value) => value,
            Err(_) => { store_runtime.poison(); return Err(problem("root image audit encoding")); }
        };
        let audit = append(store, Uuid::new_v4(), "audit.note", audit)?;
        let outcome = json!({"status":"completed","effect":"read","result":record.result(),"artifacts":[]});
        let message = json!({"role":"tool","tool_call_id":slot.provider_tool_id,
            "content":serde_json::to_string(&outcome).map_err(|_|problem("root image result encoding"))?});
        let result = append(store, record.primary_result_event_id, "tool.result",
            json!({"run_id":run,"step_id":step_id,"call_id":record.call_id,
                "primary_result_event_id":record.primary_result_event_id,"provider_tool_id":slot.provider_tool_id,
                "status":"completed","effect":"read","tool_layer_failure":false,"format_error":false,
                "root_image":record,"message":message}))?;
        Ok((audit, result))
    }).await?;
    for event in [events.0, events.1] {
        runtime.emit("session.event", json!({"session_id":session,"event":event}));
    }
    let mut state = runtime.lock();
    if let Some(session) = state.sessions.get_mut(&session) {
        session.failures = 0;
        session.help_reminded_failures = 0;
    }
    Ok(())
}
