//! Runtime-owned local Skills selection, frozen views, and read-only tools.
//!
//! Skill files are operational guidance, never a tool grant. Discovery and
//! selection have no execution effect; scripts still require command.execute
//! and its normal approval path.
use super::*;
use crate::skills::{SkillCatalog, SkillContent, SkillError, SkillSettings};
use crate::tools::ToolOutcome;
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;

pub(super) const TOOL_NAME: &str = "skill.read";
pub(super) const EVENT_KIND: &str = "skill.selection";
pub(super) const SELECTION_CHANGED: &str = "skill_selection_changed";
const SNAPSHOT_FIELDS: [&str; 4] = ["skills_version", "skills_asset", "skills_sha256", "skills"];

#[derive(Clone)]
struct Selection {
    event_id: Uuid,
    skill_id: Option<String>,
}

#[derive(Clone)]
pub(super) struct StepSkills {
    pub(super) catalog: SkillCatalog,
    pub(super) metadata: Value,
    pub(super) rendered: String,
    pub(super) selection_event_id: Option<Uuid>,
    // Include malformed audit events in the compare-and-append token, even
    // when the validated selection exposed in the snapshot is null.
    pub(super) latest_selection_event_id: Option<Uuid>,
    loaded_manifests: BTreeMap<String, String>,
    pub(super) recorded: bool,
}

impl StepSkills {
    pub(super) fn available(&self) -> bool {
        self.metadata["entries"]
            .as_array()
            .is_some_and(|entries| !entries.is_empty())
    }

    pub(super) fn prompt_suffix(&self) -> &str {
        if self.recorded { &self.rendered } else { "" }
    }

    pub(super) fn verify_selection(&self, history: &[JournalEvent]) -> Result<(), RpcError> {
        verify_latest_selection(
            latest_selection_event_id(history),
            self.latest_selection_event_id,
        )
    }

    fn permits_resource(&self, content: &SkillContent) -> bool {
        let explicit = self.metadata["selection"]["id"].as_str() == Some(content.id.as_str())
            && self.metadata["selection"]["manifest_sha256"].as_str()
                == Some(content.manifest_sha256.as_str());
        explicit || self.loaded_manifests.get(&content.id) == Some(&content.manifest_sha256)
    }
}

pub(super) fn default_user_dir() -> Option<PathBuf> {
    #[cfg(test)]
    {
        None
    }
    #[cfg(not(test))]
    {
        std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".agents/skills"))
    }
}

fn parse_selection(event: &JournalEvent) -> Result<Option<String>, RpcError> {
    let object = event
        .payload
        .as_object()
        .ok_or_else(|| problem("invalid skill selection event"))?;
    if object.len() != 2
        || !object.contains_key("skill_id")
        || !object.contains_key("generation")
        || event.payload["generation"]
            .as_str()
            .and_then(|v| Uuid::parse_str(v).ok())
            .is_none()
    {
        return Err(problem("invalid skill selection event"));
    }
    match event.payload.get("skill_id") {
        Some(Value::Null) => Ok(None),
        Some(Value::String(id))
            if !id.is_empty()
                && id.len() <= crate::skills::MAX_SELECTOR_BYTES
                && !id.chars().any(char::is_control) =>
        {
            Ok(Some(id.clone()))
        }
        _ => Err(problem("invalid skill selection event")),
    }
}

fn strict_selection(event: &JournalEvent) -> Result<Selection, RpcError> {
    Ok(Selection {
        event_id: event.event_id,
        skill_id: parse_selection(event)?,
    })
}

fn latest_selection_event_id(history: &[JournalEvent]) -> Option<Uuid> {
    history
        .iter()
        .rfind(|event| event.kind == EVENT_KIND)
        .map(|event| event.event_id)
}

pub(super) fn verify_latest_selection(
    latest: Option<Uuid>,
    expected: Option<Uuid>,
) -> Result<(), RpcError> {
    if latest != expected {
        return Err(
            problem("skill selection changed before the request snapshot")
                .with_data(json!({"reason":SELECTION_CHANGED})),
        );
    }
    Ok(())
}

pub(super) fn selection_changed(error: &RpcError) -> bool {
    error.code == CONFLICT
        && error
            .data
            .as_ref()
            .is_some_and(|data| data["reason"] == SELECTION_CHANGED)
}

/// Audit-only damage never grants a stale selection. The latest malformed
/// selection is treated as clear and surfaced as a bounded Step diagnostic.
fn selection_from_history(events: &[JournalEvent]) -> (Selection, bool) {
    let mut selected = Selection {
        event_id: Uuid::nil(),
        skill_id: None,
    };
    let mut invalid = false;
    for event in events.iter().filter(|event| event.kind == EVENT_KIND) {
        match parse_selection(event) {
            Ok(skill_id) => {
                selected = Selection {
                    event_id: event.event_id,
                    skill_id,
                };
            }
            Err(_) => {
                selected = Selection {
                    event_id: Uuid::nil(),
                    skill_id: None,
                };
                invalid = true;
            }
        }
    }
    (selected, invalid)
}

#[derive(Clone)]
struct ReadIntent {
    id: String,
    body: bool,
}

fn read_intent(event: &JournalEvent) -> bool {
    event.kind == "tool.intent" && event.payload["plan"]["name"] == TOOL_NAME
}

fn call_id(event: &JournalEvent) -> Option<Uuid> {
    Uuid::parse_str(event.payload["call_id"].as_str()?).ok()
}

/// Keep skill evidence from the same verified prefix used to discover instruction scopes.
pub(super) fn step_evidence(
    store: &Storage,
    session: Uuid,
    mut scopes: Option<&mut Vec<PathBuf>>,
) -> Result<Vec<JournalEvent>, RpcError> {
    let mut calls = std::collections::HashSet::new();
    let mut evidence = Vec::new();
    store.visit_observed_journal(session, |event| {
        if let Some(dirs) = scopes.as_deref_mut() {
            instructions::observe_scopes(dirs, event)?;
        }
        let keep = if read_intent(event) {
            if let Some(id) = call_id(event) {
                calls.insert(id);
            }
            true
        } else {
            event.kind == EVENT_KIND
                || (event.kind == "tool.result"
                    && !calls.is_empty()
                    && event.payload["status"] == "completed"
                    && call_id(event).is_some_and(|id| calls.contains(&id)))
        };
        if keep {
            evidence.push(event.clone());
        }
        Ok(())
    })?;
    Ok(evidence)
}

pub(super) fn verify_live_selection(
    store: &Storage,
    session: Uuid,
    expected: Option<Uuid>,
) -> Result<(), RpcError> {
    let mut latest = None;
    store.visit_observed_journal(session, |event| {
        if event.kind == EVENT_KIND {
            latest = Some(event.event_id);
        }
        Ok(())
    })?;
    verify_latest_selection(latest, expected)
}

async fn loaded_manifests(
    runtime: &RuntimeService,
    history: Vec<JournalEvent>,
) -> Result<(BTreeMap<String, String>, bool), RpcError> {
    runtime
        .db(move |store| {
            let mut intents = HashMap::<Uuid, ReadIntent>::new();
            let mut loaded = BTreeMap::new();
            let mut invalid = false;
            for event in &history {
                if read_intent(event) {
                    let parsed = || {
                        let call_id = call_id(event)?;
                        let args = &event.payload["plan"]["arguments"];
                        let id = args["id"].as_str()?.to_owned();
                        let body = args
                            .get("path")
                            .is_none_or(|path| path == crate::skills::MANIFEST_PATH);
                        Some((call_id, ReadIntent { id, body }))
                    };
                    if let Some((call_id, intent)) = parsed() {
                        if intents.insert(call_id, intent).is_some() {
                            invalid = true;
                        }
                    } else {
                        invalid = true;
                    }
                }
                if event.kind != "tool.result" || event.payload["status"] != "completed" {
                    continue;
                }
                let Some(call_id) = call_id(event) else {
                    continue;
                };
                let Some(intent) = intents.get(&call_id).filter(|intent| intent.body) else {
                    continue;
                };
                let message = match message_from(store, event) {
                    Ok(message) => message,
                    Err(error) if error.code == STORAGE_ERROR => return Err(error),
                    Err(_) => {
                        invalid = true;
                        continue;
                    }
                };
                let manifest = || {
                    let content = message["content"].as_str()?;
                    let envelope: Value = serde_json::from_str(content).ok()?;
                    if envelope["effect"] != "none" {
                        return None;
                    }
                    let result = &envelope["result"];
                    crate::skills::validate_content(result).ok()?;
                    if result["path"] != crate::skills::MANIFEST_PATH
                        || result["id"] != json!(intent.id)
                    {
                        return None;
                    }
                    result["manifest_sha256"].as_str().map(str::to_owned)
                };
                if let Some(manifest) = manifest() {
                    loaded.insert(intent.id.clone(), manifest);
                } else {
                    invalid = true;
                }
            }
            Ok((loaded, invalid))
        })
        .await
}

async fn load_catalog_async(
    runtime: &RuntimeService,
    settings: SkillSettings,
) -> Result<SkillCatalog, RpcError> {
    let workspace = runtime.tools.workspace_root().to_path_buf();
    let user = runtime
        .skill_user_dir
        .read()
        .unwrap_or_else(|error| error.into_inner())
        .clone();
    tokio::task::spawn_blocking(move || crate::skills::load(&workspace, user.as_deref(), &settings))
        .await
        .map_err(|_| problem("skill catalog worker failed"))
}

fn record_diagnostic(metadata: &mut Value, code: &'static str) {
    let Some(diagnostics) = metadata["diagnostics"].as_array_mut() else {
        return;
    };
    diagnostics.push(json!({"code":code}));
    diagnostics.sort_by(|left, right| {
        (
            left["code"].as_str(),
            left["source"].as_str(),
            left["skill"].as_str(),
        )
            .cmp(&(
                right["code"].as_str(),
                right["source"].as_str(),
                right["skill"].as_str(),
            ))
    });
    diagnostics.dedup_by(|left, right| {
        (
            left["code"].as_str(),
            left["source"].as_str(),
            left["skill"].as_str(),
        ) == (
            right["code"].as_str(),
            right["source"].as_str(),
            right["skill"].as_str(),
        )
    });
    if diagnostics.len() > crate::skills::MAX_FROZEN_DIAGNOSTICS {
        let mut required = Vec::new();
        let mut optional = Vec::new();
        for diagnostic in diagnostics.drain(..) {
            match diagnostic["code"].as_str() {
                Some("invalid_skill_selection" | "invalid_skill_read_result") => {
                    required.push(diagnostic)
                }
                Some("too_many_diagnostics") => {}
                _ => optional.push(diagnostic),
            }
        }
        optional.truncate(
            crate::skills::MAX_FROZEN_DIAGNOSTICS
                .saturating_sub(required.len())
                .saturating_sub(1),
        );
        diagnostics.extend(required);
        diagnostics.extend(optional);
        diagnostics.push(json!({"code":"too_many_diagnostics"}));
        diagnostics.sort_by(|left, right| {
            (
                left["code"].as_str(),
                left["source"].as_str(),
                left["skill"].as_str(),
            )
                .cmp(&(
                    right["code"].as_str(),
                    right["source"].as_str(),
                    right["skill"].as_str(),
                ))
        });
        diagnostics.dedup_by(|left, right| {
            (
                left["code"].as_str(),
                left["source"].as_str(),
                left["skill"].as_str(),
            ) == (
                right["code"].as_str(),
                right["source"].as_str(),
                right["skill"].as_str(),
            )
        });
    }
}

pub(super) async fn load_for_step(
    runtime: &RuntimeService,
    history: Vec<JournalEvent>,
    settings: SkillSettings,
) -> Result<StepSkills, RpcError> {
    let latest_selection_event_id = latest_selection_event_id(&history);
    let (selection, invalid_selection) = selection_from_history(&history);
    let (loaded_manifests, invalid_body) = loaded_manifests(runtime, history).await?;
    let catalog = load_catalog_async(runtime, settings).await?;
    let (mut metadata, rendered) = catalog.frozen(selection.skill_id.as_deref());
    if invalid_selection {
        record_diagnostic(&mut metadata, "invalid_skill_selection");
    }
    if invalid_body {
        record_diagnostic(&mut metadata, "invalid_skill_read_result");
    }
    let selection_event_id = (selection.event_id != Uuid::nil()).then_some(selection.event_id);
    let recorded = selection_event_id.is_some()
        || metadata["entries"]
            .as_array()
            .is_some_and(|v| !v.is_empty())
        || metadata["diagnostics"]
            .as_array()
            .is_some_and(|v| !v.is_empty())
        || metadata["disabled"]
            .as_array()
            .is_some_and(|v| !v.is_empty());
    Ok(StepSkills {
        catalog,
        metadata,
        rendered,
        selection_event_id,
        latest_selection_event_id,
        loaded_manifests,
        recorded,
    })
}

pub(super) fn definitions() -> Vec<Value> {
    vec![json!({"type":"function","function":{"name":TOOL_NAME,
    "description":"Read one enabled local skill from this step's frozen catalog. Omit path to load SKILL.md before using its resources. Resources are read-only UTF-8 text relative to that exact selected skill version; no script is executed and no workspace permission is granted.",
    "parameters":{"type":"object","additionalProperties":false,"required":["id"],"properties":{
        "id":{"type":"string","description":"Source-qualified id from the skills index; a bare name is accepted only when unique.","minLength":1,"maxLength":256},
        "path":{"type":"string","description":"Optional normalized resource path such as references/example.md. Load SKILL.md first.","maxLength":4096}
    }}}})]
}

pub(super) fn extend_help_schema(registry: &mut [Value]) {
    super::extend_help_names(registry, &[TOOL_NAME]);
}

pub(super) fn help_selected(args: &Value) -> bool {
    args["names"].as_array().is_some_and(|names| {
        names
            .iter()
            .any(|name| name == TOOL_NAME || name == "skill_read")
    })
}

fn failure(error: &SkillError) -> ToolOutcome {
    let mut result = error.to_json();
    result["format_error"] = json!(false);
    result["retryable"] = json!(error.code == "skill_changed");
    if error.code == "skill_changed" {
        result["retry_after"] = json!("next_request");
    }
    ToolOutcome {
        status: "denied".into(),
        effect: "none".into(),
        result,
        artifacts: Vec::new(),
    }
}

fn denied(code: &'static str) -> ToolOutcome {
    ToolOutcome {
        status: "denied".into(),
        effect: "none".into(),
        result: json!({"code":code,"format_error":false,"retryable":false}),
        artifacts: Vec::new(),
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadArgs {
    id: String,
    path: Option<String>,
}

pub(super) async fn call(
    runtime: &Arc<RuntimeService>,
    session: Uuid,
    run: Uuid,
    step: &Step,
    slot: &CallSlot,
    args: Value,
) -> Result<(), RpcError> {
    let args: ReadArgs = match serde_json::from_value::<ReadArgs>(args) {
        Ok(args) if !args.id.is_empty() && args.id.len() <= crate::skills::MAX_SELECTOR_BYTES => {
            args
        }
        _ => {
            return runtime
                .tool_rejection(session, slot, "invalid_skill_arguments", true)
                .await;
        }
    };
    let body = match step.skills.catalog.body(&args.id) {
        Ok(body) => body,
        Err(error) => {
            return runtime
                .settle(session, slot, failure(&error), false, false)
                .await;
        }
    };
    let resource = args
        .path
        .filter(|path| path != crate::skills::MANIFEST_PATH);
    if resource.is_some() && !step.skills.permits_resource(&body) {
        return runtime
            .settle(session, slot, denied("skill_body_required"), false, false)
            .await;
    }
    let arguments =
        json!({"id":body.id,"path":resource.as_deref().unwrap_or(crate::skills::MANIFEST_PATH)});
    let plan_hash = digest(arguments.to_string().as_bytes());
    let plan = json!({"call_id":slot.call_id,"name":TOOL_NAME,"arguments":arguments,
        "risk":"allow","risk_reasons":["read-only frozen skill content; no execution or permission grant"],
        "summary":"Read a selected local skill body or resource","plan_hash":plan_hash});
    runtime.append(session,"tool.intent",json!({"run_id":run,"step_id":step.id,"call_id":slot.call_id,"plan":plan,"plan_hash":plan_hash})).await?;
    runtime
        .append(
            session,
            "tool.started",
            json!({"run_id":run,"step_id":step.id,"call_id":slot.call_id,
        "generation":runtime.generation,"plan_hash":plan_hash,
        "meaning":"read-only skill content; never executes a script"}),
        )
        .await?;
    runtime.wait_control(session, run, step.id).await?;
    if runtime.token(session, run)?.is_cancelled() {
        return runtime
            .settle(session, slot, denied("cancelled"), false, false)
            .await;
    }
    let remaining = runtime.remaining(session, run)?;
    if remaining.is_zero() {
        runtime.flag(session, ControlFlag::BudgetExhausted).await?;
        return runtime
            .settle(session, slot, denied("timeout"), false, false)
            .await;
    }
    {
        let mut c = runtime.lock();
        if let Some(owner) = c
            .sessions
            .get_mut(&session)
            .and_then(|s| s.owner.as_mut())
            .filter(|owner| owner.run == run && owner.step == Some(step.id))
        {
            owner.permits.insert(slot.call_id, plan_hash.clone());
        }
    }
    if runtime.tool_start(
        session,
        run,
        step.id,
        slot.call_id,
        plan_hash.clone(),
        false,
    )()
    .is_err()
    {
        return runtime
            .settle(session, slot, denied("admission_revoked"), false, false)
            .await;
    }
    let catalog = step.skills.catalog.clone();
    let path = resource.clone();
    let worker = tokio::task::spawn_blocking(move || {
        if let Some(path) = path {
            catalog.resource(&body.id, &path)
        } else {
            Ok(body)
        }
    });
    let outcome = match worker.await {
        Ok(Ok(content)) => match serde_json::to_value(content) {
            Ok(result) => ToolOutcome {
                status: "completed".into(),
                effect: "none".into(),
                result,
                artifacts: Vec::new(),
            },
            Err(_) => denied("skill_encoding_failed"),
        },
        Ok(Err(error)) => failure(&error),
        Err(_) => denied("skill_worker_failed"),
    };
    let layer_failure = outcome.status == "failed";
    runtime
        .settle(session, slot, outcome, layer_failure, false)
        .await
}

impl RuntimeService {
    pub async fn select_skill(
        self: &Arc<Self>,
        session: Uuid,
        selector: Option<String>,
    ) -> Result<Value, RpcError> {
        if !self.available() {
            return Err(RpcError::new(NOT_READY, "runtime is not available"));
        }
        self.hydrate(session).await?;
        if !self
            .lock()
            .sessions
            .get(&session)
            .is_some_and(Session::is_active)
        {
            return Err(problem("session is not active"));
        }
        let skill_id = if let Some(selector) = selector {
            let catalog = load_catalog_async(self, self.live_settings().skills.clone()).await?;
            match catalog.resolve(&selector) {
                Ok(id) => Some(id),
                Err(error) => {
                    return Err(RpcError::new(CONFLICT, "skill selection is unavailable")
                        .with_data(error.to_json()));
                }
            }
        } else {
            None
        };
        let event_id = Uuid::new_v4();
        self.append_id(
            session,
            event_id,
            EVENT_KIND,
            json!({"skill_id":skill_id,"generation":self.generation}),
        )
        .await?;
        Ok(
            json!({"command":"/skill","selection_only":true,"queued":true,"selected_id":skill_id,
        "selection_event_id":event_id,"applies":"next_step","effect":"none"}),
        )
    }

    pub async fn skill_catalog(self: &Arc<Self>, session: Uuid) -> Result<Value, RpcError> {
        if !self.available() {
            return Err(RpcError::new(NOT_READY, "runtime is not available"));
        }
        self.hydrate(session).await?;
        let history = self.history(session).await?;
        let (selection, invalid_selection) = selection_from_history(&history);
        let catalog = load_catalog_async(self, self.live_settings().skills.clone()).await?;
        let (mut metadata, _) = catalog.frozen(selection.skill_id.as_deref());
        if invalid_selection {
            record_diagnostic(&mut metadata, "invalid_skill_selection");
        }
        Ok(
            json!({"source":"live_catalog","catalog":metadata,"selected_id":selection.skill_id,
        "selection_event_id":(selection.event_id != Uuid::nil()).then_some(selection.event_id),
        "applies":"next_step","sources":catalog.sources()}),
        )
    }

    /// Read one frozen SKILL.md body from a fresh live catalog. Read-only: no
    /// script execution, no root widening, and no new filesystem path beyond
    /// the loader's existing bounded discovery.
    pub async fn skill_read(
        self: &Arc<Self>,
        session: Uuid,
        id: String,
    ) -> Result<Value, RpcError> {
        if !self.available() {
            return Err(RpcError::new(NOT_READY, "runtime is not available"));
        }
        self.hydrate(session).await?;
        // `skill_catalog` is read-only and never was lifecycle gated; keep the
        // same contract here so an archived session can still show the body of
        // the skills it lists, instead of listing them and then failing.
        let catalog = load_catalog_async(self, self.live_settings().skills.clone()).await?;
        let content = catalog.body(&id).map_err(|error| {
            RpcError::new(CONFLICT, "skill content is unavailable").with_data(error.to_json())
        })?;
        let content = serde_json::to_value(content)
            .map_err(|_| problem("skill content could not be encoded"))?;
        Ok(json!({"content": content}))
    }
}

pub(super) async fn projection(
    runtime: &RuntimeService,
    history: &[JournalEvent],
) -> Result<Value, RpcError> {
    let Some(event) = history
        .iter()
        .rev()
        .find(|event| event.kind == "request.snapshot" && event.payload["purpose"] == "main")
    else {
        return Ok(json!({"available":false,"reason":"no_main_request"}));
    };
    if SNAPSHOT_FIELDS
        .iter()
        .all(|name| event.payload.get(*name).is_none())
    {
        return Ok(json!({"available":false,"reason":"not_recorded"}));
    }
    if SNAPSHOT_FIELDS
        .iter()
        .any(|name| event.payload.get(*name).is_none())
        || event.payload["skills_version"] != 1
        || event.payload["projection_version"].as_u64() < Some(2)
    {
        return Err(problem("invalid skill snapshot schema"));
    }
    let reference: AssetRef = parse(event.payload["skills_asset"].clone())?;
    let system_reference: AssetRef = parse(event.payload["system_asset"].clone())?;
    let expected = event.payload["skills_sha256"]
        .as_str()
        .ok_or_else(|| problem("missing skill digest"))?
        .to_owned();
    let (bytes, system) = runtime
        .db(move |store| {
            Ok((
                verified_asset(&|reference| store.read_asset(reference), &reference)?,
                verified_asset(&|reference| store.read_asset(reference), &system_reference)?,
            ))
        })
        .await?;
    if digest(&bytes) != expected {
        return Err(problem("skill asset digest mismatch"));
    }
    let rendered = String::from_utf8(bytes).map_err(|_| problem("invalid skill asset encoding"))?;
    let system = String::from_utf8(system).map_err(|_| problem("invalid system asset encoding"))?;
    let wrapper = &event.payload["skills"];
    validate_wrapper(wrapper, &rendered, &system, history, Some(event))?;
    Ok(
        json!({"available":true,"source":"last_main_request_snapshot","snapshot_event_id":event.event_id,
        "catalog":wrapper["catalog"],"rendered_sha256":expected,"rendered":rendered,
        "selection_event_id":wrapper["selection_event_id"]}),
    )
}

pub(crate) fn validate_wrapper(
    wrapper: &Value,
    rendered: &str,
    system: &str,
    history: &[JournalEvent],
    snapshot: Option<&JournalEvent>,
) -> Result<(), RpcError> {
    let object = wrapper
        .as_object()
        .ok_or_else(|| problem("invalid skill snapshot wrapper"))?;
    if object.len() != 3
        || !object.contains_key("catalog")
        || !object.contains_key("system_offset")
        || !object.contains_key("selection_event_id")
    {
        return Err(problem("invalid skill snapshot wrapper"));
    }
    crate::skills::validate_frozen_asset(&wrapper["catalog"], rendered).map_err(problem)?;
    let offset = wrapper["system_offset"]
        .as_u64()
        .and_then(|v| usize::try_from(v).ok())
        .ok_or_else(|| problem("invalid skill system offset"))?;
    let end = offset
        .checked_add(rendered.len())
        .ok_or_else(|| problem("invalid skill system offset"))?;
    if system.get(offset..end) != Some(rendered) {
        return Err(problem("skill system offset mismatch"));
    }
    let snapshot_seq = snapshot
        .map(|snapshot| snapshot.seq.parse::<u64>())
        .transpose()
        .map_err(|_| problem("invalid skill snapshot sequence"))?
        .unwrap_or(u64::MAX);
    let latest = history.iter().rfind(|event| {
        event.kind == EVENT_KIND && event.seq.parse::<u64>().unwrap_or(u64::MAX) < snapshot_seq
    });
    match wrapper["selection_event_id"].as_str() {
        Some(raw) => {
            let id =
                Uuid::parse_str(raw).map_err(|_| problem("invalid skill selection reference"))?;
            let selection = latest
                .filter(|event| event.event_id == id)
                .ok_or_else(|| problem("skill selection is not the latest pre-snapshot event"))?;
            let selected = strict_selection(selection)?;
            if selected.skill_id.as_deref() != wrapper["catalog"]["selection"]["id"].as_str()
                && !(selected.skill_id.is_some()
                    && wrapper["catalog"].get("selection_error").is_some())
            {
                return Err(problem("skill selection snapshot mismatch"));
            }
        }
        None if wrapper["selection_event_id"].is_null() => {
            if !wrapper["catalog"]["selection"].is_null() {
                return Err(problem("skill selection lacks its event"));
            }
            if let Some(latest) = latest {
                let recovered = parse_selection(latest).is_err()
                    && wrapper["catalog"]["diagnostics"]
                        .as_array()
                        .is_some_and(|items| {
                            items
                                .iter()
                                .any(|item| item["code"] == "invalid_skill_selection")
                        });
                if !recovered {
                    return Err(problem("skill snapshot omits the latest selection event"));
                }
            }
        }
        _ => return Err(problem("invalid skill selection reference")),
    }
    Ok(())
}
