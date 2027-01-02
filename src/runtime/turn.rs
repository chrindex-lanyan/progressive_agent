//! Runtime turn responsibilities.
use super::tool_description::Version as TitleVersion;
use super::*;
use crate::permission::PermissionMode;
use crate::providers::rejections::RejectionHistory;
use std::borrow::Cow;

/// The frozen main-request prefix. Reusing the prepared prefix in the snapshot
/// keeps the measured body and the persisted body identical even when a system
/// reminder contains an injection timestamp.
#[derive(Clone)]
pub(super) struct MainPrefix {
    pub(super) raw_prompt: String,
    pub(super) system: String,
    /// Byte offset of the additive H-01 suffix in `system` for main requests.
    pub(super) instruction_offset: Option<usize>,
    /// Byte offset of the independently validated H-02 suffix.
    pub(super) skills_offset: Option<usize>,
    pub(super) policy_offset: Option<usize>,
    pub(super) registry: Vec<Value>,
    pub(super) tools: Vec<Value>,
    title_version: TitleVersion,
}

#[derive(Clone, Copy, Default)]
struct MainViewFlags {
    /// Full journal length at read time, before request-only filtering.
    journal_len: usize,
    checkpoint_id: Option<Uuid>,
    checkpoint_history: usize,
    pre_stripped_continuation: bool,
    checkpoint_blackboard_hint: bool,
}

/// Ordered checkpoint summaries and retained events, before this step's edits.
/// Each message has one source ID. The system and transient messages do not.
pub(super) struct MainHistory {
    ids: Vec<Uuid>,
    pub(super) messages: Vec<Value>,
    events: Vec<JournalEvent>,
    flags: MainViewFlags,
}

impl MainHistory {
    fn with_system(self, prefix: &MainPrefix) -> (Vec<Uuid>, Vec<Value>, Vec<JournalEvent>) {
        let mut view = Vec::with_capacity(self.messages.len() + 1);
        view.push(crate::projection::stable_system_message(&prefix.system));
        view.extend(self.messages);
        (self.ids, view, self.events)
    }
}

type ProjectedBody = (Value, Vec<u8>, usize, bool);

/// Owned by one request attempt. Reuse the exact prefix and effective history
/// when planning finishes locally, never across a summary call or checkpoint.
pub(super) struct MeasuredMain {
    prefix: MainPrefix,
    history: MainHistory,
    pub(super) projected: Option<ProjectedBody>,
}

pub(super) struct PrefixLayout {
    pub(super) title_version: TitleVersion,
    follow_user_language: bool,
    tool_examples: prompts::ToolExampleLayout,
    command_example: prompts::CommandExample,
    legacy_blackboard_guidance: bool,
    /// Exact wire definitions owned by a validated protected response. These
    /// are compatibility data, never the current execution registry.
    frozen_tools: Option<Vec<Value>>,
    /// Exact raw prompt bytes (if recorded) and composed system string from the
    /// same validated protected snapshot, used only for compatibility probes.
    frozen_system: Option<(Option<Vec<u8>>, String)>,
}

impl PrefixLayout {
    pub(super) fn for_version(version: TitleVersion) -> Self {
        Self {
            title_version: version,
            frozen_tools: None,
            frozen_system: None,
            command_example: prompts::CommandExample::Policy,
            legacy_blackboard_guidance: false,
            follow_user_language: version != TitleVersion::Legacy,
            tool_examples: match version {
                TitleVersion::Legacy => prompts::ToolExampleLayout::Legacy,
                TitleVersion::RequiredV1 | TitleVersion::OptionalV2 => {
                    prompts::ToolExampleLayout::Concise
                }
            },
        }
    }

    pub(super) fn wire_tools(&self, registry: Vec<Value>) -> Vec<Value> {
        let current = wire_definitions_with_version(registry, self.title_version);
        if let Some(frozen) = &self.frozen_tools {
            fn names(tools: &[Value]) -> std::collections::BTreeSet<&str> {
                tools
                    .iter()
                    .filter_map(|tool| tool["function"]["name"].as_str())
                    .collect()
            }
            let frozen_names = names(frozen);
            let mut current_names = names(&current);
            // Keep additive defaults (including their help entries) out of
            // an existing protected prefix. A newly configured provider or a
            // revoked tool still changes visibility and must be revalidated.
            let additions = [
                crate::tools::SYSTEM_TIME_TOOL,
                crate::tools::GIT_DIFF_TOOL,
                auto_continue_tools::WIRE_NAME,
                "web_extract",
            ]
            .into_iter()
            .filter(|&name| name != "web_extract" || frozen_names.contains("web_search"))
            .filter(|&name| !frozen_names.contains(name) && current_names.remove(name))
            .count();
            if frozen.len() + additions == current.len() && frozen_names == current_names {
                return frozen.clone();
            }
        }
        current
    }

    pub(super) fn compose(&self, raw: &str, environment: &Value, tools: &[Value]) -> String {
        let mut base = prompts::compose_system_with_options(
            raw,
            environment,
            tools,
            self.tool_examples,
            self.command_example,
            self.legacy_blackboard_guidance,
        );
        if self.follow_user_language {
            base.push_str(prompts::RESPONSE_LANGUAGE_GUIDANCE);
        }
        base
    }

    /// Resolve the system prompt and tool schemas for a compatibility preflight
    /// probe. When a validated protected continuation snapshot already exists
    /// with matching raw prompt and tool presence, reuse its exact frozen wire
    /// prefix so legal effort/configuration updates are not false-rejected
    /// because the probe lacks additive runtime tools or prompt suffixes.
    pub(super) fn probe_prefix(
        &self,
        raw: &str,
        environment: &Value,
        definitions: Vec<Value>,
        tools_enabled: bool,
    ) -> (String, Vec<Value>) {
        if let Some(frozen_tools) = &self.frozen_tools
            && frozen_tools.is_empty() != tools_enabled
            && let Some((frozen_prompt, frozen_system)) = &self.frozen_system
            && frozen_prompt
                .as_ref()
                .is_none_or(|prompt| prompt.as_slice() == raw.as_bytes())
        {
            return (frozen_system.clone(), frozen_tools.clone());
        }
        let schemas = if tools_enabled {
            self.wire_tools(definitions)
        } else {
            Vec::new()
        };
        let system = self.compose(raw, environment, &schemas);
        (system, schemas)
    }
}

/// A validated L1 plan that was measured against a rebuilt request. Assets are
/// persisted only by `snapshot_with`; a stop between planning and snapshot
/// leaves no journal reference to them.
pub(super) struct PendingCompaction {
    pub(super) plan: crate::compaction::Plan,
    pub(super) plan_bytes: Vec<u8>,
    pub(super) replacements: Vec<crate::compaction::Replacement>,
    /// Immutable summary asset bytes for a v2 plan; persisted by snapshot_with.
    pub(super) summary: Option<Vec<u8>>,
    /// Asset-only application audit appended only after the v4 main snapshot exists.
    pub(super) summary_audit: Option<Value>,
    /// Belongs to the summary even when this request hides the hint.
    retain_blackboard_note: bool,
    next_segment: bool,
    checkpoint_only: bool,
    manual_l1_reuse: bool,
    pub(super) prefix: MainPrefix,
}

/// One planning boundary shared by cache reuse, expansion and capacity retry.
/// Retries share the same sources. Only the first pass extends the normal
/// recent window to include the entire pending batch.
struct SummaryContext<'a> {
    session: Uuid,
    run: Uuid,
    step: &'a Step,
    prefix: &'a MainPrefix,
    ids: &'a [Uuid],
    sources: &'a [crate::compaction::MessageSource],
    keep: usize,
    checkpoint_id: Option<Uuid>,
    anchor: Option<crate::compaction::ProtocolTokenAnchor>,
    auxiliary: &'a [Value],
    before_body_bytes: usize,
    before_estimate: usize,
}

struct L2Input {
    input_form: crate::compaction::SummaryInputForm,
    coverage: crate::compaction::L2Coverage,
    user: Value,
    request_sha256: String,
    extension: Option<crate::compaction::L2Extension>,
}

/// One validated, persisted summary candidate produced during this L2 attempt.
#[derive(Clone)]
struct L2SummaryRequest {
    excerpted: bool,
    summary: String,
    candidate_id: Uuid,
    snapshot_id: Uuid,
    completion_audit: Option<(String, Option<Value>)>,
}

/// L1 retries share one immutable history. Keep its newly issued summaries
/// (at most two) with their original usage until this step chooses a plan.
#[derive(Default)]
struct L2Attempts {
    generated: HashMap<(String, Option<crate::compaction::L2Extension>), L2SummaryRequest>,
    failure: Option<DeferredL2Failure>,
}

/// A non-fatal summary request failure. The first attempt reports it through the
/// existing L2 fallback path. A failed extension keeps the first candidate.
struct L2AttemptFailure {
    stage: &'static str,
    reason: &'static str,
    provider: Option<Value>,
}

impl L2AttemptFailure {
    fn code(&self) -> &'static str {
        match self.stage {
            "snapshot" => "l2_summary_request_invalid",
            "request" => "l2_summary_request_failed",
            _ => "l2_summary_invalid_output",
        }
    }

    fn detail(&self, step: &Step) -> Value {
        json!({"stage":self.stage,"reason":self.reason,"error":self.provider,
            "selection":step.model.selection,"wire_model":step.model.config.model})
    }
}

/// Real L2 failure captured on Pass 1 when pinned L1 defers blocking for an
/// unpinned retry; replayed on Pass 2 only if Pass 1 actually sent a summary
/// request (`spent > 0`) and Pass 2 cannot issue a new summary due to budget.
struct DeferredL2Failure {
    failure: GateFailure,
    reason: &'static str,
    detail: Value,
}

type PreviewPins = std::collections::BTreeMap<Uuid, String>;

/// Preview sources for one main view. A child plan can add previews while
/// the original manual checkpoint still supplies its persistent tail.
#[derive(Default)]
struct PreviewHistory {
    prev_main_pv: Option<u64>,
    manual_checkpoint: bool,
    fresh_auto: Option<usize>,
    checkpoint_tail: Option<PreviewPins>,
    all: PreviewPins,
    /// Only a child with an L2 interval needs a stable prefix to extend.
    covered: PreviewPins,
    prior_summary_bytes: Option<usize>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GateFailure {
    Budget,
    Window,
}

/// Returns how many leading messages a frozen candidate can contribute as
/// prior material. A candidate that covers exactly the initial coverage is
/// still a valid base: the code can summarize the next contiguous span on top
/// of it instead of discarding a usable summary and failing.
fn l2_candidate_prior_count(
    extension: Option<&crate::compaction::L2Extension>,
    request_sha256: &str,
    applied_covered: Option<usize>,
    initial_coverage: usize,
    initial_request_sha256: &str,
) -> Option<usize> {
    match extension {
        // Any non-empty verified extension remains a valid prior base, including
        // when `initial_coverage` grows past it on large windows while the full
        // prefix still fits inside `L2_SUMMARY_INPUT_MAX_BYTES`.
        Some(extension) if extension.covered > 0 => Some(extension.covered as usize),
        None if request_sha256 == initial_request_sha256 => Some(initial_coverage),
        // A direct summary previously applied for a wider prefix (after lowering
        // `operator_cap`) or a shorter prefix (normal turn growth before hitting
        // `L2_SUMMARY_INPUT_MAX_BYTES`) remains a verifiable prior. Equal-count
        // mismatches are still rejected because `0..initial_coverage` changed.
        None if applied_covered.is_some_and(|count| count > 0 && count != initial_coverage) => {
            applied_covered
        }
        _ => None,
    }
}

impl RuntimeService {
    pub(super) fn check_step_access(
        &self,
        _session: Uuid,
        _step: &Step,
        _workspace: Option<Uuid>,
    ) -> Result<(), chat::ProviderError> {
        Ok(())
    }

    /// The shared session-independent registry. Interval gating and the main
    /// prefix consult the same plan tool entry. The session-aware prefix can
    /// add tools after checking the protected history.
    pub(super) fn main_registry(&self, step: &Step) -> (Value, Vec<Value>) {
        if !step.model.capabilities.tools {
            return (self.backend.context_info(), Vec::new());
        }
        let (environment, mut registry) = self.backend.prompt_parts();
        // Only the main session routes file tools to the shared note.
        if let Some(definition) = registry
            .iter_mut()
            .find(|tool| tool["function"]["name"] == "file.write")
            && let Value::String(description) = &mut definition["function"]["description"]
        {
            description.push_str(
                " @workspace.md: shared notes (4 KiB), update only on explicit user request.",
            );
        }
        registry.extend(super::plan_tools::definitions());
        registry.extend(super::questions::definitions());
        if step.settings.compaction.enabled {
            registry.extend(super::recall_tools::definitions());
        }
        if step.skills.available() {
            registry.extend(super::skills::definitions());
        }
        if super::search_tools::available(self) {
            registry.extend(super::search_tools::definitions(self));
        }
        (environment, registry)
    }

    #[cfg(test)]
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(super) async fn main_prefix(
        &self,
        session: Uuid,
        step: &Step,
    ) -> Result<MainPrefix, RpcError> {
        let mut history = self.history(session).await?;
        self.main_prefix_from_history(session, step, &mut history)
            .await
    }

    pub(super) async fn prepare_main_prefix(
        &self,
        session: Uuid,
        run: Uuid,
        step: &Step,
        history: &mut Vec<JournalEvent>,
    ) -> Result<MainPrefix, RpcError> {
        // Check at the point of freezing the prefix: reconnect may start
        // after planning. The open owns its timeout and publishes its result.
        if step.model.capabilities.tools
            && let Some(open) = self.backend.pending_open()
            && !self.is_standalone_compaction(session, run)
        {
            let cancel = self.token(session, run)?;
            tokio::select! {
                _ = cancel.cancelled() => return Err(problem("step cancelled")),
                _ = open => self.wait_control(session, run, step.id).await?,
            }
        }
        self.main_prefix_from_history(session, step, history).await
    }

    /// The caller already loaded and verified the main view. Reuse its creation
    /// event rather than scanning the complete journal for events(session, 0, 1).
    pub(super) async fn main_prefix_from_history(
        &self,
        session: Uuid,
        step: &Step,
        history: &mut Vec<JournalEvent>,
    ) -> Result<MainPrefix, RpcError> {
        // Mirror the pre-existing main-request rule exactly: a model without
        // tool capability must not observe tools, registry entries or the help
        // reminder. Only main requests can reach this prefix.
        let read_only = self.session_team_read_only(session);
        let (mut environment, mut registry) = self.main_registry(step);
        // Both optional tools must observe the same protected provider prefix.
        let protected = if crate::providers::continuation::enabled(&step.model.config) {
            history.iter().rev().find(|event| {
                event.kind == "request.snapshot"
                    && event.payload["purpose"] == "main"
                    && serde_json::from_value::<ProviderConfig>(
                        event.payload["provider_config"].clone(),
                    )
                    .is_ok_and(|prior| {
                        prior.profile == step.model.config.profile
                            && crate::providers::continuation::enabled(&prior)
                    })
            })
        } else {
            None
        };
        if !read_only
            && super::title_tools::visible_for_prefix(self, session, step, protected).await?
        {
            registry.push(super::title_tools::definition());
        }
        let (creation, team_communication) = if step.model.capabilities.tools {
            self.team_prefix(session, read_only, history).await?
        } else {
            (false, false)
        };
        if creation {
            let max_members = self.live_settings().max_team_members as usize;
            let models = self.available_team_models();
            registry.push(super::team::spawn_definition(max_members, &models));
        }
        if team_communication {
            registry.extend([
                super::team_messaging::send_definition(true),
                super::team_messaging::wait_definition(),
            ]);
        }
        if !read_only && super::web_read_tools::visible_for_prefix(session, step, protected) {
            registry.extend(super::web_read_tools::definitions());
        }
        if read_only {
            let mut allowed = self.read_only_tool_names();
            if team_communication {
                allowed.extend(super::team_messaging::LEADER_NAMES);
            }
            if step.skills.available() {
                allowed.push(super::skills::TOOL_NAME);
            }
            registry.retain(|definition| {
                definition["function"]["name"]
                    .as_str()
                    .is_some_and(|name| allowed.contains(&name))
            });
            // Keep the established read-only order, dropping unavailable backend capabilities.
            allowed.retain(|name| registry.iter().any(|t| t["function"]["name"] == *name));
            super::restrict_help_names(&mut registry, &allowed);
        }
        let layout = if step.model.config.provider_v2.is_none()
            && crate::providers::continuation::enabled(&step.model.config)
        {
            let current = step.model.config.clone();
            // The storage worker needs owned input. Return the same buffer to
            // the planner instead of cloning every event and its JSON payload.
            let events = std::mem::take(history);
            let (layout, events) = self
                .db(move |store| {
                    let layout = Self::request_prefix_layout(store, &events, &current)?;
                    Ok((layout, events))
                })
                .await?;
            *history = events;
            layout
        } else {
            PrefixLayout::for_version(TitleVersion::from_creation(
                history
                    .first()
                    .ok_or_else(|| problem("missing session creation"))?,
            )?)
        };
        #[cfg(test)]
        let layout = legacy_prefix_fixture::apply(session, layout);
        // Stateless `subagent.run` is retired; multi-agent work runs strictly
        // through session Team mode tools.
        let blackboard_enabled = step.model.capabilities.tools && step.blackboard_enabled;
        let (noninteractive, mode) = self
            .lock()
            .sessions
            .get(&session)
            .map_or((false, PermissionMode::ReadOnly), |s| {
                (s.noninteractive, s.permission_mode())
            });
        if mode == PermissionMode::ReadOnly || noninteractive {
            for definition in &mut registry {
                if matches!(
                    definition["function"]["name"].as_str(),
                    Some("command.execute" | "job.start")
                ) {
                    crate::tools::restrict_command_escalation(definition, |scope| {
                        scope == "network"
                    });
                }
            }
        }
        if !read_only && !noninteractive && step.model.capabilities.tools {
            registry.push(auto_continue_tools::definition());
        }
        if !read_only && step.model.capabilities.tools {
            if creation {
                registry.push(super::team::archive_definition());
                registry.push(super::team::stop_definition());
            }
            registry.extend(
                super::plugin_tools::definitions(self)
                    .into_iter()
                    .chain(super::mcp_tools::definitions(self))
                    .map(|(_, tool)| tool),
            );
        }
        if !read_only {
            super::sync_visible_help(
                &mut registry,
                super::team::dynamic_team_tools(&step.model.config),
            );
        }
        let tools = layout.wire_tools(registry.clone());
        #[cfg(test)]
        let tools = legacy_prefix_fixture::apply_tools(session, tools);
        let raw_prompt = step.prompt.content.clone();
        // Preserve the selected base prompt byte-for-byte; AGENTS content is an
        // additive suffix, never a fifth PromptSource or an override.
        if blackboard_enabled && let Some(object) = environment.as_object_mut() {
            object.insert("blackboard".into(), json!(crate::blackboard::VIRTUAL_PATH));
        }
        // Use the same creation snapshot before and after compaction. Keeping
        // the text in the JSON environment preserves the prompt's layout markers.
        if let Some(value) = history
            .first()
            .and_then(|e| e.payload.get("workspace_note_asset"))
        {
            let asset = serde_json::from_value(value.clone())
                .map_err(|_| problem("invalid workspace note reference"))?;
            let bytes = self.db(move |store| store.read_asset(&asset)).await?;
            environment["workspace_note_at_start"] = Value::String(
                String::from_utf8(bytes).map_err(|_| problem("invalid workspace note text"))?,
            );
        }
        let mut system = layout.compose(&raw_prompt, &environment, &tools);
        let instruction_offset = system.len();
        system.push_str(step.instructions.prompt_suffix());
        let skills_offset = system.len();
        system.push_str(step.skills.prompt_suffix());
        let policy_offset = system.len();
        system.push_str(&step.settings.context_policy.suffix());
        Ok(MainPrefix {
            title_version: layout.title_version,
            raw_prompt,
            system,
            instruction_offset: Some(instruction_offset),
            skills_offset: Some(skills_offset),
            policy_offset: Some(policy_offset),
            registry,
            tools,
        })
    }

    // Tool schemas retain their snapshot-based compatibility rule. Language
    // and example layout pin to a matching persisted protected response, not
    // just any snapshot: a request that never left Core cannot bind its prefix.
    pub(super) fn request_prefix_layout(
        store: &Storage,
        history: &[JournalEvent],
        current: &ProviderConfig,
    ) -> Result<PrefixLayout, RpcError> {
        use crate::providers::continuation;
        let creation = history
            .first()
            .ok_or_else(|| problem("missing session creation"))?;
        let mut layout = PrefixLayout::for_version(TitleVersion::from_creation(creation)?);
        // PA v2 binds continuation blocks to the route and model, not the
        // tool catalog. New requests can pick up current schemas immediately.
        if current.provider_v2.is_some() || !continuation::enabled(current) {
            return Ok(layout);
        }
        // Unmarked empty snapshots contain no evidence of the old schema. A
        // marked V2 snapshot does, even if no tools were visible on that turn.
        if let Some(snapshot) = history.iter().rev().find(|event| {
            event.kind == "request.snapshot"
                && event.payload["purpose"] == "main"
                && (event.payload.get(tool_description::VERSION_FIELD).is_some()
                    || event.payload["tool_name_mapping"]
                        .as_object()
                        .is_some_and(|m| !m.is_empty()))
                && serde_json::from_value::<ProviderConfig>(
                    event.payload["provider_config"].clone(),
                )
                .is_ok_and(|config| {
                    config.profile == current.profile && continuation::enabled(&config)
                })
        }) {
            layout.title_version = TitleVersion::from_snapshot(store, snapshot)?;
        }
        let snapshots: std::collections::HashMap<_, _> = history
            .iter()
            .enumerate()
            .filter(|(_, event)| {
                event.kind == "request.snapshot" && event.payload["purpose"] == "main"
            })
            .map(|(index, event)| (event.event_id.to_string(), (index, event)))
            .collect();
        let mut latest = None;
        let mut latest_with_tools = None;
        for (index, response) in history.iter().enumerate().rev().filter(|(_, event)| {
            event.kind == "model.response" && event.payload["purpose"] == "main"
        }) {
            let Some((_, snapshot)) = response.payload["snapshot_event_id"]
                .as_str()
                .and_then(|id| snapshots.get(id).copied())
                .filter(|(source_index, _)| *source_index < index)
            else {
                continue;
            };
            let has_tools = snapshot.payload["tool_name_mapping"]
                .as_object()
                .is_some_and(|mapping| !mapping.is_empty());
            if latest.is_some() && !has_tools {
                continue;
            }
            let Ok(source) = serde_json::from_value::<ProviderConfig>(
                snapshot.payload["provider_config"].clone(),
            ) else {
                continue;
            };
            if source.profile != current.profile || !continuation::enabled(&source) {
                continue;
            }
            let Some(digest) = snapshot.payload["request_sha256"].as_str() else {
                continue;
            };
            let message = message_from(store, response)?;
            if message.get(continuation::FIELD).is_some()
                && continuation::validate_response(&message, &source, digest).is_ok()
                && continuation::validate_config(&message, current).is_ok()
            {
                latest.get_or_insert(snapshot);
                if !current.responses_dynamic_tools {
                    break;
                }
                if has_tools {
                    latest_with_tools = Some(snapshot);
                    break;
                }
            }
        }
        if let Some(latest) = latest {
            let _ = latest_with_tools;
            layout.title_version = TitleVersion::from_snapshot(store, latest)?;
            let tools = tool_description::frozen_tools(store, latest)?;
            layout.frozen_tools = Some(tools);
            // An older snapshot may not record the boundary of the composed base.
            layout.follow_user_language = false;
            layout.tool_examples = prompts::ToolExampleLayout::Legacy;
            layout.command_example = prompts::CommandExample::Legacy;
            layout.legacy_blackboard_guidance = true;
            let system_bytes = latest
                .payload
                .get("system_asset")
                .cloned()
                .and_then(|value| serde_json::from_value(value).ok())
                .map(|system_ref| store.read_asset(&system_ref))
                .transpose()?;
            if let Some(system) = &system_bytes
                && let Ok(text) = std::str::from_utf8(system)
            {
                let prompt_bytes = latest
                    .payload
                    .get("prompt_asset")
                    .cloned()
                    .and_then(|value| serde_json::from_value(value).ok())
                    .map(|prompt_ref| store.read_asset(&prompt_ref))
                    .transpose()?;
                layout.frozen_system = Some((prompt_bytes, text.to_owned()));
            }
            if let Some(offset) = latest.payload["project_instructions"]["system_offset"]
                .as_u64()
                .and_then(|value| usize::try_from(value).ok())
            {
                let system =
                    system_bytes.ok_or_else(|| problem("protected snapshot lacks system asset"))?;
                if let Some(base) = system.get(..offset) {
                    layout.command_example = prompts::CommandExample::from_frozen_base(base);
                    let legacy_bb = crate::blackboard::LEGACY_PROMPT_GUIDANCE.as_bytes();
                    layout.legacy_blackboard_guidance =
                        base.windows(legacy_bb.len()).any(|w| w == legacy_bb);
                    layout.follow_user_language =
                        base.ends_with(prompts::RESPONSE_LANGUAGE_GUIDANCE.as_bytes());
                    layout.tool_examples = if latest.payload["tool_name_mapping"]
                        .as_object()
                        .is_some_and(|m| m.is_empty())
                        && TitleVersion::from_marker(&latest.payload)?
                            == Some(TitleVersion::OptionalV2)
                    {
                        // No tool section (hence no layout tail) was emitted.
                        prompts::ToolExampleLayout::OptionalActionLabel
                    } else {
                        prompts::ToolExampleLayout::from_frozen_base(base)
                    };
                }
            }
        }
        Ok(layout)
    }

    /// Reads the main history once and keeps the raw events so L1 planning can
    /// use frozen tool-result facts without a second storage query.
    pub(super) async fn main_view(
        &self,
        session: Uuid,
        boundary: Option<(Uuid, &Step)>,
    ) -> Result<MainHistory, RpcError> {
        let checkpoint_selection = boundary.and_then(|(_, step)| {
            (step.settings.compaction.enabled && step.settings.compaction.l2_enabled)
                .then(|| json!(step.model.selection))
        });
        let protected_prefix = boundary
            .is_some_and(|(_, step)| crate::providers::continuation::enabled(&step.model.config));
        let projection_config = boundary.map(|(_, step)| step.model.config.clone());
        let standalone =
            boundary.is_some_and(|(run, _)| self.is_standalone_compaction(session, run));
        let blackboard_enabled = boundary.is_some_and(|(_, step)| step.blackboard_enabled);
        let boundary = boundary.map(|(run, step)| (run, step.id, step.clock.clone()));
        self.db(move |s| {
            // Continuation binds the request digest and response, not every
            // earlier list of context IDs. Keep full replay for its checkpoint.
            let checkpoint_config = checkpoint_selection
                .as_ref()
                .zip(projection_config.as_ref());
            let (history, committed_body, journal_len) =
                s.main_request_history(session, checkpoint_config.is_some())?;
            let live_history = crate::projection::live_model_history(&history);
            let mut cached = s.live_checkpoint.take();
            let base = match checkpoint_config {
                Some((selection, config)) => crate::projection::live_checkpoint(
                    &|r| s.read_asset(r),
                    &history,
                    selection,
                    config,
                    committed_body && !protected_prefix,
                    &live_history,
                    &mut cached,
                )?,
                None => None,
            };
            let mut ids = Vec::new();
            let mut messages = Vec::new();
            let mut flags = MainViewFlags {
                journal_len,
                ..Default::default()
            };
            let cutoff = base
                .map(|b| b.last_seq.parse::<u64>())
                .transpose()
                .map_err(|_| problem("invalid checkpoint sequence"))?
                .unwrap_or(0);
            if let (Some(base), Some((_, config))) = (base, checkpoint_config) {
                flags.checkpoint_id = Some(base.snapshot_id);
                flags.checkpoint_history = base.projected_len;
                let hint = if standalone {
                    None
                } else {
                    base.pending_blackboard_hint(&|r| s.read_asset(r), &history)?
                };
                flags.checkpoint_blackboard_hint = blackboard_enabled
                    && (hint.is_some() || base.summaries.values().any(|s| s.note.is_some()));
                let mut retained = history.iter();
                for id in &base.prefix {
                    ids.push(*id);
                    messages.push(
                        if let Some(summary) = base.summary_message(
                            *id,
                            config,
                            flags.checkpoint_blackboard_hint,
                            hint.as_deref(),
                        ) {
                            summary
                        } else {
                            let event = retained
                                .find(|e| e.event_id == *id)
                                .ok_or_else(|| problem("missing retained history"))?;
                            model_message_from(s, event)?
                        },
                    );
                }
            }
            for event in history.iter().filter(|e| {
                (cutoff == 0 || e.seq.parse::<u64>().is_ok_and(|n| n > cutoff))
                    && (live_history(e)
                        || boundary.as_ref().is_some_and(|(run, step, clock)| {
                            crate::projection::is_pending_periodic_notice(e, *run, *step, clock)
                        }))
            }) {
                ids.push(event.event_id);
                messages.push(model_message_from(s, event)?);
            }
            if let Some(config) = projection_config {
                flags.pre_stripped_continuation =
                    crate::providers::continuation::strip_stale_history(&mut messages, &config);
            }
            s.live_checkpoint = cached;
            drop(live_history);
            Ok(MainHistory {
                ids,
                messages,
                events: history,
                flags,
            })
        })
        .await
    }

    pub(super) fn build_body_with_config(
        config: &ProviderConfig,
        messages: &[Value],
        tools: &[Value],
    ) -> Result<ProjectedBody, RpcError> {
        Self::build_projected_body(config, messages, tools, 0, false)
    }

    fn build_projected_body(
        config: &ProviderConfig,
        messages: &[Value],
        tools: &[Value],
        checkpoint_history: usize,
        restoring_previews: bool,
    ) -> Result<ProjectedBody, RpcError> {
        let require_existing_carriers =
            restoring_previews && crate::compaction::has_prefix_bound_continuation(messages);
        if require_existing_carriers && checkpoint_history != 0 {
            return Err(problem("cannot rebase a restored preview prefix"));
        }
        let rebased = checkpoint_history > 0 && crate::providers::continuation::enabled(config);
        let options = crate::providers::responses::ProjectionOptions {
            checkpoint_history: if rebased { checkpoint_history } else { 0 },
            rejections: RejectionHistory::live(config),
            ..Default::default()
        };
        let built = chat::build_request_for_snapshot(config, messages, tools, rebased, options);
        let (body, continuation_reset) = match built {
            Ok(body) => (body, rebased),
            Err(error)
                if !rebased && crate::providers::continuation::is_resettable_error(&error) =>
            {
                // Earlier plain turns may have no carrier after a model switch.
                // Restoring L1 must never require dropping an existing one.
                if require_existing_carriers && config.profile != chat::Profile::OpenAiResponses {
                    return Err(problem("cannot verify restored preview prefix"));
                }
                let body = chat::build_request_for_snapshot(
                    config,
                    messages,
                    tools,
                    true,
                    crate::providers::responses::ProjectionOptions {
                        require_existing_carriers,
                        ..options
                    },
                )
                .map_err(|fallback_error| {
                    let provider_code = fallback_error.code();
                    let provider_kind = fallback_error.kind();
                    if matches!(
                        provider_code,
                        "image_input_count" | "image_total_bytes_exceeded" | "image_bytes_exceeded"
                    ) {
                        problem("image request limit exceeded").with_data(json!({
                            "reason": "image_request_limit",
                            "provider_code": provider_code,
                            "provider_kind": provider_kind,
                            "phase": "request_build"
                        }))
                    } else {
                        problem("context is not a legal provider request").with_data(json!({
                            "reason": "invalid_model_request",
                            "provider_code": provider_code,
                            "provider_kind": provider_kind,
                            "phase": "request_build"
                        }))
                    }
                })?;
                (body, true)
            }
            Err(error) => {
                let provider_code = error.code();
                let provider_kind = error.kind();
                if matches!(
                    provider_code,
                    "image_input_count" | "image_total_bytes_exceeded" | "image_bytes_exceeded"
                ) {
                    return Err(problem("image request limit exceeded").with_data(json!({
                        "reason": "image_request_limit",
                        "provider_code": provider_code,
                        "provider_kind": provider_kind,
                        "phase": "request_build"
                    })));
                }
                return Err(
                    problem("context is not a legal provider request").with_data(json!({
                        "reason": "invalid_model_request",
                        "provider_code": provider_code,
                        "provider_kind": provider_kind,
                        "phase": "request_build"
                    })),
                );
            }
        };
        let body_bytes = encode(&body)?;
        // Deterministic script-aware token estimate (excluding raw base64 image
        // payloads in favor of VISION_IMAGE_ESTIMATE_TOKENS) plus output reserve
        // and 256-token margin.
        let input_tokens = crate::compaction::estimate_request_tokens(&body, &body_bytes);
        let estimate = usize::try_from(
            input_tokens
                .saturating_add(u64::from(config.max_output_tokens))
                .saturating_add(256),
        )
        .unwrap_or(usize::MAX);
        Ok((body, body_bytes, estimate, continuation_reset))
    }

    /// Hydrate at most the latest 2 valid PNG/JPEG tool artifacts into transient
    /// request messages for vision-capable models without altering journal events
    /// or blocking L1/L2 compaction. Uses the exact same selection/hydration logic
    /// as `projection::project_with_checkpoint` so recall and replay stay byte-identical.
    async fn hydrate_tool_images<'a>(
        &self,
        config: &ProviderConfig,
        messages: &'a [Value],
    ) -> Result<Cow<'a, [Value]>, RpcError> {
        let selected = crate::projection::select_tool_images(config, messages);
        if selected.is_empty() {
            return Ok(Cow::Borrowed(messages));
        }
        let loaded = self
            .db(move |store| {
                crate::projection::load_selected_tool_images(selected, |asset| {
                    store.read_asset(asset)
                })
            })
            .await?;
        Ok(crate::projection::apply_tool_images(messages, loaded))
    }

    /// Auxiliary reminders count toward the request gate but have no history
    /// event ID and must never become an L1/L2 coverage candidate.
    async fn measure_main_body(
        &self,
        step: &Step,
        messages: &mut Vec<Value>,
        tools: &[Value],
        auxiliary: &[Value],
        checkpoint_history: usize,
        restoring_previews: bool,
    ) -> Result<(usize, usize), RpcError> {
        self.project_main_body(
            step,
            messages,
            tools,
            auxiliary,
            checkpoint_history,
            restoring_previews,
        )
        .await
        .map(|(_, bytes, estimate, _)| (bytes.len(), estimate))
    }

    async fn project_main_body(
        &self,
        step: &Step,
        messages: &mut Vec<Value>,
        tools: &[Value],
        auxiliary: &[Value],
        checkpoint_history: usize,
        restoring_previews: bool,
    ) -> Result<ProjectedBody, RpcError> {
        // These request-only messages count towards the gate. Restore the history
        // before propagating an encoding error or planning a compression range.
        let history_len = messages.len();
        messages.extend_from_slice(auxiliary);
        let hydrated = self.hydrate_tool_images(&step.model.config, messages).await;
        let measured = hydrated.and_then(|hydrated| {
            Self::build_projected_body(
                &step.model.config,
                &hydrated,
                tools,
                checkpoint_history,
                restoring_previews,
            )
        });
        messages.truncate(history_len);
        measured
    }

    fn context_budget(step: &Step) -> crate::compaction::ContextBudget {
        crate::compaction::ContextBudget::new(
            step.model.capabilities.context_window,
            step.model.config.max_output_tokens,
            step.settings.context_budget_tokens,
        )
        .with_soft_trigger_pct(step.settings.compaction.soft_trigger_pct)
    }

    fn summary_budget(step: &Step) -> crate::compaction::ContextBudget {
        let mut budget = Self::context_budget(step);
        budget.output_reserve = crate::compaction::summary_output_tokens(budget.output_reserve);
        budget
    }

    fn body_input_tokens(config: &ProviderConfig, estimate: usize) -> u64 {
        (estimate as u64)
            .saturating_sub(u64::from(config.max_output_tokens))
            .saturating_sub(256)
    }

    fn snapshot_checkpoint_id(snapshot: &JournalEvent) -> Option<Uuid> {
        snapshot
            .payload
            .get(crate::projection::CHECKPOINT_FIELD)
            .and_then(Value::as_str)
            .and_then(|raw| Uuid::parse_str(raw).ok())
    }

    fn matches_calibration_model(step: &Step) -> impl Fn(&Value) -> bool {
        let selection = json!(step.model.selection);
        let profile = json!(step.model.config.profile);
        let model = json!(step.model.config.model);
        move |snapshot| usage::calibration_model(snapshot) == (&selection, &profile, &model)
    }

    // A v3 child pins only preview hashes to source event IDs. Its measured
    // token count still belongs to the original model.
    fn portable_preview(event: &JournalEvent, checkpoint_id: Option<Uuid>) -> bool {
        checkpoint_id.is_some() && event.payload["projection_version"] == 3
    }

    fn last_main_snapshot_pv(
        history: &[JournalEvent],
        step: &Step,
        checkpoint_id: Option<Uuid>,
    ) -> Option<u64> {
        let matches_model = Self::matches_calibration_model(step);
        history
            .iter()
            .rev()
            .find(|e| {
                e.kind == "request.snapshot"
                    && e.payload["purpose"] == "main"
                    && Self::snapshot_checkpoint_id(e) == checkpoint_id
                    && (matches_model(&e.payload) || Self::portable_preview(e, checkpoint_id))
            })
            .map(|snap| snap.payload["projection_version"].as_u64().unwrap_or(2))
    }

    fn protocol_anchor(
        snapshot: &JournalEvent,
        step: &Step,
        prompt_tokens: u64,
    ) -> Option<crate::compaction::ProtocolTokenAnchor> {
        let payload = &snapshot.payload;
        if payload["context_estimator"].as_str() != Some(crate::compaction::ESTIMATOR) {
            return None;
        }
        let reserve = payload["provider_config"]["max_output_tokens"]
            .as_u64()
            .unwrap_or(u64::from(step.model.config.max_output_tokens));
        let body_estimate_tokens = payload["context_estimate_tokens"]
            .as_u64()?
            .saturating_sub(reserve)
            .saturating_sub(256);
        (prompt_tokens > 0 && body_estimate_tokens > 0).then_some(
            crate::compaction::ProtocolTokenAnchor {
                prompt_tokens,
                body_estimate_tokens,
            },
        )
    }

    // A summary can outlive its route. Its token meter belongs to the
    // original model and request configuration only.
    fn checkpoint_meter(
        history: &[JournalEvent],
        step: &Step,
        index: usize,
    ) -> Option<crate::compaction::ProtocolTokenAnchor> {
        let snapshot = &history[index];
        if snapshot.payload["selection"] != json!(step.model.selection)
            || !crate::projection::checkpoint_config_matches(
                &snapshot.payload["provider_config"],
                &json!(step.model.config),
            )
        {
            return None;
        }
        let id = json!(snapshot.event_id);
        let response = history[index + 1..].iter().rev().find(|event| {
            event.kind == "model.response"
                && event.payload["purpose"] == "main"
                && event.payload["snapshot_event_id"] == id
        })?;
        Self::protocol_anchor(
            snapshot,
            step,
            response.payload["usage"]["prompt_tokens"].as_u64()?,
        )
    }

    /// Pure synchronous lookup of the newest matching main-model protocol anchor.
    ///
    /// Anchors are scoped by model, protocol, checkpoint and projection version so a
    /// compacted `pv=3`/`pv=4` response (whose stripped tool outputs have a very
    /// different tokenization density) cannot poison calibration of raw `pv=2`
    /// requests and cause compaction ping-pong. When no anchor exists yet for
    /// `target_projection_version`, falls back to the newest anchor with the same
    /// model, protocol and checkpoint.
    fn scan_protocol_anchor(
        history: &[JournalEvent],
        step: &Step,
        target_projection_version: Option<u64>,
        checkpoint_id: Option<Uuid>,
    ) -> Option<crate::compaction::ProtocolTokenAnchor> {
        let matches_model = Self::matches_calibration_model(step);
        let mut fallback: Option<crate::compaction::ProtocolTokenAnchor> = None;
        for event in history.iter().rev() {
            // Older snapshots cannot reference a checkpoint created later.
            if Some(event.event_id) == checkpoint_id {
                break;
            }
            if event.kind != "model.response" || event.payload["purpose"] != "main" {
                continue;
            }
            let Some(prompt_tokens) = event
                .payload
                .get("usage")
                .and_then(|u| u.get("prompt_tokens"))
                .and_then(Value::as_u64)
                .filter(|&v| v > 0)
            else {
                continue;
            };
            let Some(snap_id) = event.payload["snapshot_event_id"]
                .as_str()
                .and_then(|raw| Uuid::parse_str(raw).ok())
            else {
                continue;
            };
            let Some(snapshot) = history
                .iter()
                .rev()
                .find(|e| e.kind == "request.snapshot" && e.event_id == snap_id)
            else {
                continue;
            };
            if !matches_model(&snapshot.payload)
                || Self::snapshot_checkpoint_id(snapshot) != checkpoint_id
            {
                continue;
            }
            let Some(candidate) = Self::protocol_anchor(snapshot, step, prompt_tokens) else {
                continue;
            };
            let snap_pv = snapshot.payload["projection_version"].as_u64().unwrap_or(2);
            if target_projection_version.is_none_or(|want| snap_pv == want) {
                return Some(candidate);
            }
            // Only fall back from a higher projection version to a lower one
            // (`pv=3 -> pv=2`, `pv=4 -> pv=3/2`), never from raw `pv=2` to a
            // compacted `pv=3`/`pv=4` anchor whose lower density could
            // under-calibrate raw requests past soft pressure or the hard gate.
            if fallback.is_none() && target_projection_version.is_none_or(|want| snap_pv < want) {
                fallback = Some(candidate);
            }
        }
        fallback
    }

    fn gate_failure(
        step: &Step,
        body_bytes: usize,
        body_input_tokens: u64,
        anchor: Option<crate::compaction::ProtocolTokenAnchor>,
    ) -> Option<GateFailure> {
        let budget = Self::context_budget(step);
        let (calibrated, _) = crate::compaction::calibrate_input_tokens(body_input_tokens, anchor);
        if (body_bytes as u64) <= crate::compaction::MAX_MAIN_REQUEST_WIRE_BYTES
            && calibrated <= budget.send_limit()
        {
            return None;
        }
        if budget.exceeds_operator_cap(calibrated) {
            Some(GateFailure::Budget)
        } else {
            Some(GateFailure::Window)
        }
    }

    fn context_gate_error(failure: GateFailure, reason: &str, detail: &Value) -> RpcError {
        let result_reason = match (failure, reason) {
            (GateFailure::Budget, _) => "context_input_budget_exceeded",
            (GateFailure::Window, "l2_summary_insufficient") => "l2_summary_insufficient",
            (GateFailure::Window, _) => "context_window_exceeded",
        };
        let wire_overflow = detail["before_body_bytes"]
            .as_u64()
            .is_some_and(|bytes| bytes > crate::compaction::MAX_MAIN_REQUEST_WIRE_BYTES);
        // The rejected main request has no snapshot. Keep its calibrated
        // estimate separate from usage of the last request actually sent.
        problem("context blocked before sending the main request; history is unchanged").with_data(
            json!({
                "reason": result_reason,
                "context_block_reason": if wire_overflow { "request_wire_limit" } else { reason },
                "context_input_tokens": detail["pressure_input_tokens"],
                "context_input_limit_tokens": detail["input_limit_tokens"],
            }),
        )
    }

    async fn block_context(
        &self,
        session: Uuid,
        failure: GateFailure,
        detail: Value,
    ) -> Result<Option<PendingCompaction>, RpcError> {
        self.block_context_with_reason(session, failure, "no_legal_transform", detail)
            .await
    }

    async fn block_context_with_reason(
        &self,
        session: Uuid,
        failure: GateFailure,
        reason: &str,
        detail: Value,
    ) -> Result<Option<PendingCompaction>, RpcError> {
        self.flag(session, ControlFlag::BudgetExhausted).await?;
        self.append(
            session,
            "audit.note",
            json!({
                "action": "context_blocked",
                "run_id": detail["run_id"],
                "mode": detail["mode"],
                "summary_failure": detail.get("l2").filter(|v| v.get("selection").is_some()),
                "reason": reason,
                "gate": match failure { GateFailure::Budget => "budget", GateFailure::Window => "window" },
                "detail": detail,
            }),
        )
        .await?;
        Err(Self::context_gate_error(failure, reason, &detail))
    }

    async fn manual_compact_failed(
        &self,
        session: Uuid,
        reason: &str,
        detail: Value,
    ) -> Result<(), RpcError> {
        self.record_compaction_failure(session, true, reason, detail)
            .await
    }

    async fn record_compaction_failure(
        &self,
        session: Uuid,
        manual: bool,
        reason: &str,
        detail: Value,
    ) -> Result<(), RpcError> {
        self.append(
            session,
            "audit.note",
            json!({
                "action": if manual { "manual_compact_failed" } else { "automatic_compact_failed" },
                "summary_failure": detail.get("l2").filter(|v| v.get("selection").is_some()),
                "reason": reason,
                "detail": detail,
            }),
        )
        .await?;
        Ok(())
    }

    async fn automatic_compact_skipped(
        &self,
        session: Uuid,
        step_id: Value,
        reason: &str,
    ) -> Result<(), RpcError> {
        self.append(
            session,
            "audit.note",
            json!({"action":"automatic_compact_skipped", "step_id":step_id, "reason":reason}),
        )
        .await?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn l2_failure(
        &self,
        session: Uuid,
        failure: GateFailure,
        reason: &'static str,
        detail: Value,
        fallback_raw: bool,
        manual: bool,
        capture: Option<&mut Option<DeferredL2Failure>>,
    ) -> Result<Option<PendingCompaction>, RpcError> {
        if let Some(slot) = capture {
            *slot = Some(DeferredL2Failure {
                failure,
                reason,
                detail,
            });
            return Ok(None);
        }
        if fallback_raw {
            if manual || !compaction_skipped(reason) {
                self.record_compaction_failure(session, manual, reason, detail)
                    .await?;
            } else {
                self.automatic_compact_skipped(session, detail["step_id"].clone(), reason)
                    .await?;
            }
            Ok(None)
        } else {
            self.block_context_with_reason(session, failure, reason, detail)
                .await
        }
    }

    fn compaction_pressure(
        step: &Step,
        body_input_tokens: u64,
        anchor: Option<crate::compaction::ProtocolTokenAnchor>,
    ) -> (bool, Option<u64>, u64, &'static str) {
        let budget = Self::context_budget(step);
        let (calibrated, source) =
            crate::compaction::calibrate_input_tokens(body_input_tokens, anchor);
        let soft_limit = budget.soft_pressure_token_limit();
        // Proactive pressure trips at 85% of the hard gate (capped at 500K by
        // default on large windows) using protocol-calibrated tokens when available.
        let under_pressure = soft_limit > 0 && calibrated >= soft_limit;
        let threshold = (soft_limit > 0).then_some(soft_limit);
        (under_pressure, threshold, calibrated, source)
    }

    pub(super) fn is_standalone_compaction(&self, session: Uuid, run: Uuid) -> bool {
        self.lock().sessions.get(&session).is_some_and(|s| {
            s.manual_compact.standalone() && s.owner.as_ref().is_some_and(|o| o.run == run)
        })
    }

    /// Use the ordinary, budgeted L2 path without taking inputs or starting a
    /// conversation turn. Only a fully validated plan becomes a checkpoint.
    async fn compact_history(self: &Arc<Self>, session: Uuid, run: Uuid) -> Result<(), RpcError> {
        let settings = self.live_settings().compaction;
        let skip = if !settings.enabled {
            Some("compaction_disabled")
        } else if !settings.l2_enabled {
            Some("l2_disabled")
        } else if !self
            .db(move |store| {
                let mut found = false;
                store.visit_observed_journal(session, |event| {
                    found |= is_history(event);
                    Ok(())
                })?;
                Ok(found)
            })
            .await?
        {
            Some("l2_no_legal_coverage")
        } else {
            None
        };
        if let Some(reason) = skip {
            return self.manual_compact_failed(session, reason, json!({})).await;
        }
        self.bind_session_model(session).await?;
        let step = self.begin_step(session, run).await?;
        let mut manual = false;
        while let Some(plan) = self
            .prepare_main_request_plan(
                session,
                run,
                &step,
                &[],
                &mut manual,
                None,
                false,
                &mut None,
            )
            .await?
        {
            self.snapshot_with(
                session,
                run,
                &step,
                "main",
                Vec::new(),
                None,
                None,
                Some(&plan),
                None,
            )
            .await?;
            if !plan.next_segment {
                break;
            }
        }
        Ok(())
    }

    fn summary_budget_refused(error: &RpcError) -> bool {
        error
            .data
            .as_ref()
            .is_some_and(|data| data["kind"] == "budget")
    }

    pub(super) async fn run_manual_compaction(self: &Arc<Self>, session: Uuid, run: Uuid) {
        if let Ok(state) = self.state_window(session).await {
            self.emit("session.state", state);
        }
        let result = self.compact_history(session, run).await;
        let budget_refused = result.as_ref().is_err_and(Self::summary_budget_refused);
        if let Err(error) = result {
            let reason = if budget_refused {
                "budget_exhausted"
            } else if self.token(session, run).is_ok_and(|t| t.is_cancelled()) {
                "cancelled"
            } else {
                "manual_compact_error"
            };
            let _ = self
                .manual_compact_failed(session, reason, json!({"code":error.code}))
                .await;
        }
        let pending = {
            let mut coordinator = self.lock();
            let s = coordinator
                .sessions
                .get_mut(&session)
                .expect("owned session");
            s.owner = None;
            std::mem::take(&mut s.manual_compact)
        };
        self.changed.notify_waiters();
        if let Ok(state) = self.state_window(session).await {
            self.emit("session.state", state);
        }
        if let ManualCompact::Standalone {
            wake: true,
            retry_input,
        } = pending
            && !budget_refused
        {
            if let Some(id) = retry_input {
                let _ = self.wake_context_blocked_by_input(session, id).await;
            }
            self.kick(session);
        }
    }

    /// Try compaction under soft pressure or hard admission failure. A queued
    /// manual request still forces L2, independently of pressure.
    #[allow(clippy::too_many_arguments)]
    async fn prepare_main_request_plan(
        &self,
        session: Uuid,
        run: Uuid,
        step: &Step,
        auxiliary: &[Value],
        manual_consumed: &mut bool,
        overflow_failed_bytes: Option<u64>,
        second_segment: bool,
        measured: &mut Option<MeasuredMain>,
    ) -> Result<Option<PendingCompaction>, RpcError> {
        let overflow_recovery = overflow_failed_bytes.is_some();
        let meets_recovery_target =
            |bytes: u64| overflow_failed_bytes.is_none_or(|limit| bytes < limit);
        let settings = &step.settings.compaction;
        let main_view = if settings.enabled {
            let view = self.main_view(session, Some((run, step))).await?;
            step.skills.verify_selection(&view.events)?;
            Some(view)
        } else {
            let expected = step.skills.latest_selection_event_id;
            self.db(move |store| skills::verify_live_selection(store, session, expected))
                .await?;
            None
        };
        // A rejected precheck must not consume a queued /compact. In
        // particular, a second racing selection can end the bounded retry.
        let standalone = self.is_standalone_compaction(session, run);
        let call_limit = if second_segment { 1u8 } else { 2 };
        let manual = if second_segment {
            *manual_consumed
        } else if standalone {
            true
        } else if overflow_recovery {
            false
        } else {
            self.lock().sessions.get_mut(&session).is_some_and(|state| {
                if state.manual_compact != ManualCompact::Queued {
                    return false;
                }
                state.manual_compact = ManualCompact::InStep;
                true
            })
        };
        *manual_consumed = manual;
        let Some(mut main) = main_view else {
            if manual {
                self.manual_compact_failed(session, "compaction_disabled", json!({}))
                    .await?;
            }
            // Disabled compaction keeps the original one-build path: the
            // snapshot itself gates, flags and returns the legacy M1 error.
            return Ok(None);
        };
        let flags = main.flags;
        let protected_image = main
            .events
            .iter()
            .any(|event| event.payload.get("root_image").is_some());
        if protected_image && manual {
            self.manual_compact_failed(session, "root_image_context_protected", json!({}))
                .await?;
            return Ok(None);
        }
        let boundary = Self::checkpoint_boundary(standalone, &step.model.config, &main.messages);
        let auxiliary = boundary.as_deref().unwrap_or(auxiliary);
        let prefix = self
            .prepare_main_prefix(session, run, step, &mut main.events)
            .await?;
        let (ids, mut view, history) = main.with_system(&prefix);
        let mut retain = |prefix, ids, mut messages: Vec<Value>, events, projected| {
            // MainHistory deliberately excludes the synthetic system message.
            messages.remove(0);
            *measured = Some(MeasuredMain {
                prefix,
                projected,
                history: MainHistory {
                    ids,
                    messages,
                    events,
                    flags,
                },
            });
        };
        let checkpoint_id = flags.checkpoint_id;
        let projected = self
            .project_main_body(
                step,
                &mut view,
                &prefix.tools,
                auxiliary,
                flags.checkpoint_history,
                false,
            )
            .await?;
        let (body_bytes, estimate) = (projected.1.len(), projected.2);
        // A new automatic checkpoint already includes its L2 interval. Only the
        // uncovered L1 previews are missing from this step's initial view.
        let previews = self.preview_history(&history, step, checkpoint_id).await?;
        let checkpoint_anchor = previews
            .fresh_auto
            .and_then(|i| Self::checkpoint_meter(&history, step, i));
        let tail = previews
            .checkpoint_tail
            .as_ref()
            .filter(|_| previews.fresh_auto.is_some());
        let body_input_tokens = Self::body_input_tokens(&step.model.config, estimate);
        let raw_anchor = if tail.is_some_and(PreviewPins::is_empty) {
            checkpoint_anchor
        } else {
            Self::scan_protocol_anchor(&history, step, Some(2), checkpoint_id)
        };
        let budget = Self::context_budget(step);
        let (under_pressure, threshold, calibrated_input, calibrated_source) =
            Self::compaction_pressure(step, body_input_tokens, raw_anchor);
        // A new checkpoint's lower meter can defer soft work, but must not
        // loosen either the hard trigger or the original send limit.
        let (gate_input, gate_source) =
            if previews.fresh_auto.is_some() && body_input_tokens > calibrated_input {
                (body_input_tokens, "script_heuristic")
            } else {
                (calibrated_input, calibrated_source)
            };
        let gate = Self::gate_failure(step, body_bytes, gate_input, None);
        let mut non_blocking = gate.is_none() || overflow_recovery || standalone;
        if protected_image {
            if under_pressure && gate.is_none() {
                self.automatic_compact_skipped(
                    session,
                    json!(step.id),
                    "root_image_context_protected",
                )
                .await?;
            }
            return Ok(None);
        }
        // Maintain the existing pressure policy independently of admission.
        let raw_below_trigger = gate.is_none() && gate_input <= budget.hard_trigger_limit();
        let effective_soft_limit = budget.soft_pressure_token_limit();
        let prev_main_pv = previews.prev_main_pv;
        let stay_compacted = matches!(prev_main_pv, Some(3 | 4))
            && effective_soft_limit > 0
            && calibrated_input >= effective_soft_limit.saturating_mul(95) / 100;
        let stay_l2 = prev_main_pv == Some(4) && stay_compacted;
        // Below threshold, preserve existing previews without adding any.
        let mut reuse_only = raw_below_trigger
            && !manual
            && !under_pressure
            && !stay_compacted
            && !overflow_recovery;
        let inherit_tail = tail.is_some_and(|pins| !pins.is_empty());
        let manual_tail = reuse_only && previews.manual_checkpoint;
        let reuse_pv3 = prev_main_pv == Some(3)
            && (!reuse_only
                || checkpoint_id.is_some()
                || crate::compaction::has_prefix_bound_continuation(&view));
        // Lower pressure stops new work, but does not invalidate a short L2
        // summary that is still represented by a verified candidate.
        let reuse_summary = prev_main_pv == Some(4)
            && settings.l2_enabled
            && (!settings.l1_enabled || previews.prior_summary_bytes.is_some());
        if reuse_only
            && !reuse_summary
            && (!settings.l1_enabled || !(inherit_tail || manual_tail || reuse_pv3))
        {
            retain(
                prefix,
                ids,
                view,
                history,
                auxiliary.is_empty().then_some(projected),
            );
            return Ok(None);
        }
        drop(projected);
        let mut failure = gate.unwrap_or(GateFailure::Budget);
        let mut base_detail = json!({
            "run_id": run,
            "step_id": step.id,
            "mode": if manual { "manual" } else { "automatic" },
            "before_body_bytes": body_bytes as u64,
            "before_estimate_tokens": estimate as u64,
            "pressure_input_tokens": gate_input,
            "pressure_input_source": gate_source,
            "pressure_threshold_tokens": threshold,
            "input_estimate_tokens": body_input_tokens.saturating_add(256),
            "input_budget_tokens": budget.input_budget_tokens(),
            "input_limit_tokens": budget.send_limit(),
            "hard_trigger_tokens": budget.hard_trigger_limit(),
            "effective_window_tokens": budget.effective_window(),
            "output_reserve_tokens": budget.output_reserve,
            "model_input_window_tokens": step.model.capabilities.context_window,
            "l1": {"applied": 0, "candidates": 0},
        });
        if manual && !settings.l2_enabled && (gate.is_none() || standalone) {
            self.manual_compact_failed(session, "l2_disabled", json!({"stage":"disabled"}))
                .await?;
            // A queued command must not suppress mandatory L1 work.
            if standalone || raw_below_trigger || !settings.l1_enabled {
                return Ok(None);
            }
        }
        if !settings.l1_enabled && !settings.l2_enabled {
            // Neither mechanical nor summary compression is enabled. Automatic
            // requests keep the legacy snapshot gate; an explicit manual request
            // is reported as blocked instead of pretending to compact.
            if manual {
                let mut detail = base_detail.clone();
                detail["l2"] = json!({"stage":"disabled"});
                return self
                    .block_context_with_reason(session, failure, "l2_disabled", detail)
                    .await;
            }
            if under_pressure && gate.is_none() {
                self.automatic_compact_skipped(session, json!(step.id), "l2_disabled")
                    .await?;
            }
            return Ok(None);
        }
        // Try older history first even when the uncompressed view is too big.
        // A provider overflow retry must still be able to shrink the batch.
        // A new user turn after a stopped run can still end in an old tool
        // group. Only the active run is waiting for its first delivery.
        let mut recent = history.iter().rev();
        let pending_tail = if !overflow_recovery
            && !manual
            && (gate.is_none() || settings.l1_enabled)
            && let Some(response) =
                recent.find(|e| e.kind == "model.response" && e.payload["purpose"] == "main")
            && response.payload["run_id"] == json!(run)
        {
            // An overflow retry reuses the step's inputs without consuming them
            // again. A goal round has one prompt but no queued input IDs.
            let inputs = recent
                .filter(|e| e.kind == "request.snapshot" && e.payload["purpose"] == "main")
                .take_while(|e| e.payload["step_id"] == response.payload["step_id"])
                .filter_map(|e| e.payload["input_ids"].as_array())
                .find(|ids| !ids.is_empty())
                .map_or(1, Vec::len);
            crate::compaction::pending_tool_tail(&view, inputs)
        } else {
            0
        };
        let normal_keep = crate::compaction::effective_keep_recent_messages(
            &view,
            settings.l1_keep_recent_messages,
            budget.recent_keep_budget(),
        );
        let keep_recent_messages = normal_keep.max(pending_tail);
        let recall = prefix.tools.iter().any(|t| {
            t["function"]["name"] == "context_event_get"
                && t["function"]["parameters"]["properties"]
                    .get("call_id")
                    .is_some()
        });
        let (sources, verified) = self
            .build_l1_inputs(session, &ids, &history, recall)
            .await?;
        let mut summary = SummaryContext {
            session,
            run,
            step,
            prefix: &prefix,
            ids: &ids,
            sources: &sources,
            keep: keep_recent_messages,
            checkpoint_id,
            auxiliary,
            anchor: Self::scan_protocol_anchor(&history, step, Some(4), checkpoint_id),
            before_body_bytes: body_bytes,
            before_estimate: estimate,
        };
        if !settings.l1_enabled {
            let l1 = crate::compaction::L1Draft::default();
            return self
                .prepare_l2(
                    &summary,
                    Cow::Owned(history),
                    view,
                    &l1,
                    &base_detail,
                    failure,
                    manual,
                    non_blocking,
                    reuse_only,
                    overflow_recovery,
                    if reuse_only { 0 } else { call_limit },
                    &mut L2Attempts::default(),
                )
                .await;
        }
        let requests_before = self
            .lock()
            .sessions
            .get(&session)
            .and_then(|state| state.owner.as_ref())
            .map_or(0, |owner| owner.requests);
        let l1_anchor = Self::scan_protocol_anchor(&history, step, Some(3), checkpoint_id);
        let mut limits = settings.l1_limits();
        limits.keep_recent_messages = keep_recent_messages;
        let contract = crate::compaction::chat_completions_v1();
        // A later child may have compacted more of the tail. If new limits
        // invalidate that set, the original manual previews may still fit.
        let child = (reuse_summary || (reuse_pv3 && previews.prior_summary_bytes.is_none()))
            .then_some(&previews.all);
        let checkpoint = previews
            .checkpoint_tail
            .as_ref()
            .filter(|_| inherit_tail || manual_tail);
        let alternatives = [
            (child, reuse_summary),
            (
                checkpoint.filter(|pins| reuse_summary || Some(*pins) != child),
                false,
            ),
        ];
        for (pins, with_summary) in alternatives {
            let Some(pins) = pins.filter(|pins| {
                !manual && !overflow_recovery && pins.len() <= limits.max_transforms
            }) else {
                continue;
            };
            let restore = if with_summary {
                crate::compaction::plan_l1_pinned_for_l2
            } else {
                crate::compaction::plan_l1_pinned_only
            };
            let Ok(Some(draft)) = restore(&view, &sources, &limits, &verified, &contract, pins)
            else {
                continue;
            };
            if draft.transforms.len() != pins.len() {
                continue;
            }
            let mut restored = view.clone();
            if draft.apply(&mut restored, &ids).is_err() {
                continue;
            }
            if with_summary {
                // No model call on a cache lookup. On a miss proceed
                // with the same source facts and normal call budget.
                if let Some(pending) = self
                    .prepare_l2(
                        &summary,
                        Cow::Borrowed(&history),
                        restored,
                        &draft,
                        &base_detail,
                        failure,
                        false,
                        true,
                        true,
                        false,
                        0,
                        &mut L2Attempts::default(),
                    )
                    .await?
                {
                    let input = Self::body_input_tokens(
                        &step.model.config,
                        usize::try_from(pending.plan.gate.after_estimate_tokens)
                            .unwrap_or(usize::MAX),
                    );
                    if pending
                        .summary_audit
                        .as_ref()
                        .is_some_and(|a| a["reused"] == true)
                        && pending.plan.gate.window_fallback.is_none()
                        && !Self::compaction_pressure(step, input, summary.anchor).0
                    {
                        retain(prefix, ids, view, history, None);
                        return Ok(Some(pending));
                    }
                }
            } else if let Ok((after_bytes, after_estimate)) = self
                .measure_main_body(
                    step,
                    &mut restored,
                    &prefix.tools,
                    auxiliary,
                    flags.checkpoint_history,
                    true,
                )
                .await
            {
                let estimated = Self::body_input_tokens(&step.model.config, after_estimate);
                let anchor = if inherit_tail {
                    checkpoint_anchor
                } else {
                    l1_anchor
                };
                let (pressure, _, input, source) =
                    Self::compaction_pressure(step, estimated, anchor);
                if let Some(block) = Self::gate_failure(step, after_bytes, input, None) {
                    base_detail["pressure_input_tokens"] = json!(input);
                    base_detail["pressure_input_source"] = json!(source);
                    failure = block;
                    non_blocking = false;
                    reuse_only = false;
                    break;
                } else if pressure || estimated > budget.hard_trigger_limit() {
                    reuse_only = false;
                    break;
                } else if after_bytes < body_bytes
                    && after_estimate < estimate
                    && let Ok(mut pending) = Self::finalize_l1_only_plan(
                        draft,
                        budget,
                        body_bytes,
                        after_bytes,
                        estimate,
                        after_estimate,
                        prefix.clone(),
                    )
                {
                    pending.manual_l1_reuse = manual_tail && Some(pins) == checkpoint;
                    retain(prefix, ids, view, history, None);
                    return Ok(Some(pending));
                }
            }
        }
        if reuse_only {
            retain(prefix, ids, view, history, None);
            return Ok(None);
        }
        // Prefer stable hashes while extending a summary, but always leave
        // room to compact a result too large for a single summary input.
        let pins = if manual || previews.prior_summary_bytes.is_none() {
            &previews.all
        } else {
            &previews.covered
        };
        const ENTRY_WRAPPER_MARGIN_BYTES: usize = 512;
        let oversized_limit = settings
            .l2_enabled
            .then(|| Self::summary_budget(step).summary_input_budget())
            .and_then(|bytes| bytes.checked_sub(previews.prior_summary_bytes.unwrap_or(0)))
            .and_then(|bytes| bytes.checked_sub(ENTRY_WRAPPER_MARGIN_BYTES))
            .filter(|&bytes| bytes > 0);
        let pinned_from_l2 =
            previews.prior_summary_bytes.is_some() && oversized_limit.is_some() && !pins.is_empty();
        let empty = PreviewPins::new();
        let pins = if previews.prior_summary_bytes.is_some() && !pinned_from_l2 {
            &empty
        } else {
            pins
        };
        let mut use_l1_pins = true;
        let mut attempts = L2Attempts::default();
        let mut history = history;
        let mut pass_view = view;
        loop {
            let (draft, pinned_evicted) = crate::compaction::plan_l1_with_pinned(
                &pass_view,
                &sources,
                &limits,
                &verified,
                &contract,
                if use_l1_pins { pins } else { &empty },
                if use_l1_pins && !pins.is_empty() {
                    oversized_limit
                } else {
                    None
                },
            )
            .inspect_err(|error| base_detail["l1_error"] = json!(error.code()))
            .ok()
            .flatten()
            .unwrap_or_default();
            // Only save the original view if active pins actually filled
            // `max_transforms` while extra candidates existed; if pinned L1/L2
            // cannot admit the gate (e.g. JSON double-escaping or parallel
            // multi-tool groups), retry once with pure unpinned top-K before
            // pausing with `context_blocked`.
            // Under soft pressure, keep the cached L2 prefix. Defer the
            // outcome only when this pass can actually be retried.
            let keep_cached_prefix =
                raw_below_trigger && !manual && !overflow_recovery && pinned_from_l2;
            // A single file or log page may itself exceed the send limit.
            // Only as a last resort, allow L1 previews of recent results the
            // model can recover. Pairing, unknown effects and L2 stay protected.
            let next_keep = if gate.is_none() || pending_tail == 0 {
                None
            } else if limits.keep_recent_messages > normal_keep {
                Some(normal_keep)
            } else if limits.keep_recent_messages > 0
                && pending_tail >= normal_keep
                && crate::compaction::recent_results_pageable(
                    &pass_view,
                    &sources,
                    normal_keep,
                    limits.candidate_threshold(),
                )
            {
                Some(0)
            } else {
                None
            };
            let can_retry_unpinned =
                use_l1_pins && pinned_evicted && !(manual && non_blocking) && !keep_cached_prefix;
            let can_retry = next_keep.is_some() || can_retry_unpinned;
            // Only the view is edited in place. A retry needs the same
            // journal, while the final pass can release it before inference.
            let (pass_history, saved_for_retry) = if can_retry {
                (Cow::Borrowed(history.as_slice()), Some(pass_view.clone()))
            } else {
                (Cow::Owned(std::mem::take(&mut history)), None)
            };
            let pass_non_blocking = non_blocking || can_retry;
            let spent = self
                .lock()
                .sessions
                .get(&session)
                .and_then(|state| state.owner.as_ref())
                .map_or(0, |owner| owner.requests.saturating_sub(requests_before));
            let max_new_summaries = call_limit.saturating_sub(u8::try_from(spent).unwrap_or(2));
            let l1 = &draft;
            let mut transformed = pass_view;
            let mut pass_pending: Option<PendingCompaction> = None;
            let mut l1_apply_ok = true;
            if !draft.transforms.is_empty() && draft.apply(&mut transformed, &ids).is_err() {
                if !pass_non_blocking {
                    return self.block_context(session, failure, base_detail).await;
                }
                l1_apply_ok = false;
            }
            if l1_apply_ok {
                let measured = match self
                    .measure_main_body(
                        step,
                        &mut transformed,
                        &prefix.tools,
                        auxiliary,
                        flags.checkpoint_history,
                        false,
                    )
                    .await
                {
                    Ok(value) => Some(value),
                    Err(_) if pass_non_blocking => None,
                    Err(_) => return self.block_context(session, failure, base_detail).await,
                };
                if let Some((after_bytes, after_estimate)) = measured {
                    let after_input_tokens =
                        Self::body_input_tokens(&step.model.config, after_estimate);
                    // A normal pass may reproduce the exact same previews.
                    // Keep their meter only if every target and replacement matches.
                    let same_tail = inherit_tail
                        && !manual
                        && !overflow_recovery
                        && tail.is_some_and(|pins| {
                            pins.len() == l1.transforms.len()
                                && l1.transforms.iter().all(|t| {
                                    pins.get(&t.target_event_id)
                                        == Some(&t.replacement_asset.sha256)
                                })
                        });
                    let anchor = if same_tail {
                        checkpoint_anchor
                    } else {
                        l1_anchor
                    };
                    let (l1_under_pressure, _, calibrated_l1, _) =
                        Self::compaction_pressure(step, after_input_tokens, anchor);
                    let l1_input = after_input_tokens.max(calibrated_l1);
                    let l1_needs_l2 = Self::gate_failure(step, after_bytes, l1_input, None)
                        .is_some()
                        || after_bytes >= body_bytes
                        || after_estimate >= estimate;
                    if l1_needs_l2 {
                        if !settings.l2_enabled {
                            if !pass_non_blocking {
                                let mut detail = base_detail.clone();
                                detail["after_body_bytes"] = json!(after_bytes as u64);
                                detail["after_estimate_tokens"] = json!(after_estimate as u64);
                                detail["l2"] = json!({"stage":"disabled"});
                                return self
                                    .block_context_with_reason(
                                        session,
                                        failure,
                                        "l2_disabled",
                                        detail,
                                    )
                                    .await;
                            }
                        } else if next_keep.is_none()
                            || self
                                .batch_fits_after_summary(&summary, &transformed, pending_tail)
                                .await
                        {
                            pass_pending = self
                                .prepare_l2(
                                    &summary,
                                    pass_history,
                                    transformed,
                                    l1,
                                    &base_detail,
                                    failure,
                                    manual,
                                    non_blocking,
                                    can_retry,
                                    overflow_recovery,
                                    max_new_summaries,
                                    &mut attempts,
                                )
                                .await?;
                        }
                    } else {
                        let mut skip_l1_only = false;
                        // Judge remaining pressure on the L1 view even when the
                        // original request crossed the hard trigger.
                        if settings.l2_enabled
                            && (manual
                                || overflow_recovery
                                || l1_input > budget.hard_trigger_limit()
                                || l1_under_pressure
                                || (raw_below_trigger && stay_l2))
                        {
                            let pending = self
                                .prepare_l2(
                                    &summary,
                                    pass_history,
                                    transformed,
                                    l1,
                                    &base_detail,
                                    failure,
                                    manual,
                                    // L1 fits even if raw cannot be sent.
                                    true,
                                    can_retry && !meets_recovery_target(after_bytes as u64),
                                    overflow_recovery,
                                    max_new_summaries,
                                    &mut attempts,
                                )
                                .await?;
                            let accepted = pending.as_ref().is_some_and(|p| {
                                meets_recovery_target(p.plan.gate.after_body_bytes)
                            });
                            if accepted || (manual && (standalone || raw_below_trigger)) {
                                pass_pending = pending;
                                skip_l1_only = true;
                            }
                        }
                        if !skip_l1_only {
                            if !draft.transforms.is_empty() {
                                match Self::finalize_l1_only_plan(
                                    draft,
                                    budget,
                                    body_bytes,
                                    after_bytes,
                                    estimate,
                                    after_estimate,
                                    prefix.clone(),
                                ) {
                                    Ok(pending) => pass_pending = Some(pending),
                                    Err(_) if pass_non_blocking => {}
                                    Err(error) => {
                                        let mut detail = base_detail;
                                        detail["l1_error"] = json!(error.code());
                                        return self.block_context(session, failure, detail).await;
                                    }
                                }
                            } else if !pass_non_blocking {
                                return self.block_context(session, failure, base_detail).await;
                            }
                        }
                    }
                }
            }
            if let Some(pending) = pass_pending
                && meets_recovery_target(pending.plan.gate.after_body_bytes)
            {
                // L1 rescued the main request. If it had failed, the blocked
                // record would already describe the manual command.
                if manual && !settings.l2_enabled && gate.is_some() {
                    self.manual_compact_failed(session, "l2_disabled", json!({"stage":"disabled"}))
                        .await?;
                }
                return Ok(Some(pending));
            }
            let Some(next_view) = saved_for_retry else {
                if !manual && !settings.l2_enabled && under_pressure && gate.is_none() {
                    self.automatic_compact_skipped(session, json!(step.id), "l2_disabled")
                        .await?;
                }
                return Ok(None);
            };
            let spent_pass1 = self
                .lock()
                .sessions
                .get(&session)
                .and_then(|state| state.owner.as_ref())
                .map_or(0, |owner| owner.requests.saturating_sub(requests_before));
            if spent_pass1 == 0 {
                attempts.failure = None;
            }
            pass_view = next_view;
            if let Some(keep) = next_keep {
                limits.keep_recent_messages = keep;
                summary.keep = normal_keep;
            } else {
                use_l1_pins = false;
            }
        }
    }

    // Only needed after an over-limit request still fails with older L1
    // previews. If even an empty summary cannot admit the new batch, relax
    // the tail before spending a summary request on that same prefix.
    async fn batch_fits_after_summary(
        &self,
        context: &SummaryContext<'_>,
        messages: &[Value],
        pending: usize,
    ) -> bool {
        let older = messages.len() - 1 - pending;
        if older == 0 {
            return false;
        }
        let step = context.step;
        let config = &step.model.config;
        let mut view =
            crate::compaction::view_with_l2_summary(messages, 0..older, "", None, config);
        let checkpoint = chat::semantic_v2::checkpoint_prefix(&view, config);
        self.measure_main_body(
            step,
            &mut view,
            &context.prefix.tools,
            context.auxiliary,
            checkpoint,
            false,
        )
        .await
        .is_ok_and(|(bytes, estimate)| {
            Self::gate_failure(step, bytes, Self::body_input_tokens(config, estimate), None)
                .is_none()
        })
    }

    fn l2_input(
        step: &Step,
        coverage: crate::compaction::L2Coverage,
        input: Vec<u8>,
        input_form: crate::compaction::SummaryInputForm,
        extension: Option<crate::compaction::L2Extension>,
    ) -> Result<Option<L2Input>, &'static str> {
        Ok(
            Self::summary_wire(step, input)?.map(|(user, bytes)| L2Input {
                input_form,
                coverage,
                user,
                request_sha256: digest(&bytes),
                extension,
            }),
        )
    }

    fn summary_wire(step: &Step, input: Vec<u8>) -> Result<Option<(Value, Vec<u8>)>, &'static str> {
        let user = crate::compaction::l2_summary_user_message(input)
            .map_err(|_| "l2_summary_request_invalid")?;
        let config = crate::compaction::summary_request_config(&step.model.config);
        let (_, bytes, estimate, _) = Self::build_body_with_config(
            &config,
            &[
                crate::projection::stable_system_message(crate::compaction::L2_SUMMARY_SYSTEM),
                user.clone(),
            ],
            &[],
        )
        .map_err(|_| "l2_summary_request_invalid")?;
        let input_tokens = Self::body_input_tokens(&config, estimate);
        Ok(Self::summary_budget(step)
            .summary_wire_fits(bytes.len(), input_tokens)
            .then_some((user, bytes)))
    }

    fn fit_l2_input(
        step: &Step,
        view: &[Value],
        sources: &[crate::compaction::MessageSource],
        coverage: &crate::compaction::L2Coverage,
        ends: &[usize],
        prior: Option<(Uuid, usize, &str)>,
    ) -> Result<Option<L2Input>, &'static str> {
        use crate::compaction;
        let Some((&longest, shorter)) = ends.split_last() else {
            return Ok(None);
        };
        let build = |end| {
            let coverage = compaction::L2Coverage {
                covered: coverage.covered[..end].to_vec(),
                insertion_index: coverage.insertion_index,
            };
            let extension = prior.map(|(id, count, _)| compaction::L2Extension {
                previous_candidate_id: id,
                previous_covered: count as u32,
                covered: end as u32,
            });
            for input_form in compaction::SummaryInputForm::PREFERENCE {
                let input = match compaction::l2_summary_input_after(
                    view,
                    sources,
                    &coverage,
                    prior.map(|(_, count, summary)| (count, summary)),
                    input_form,
                ) {
                    Ok(input) => input,
                    Err(compaction::PlanError::Limits) => continue,
                    Err(_) => return Err("l2_summary_input_failed"),
                };
                if input.len() <= Self::summary_budget(step).summary_input_budget()
                    && let Some(input) =
                        Self::l2_input(step, coverage.clone(), input, input_form, extension)?
                {
                    return Ok(Some(input));
                }
            }
            Ok(None)
        };
        if let Some(input) = build(longest)? {
            return Ok(Some(input));
        }
        // Each new entry only appends bytes to a single JSON string in the
        // provider body. Probe legal ends, not arbitrary message indices.
        let (mut low, mut high) = (0, shorter.len());
        let mut best = None;
        while low < high {
            let mid = low + (high - low) / 2;
            if let Some(input) = build(shorter[mid])? {
                best = Some(input);
                low = mid + 1;
            } else {
                high = mid;
            }
        }
        Ok(best)
    }

    /// Shrink data *inside* a structurally valid interval. Reducing a boundary
    /// cannot help when even the first complete group is too large.
    fn fit_recovery_input(
        context: &SummaryContext<'_>,
        view: &[Value],
        coverage: crate::compaction::L2Coverage,
        ceiling: usize,
    ) -> Result<Option<L2Input>, &'static str> {
        use crate::compaction;
        let start = coverage.insertion_index as usize;
        let end = start + coverage.len();
        let entries =
            compaction::l2_summary_entries(&view[start + 1..=end], &context.sources[start..end]);
        let mut bytes = Self::summary_budget(context.step)
            .summary_input_budget()
            .min(ceiling);
        while bytes >= 256 {
            let form = compaction::SummaryInputForm::ExcerptsV1 {
                bytes: bytes as u32,
            };
            let input = form
                .encode(&entries, None)
                .map_err(|_| "l2_summary_input_failed")?;
            if input.len() <= ceiling
                && let Some(fit) =
                    Self::l2_input(context.step, coverage.clone(), input, form, None)?
            {
                return Ok(Some(fit));
            }
            bytes /= 2;
        }
        Ok(None)
    }

    // A compacted plan must fit both the frozen replay estimate and the
    // calibrated input. Crossing the hard trigger alone never invalidates it.
    fn l2_admission(
        step: &Step,
        after_bytes: usize,
        after_input: u64,
        anchor: Option<crate::compaction::ProtocolTokenAnchor>,
    ) -> Result<(), GateFailure> {
        let (calibrated, _) = crate::compaction::calibrate_input_tokens(after_input, anchor);
        Self::gate_failure(step, after_bytes, after_input.max(calibrated), None).map_or(Ok(()), Err)
    }

    #[allow(clippy::too_many_arguments)]
    async fn advance_l2(
        &self,
        step: &Step,
        prefix: &MainPrefix,
        history: &[JournalEvent],
        sources: &[crate::compaction::MessageSource],
        view: &[Value],
        keep_recent_messages: usize,
        skipped: &[crate::compaction::PlanSkipped],
        auxiliary: &[Value],
        initial: &L2Input,
        max_input: usize,
        anchor: Option<crate::compaction::ProtocolTokenAnchor>,
        manual: bool,
        fallback_raw: bool,
        force_advance: bool,
        blackboard_hint: impl Fn(Uuid) -> Option<&'static str>,
    ) -> Result<Option<L2Input>, RpcError> {
        use crate::{compaction, projection};
        let selection = json!(step.model.selection);
        let transport_instance_id = step.model.client.transport_instance_id();
        let candidates = history
            .iter()
            .rev()
            .filter(|event| event.kind == compaction::L2_CANDIDATE_EVENT)
            .filter_map(|event| {
                let candidate: compaction::L2Candidate =
                    serde_json::from_value(event.payload.clone()).ok()?;
                let applied_covered = candidate
                    .extension
                    .is_none()
                    .then(|| {
                        history.iter().rev().find_map(|summary| {
                            (summary.kind == "context.summary"
                                && summary.payload["candidate_event_id"] == json!(event.event_id))
                            .then(|| summary.payload["covered_count"].as_u64())
                            .flatten()
                            .and_then(|covered| usize::try_from(covered).ok())
                        })
                    })
                    .flatten();
                let count = l2_candidate_prior_count(
                    candidate.extension.as_ref(),
                    &candidate.request_sha256,
                    applied_covered,
                    initial.coverage.len(),
                    &initial.request_sha256,
                )?;
                // Require the same frozen provider selection/config. The prior
                // output is historical input, never a cache hit across transports.
                let chain = projection::l2_summary_sources(
                    history,
                    event.event_id,
                    count,
                    &step.model.config,
                    &selection,
                )
                .ok()?;
                let same_transport = candidate.transport_instance_id == transport_instance_id;
                Some((
                    event.event_id,
                    candidate.extension,
                    candidate.request_sha256,
                    same_transport,
                    count,
                    chain,
                ))
            });
        // A metadata match can still describe a different L1 view. Try older
        // candidates on a prefix mismatch, not on a verification error.
        for (id, extension, candidate_sha256, same_transport, count, chain) in candidates {
            let Some((messages, sources_prefix)) = view.get(1..=count).zip(sources.get(..count))
            else {
                continue;
            };
            if !compaction::l2_interval_allowed(view, 0, count) {
                continue;
            }
            let entries = compaction::l2_summary_entries(messages, sources_prefix);
            let config = step.model.config.clone();
            let Some(verified) = self
                .db(move |store| {
                    projection::verify_l2_summary(
                        &|asset| store.read_asset(asset),
                        &chain,
                        &entries,
                        &config,
                    )
                })
                .await?
            else {
                continue;
            };
            let prior = Some((count, verified.rendered.as_str()));
            let Some((mut coverage, new_ends)) = compaction::plan_l2_coverage_for_model(
                view,
                sources,
                keep_recent_messages,
                skipped,
                max_input,
                prior,
                Some(&step.model.config),
            )
            .ok()
            .flatten() else {
                continue;
            };
            let mut cached_wire: Option<Option<L2Input>> = None;
            if coverage.len() > count {
                // A fitting /compact explicitly requests more coverage; soft
                // pressure alone does not justify another call if reuse relieves it.
                // After a transport change under a lowered cap, an older wider
                // candidate cannot be re-sent as-is, so extend from its summary.
                let needs_wire_extension = !same_transport
                    && cached_wire
                        .get_or_insert_with(|| {
                            let mut truncated = coverage.clone();
                            truncated.covered.truncate(count);
                            Self::l2_input(
                                step,
                                truncated,
                                verified.input.clone(),
                                verified.input_form,
                                extension,
                            )
                            .ok()
                            .flatten()
                        })
                        .is_none();
                // Without an admissible raw/L1 request, keep a sendable cached
                // prefix as the baseline for the bounded extension below.
                let keep_cached = same_transport && !fallback_raw;
                let should_advance = if (!keep_cached && (manual || force_advance))
                    || needs_wire_extension
                {
                    true
                } else {
                    let mut previous_view = compaction::view_with_l2_summary(
                        view,
                        0..count,
                        &verified.rendered,
                        blackboard_hint(id),
                        &step.model.config,
                    );
                    let reset =
                        chat::semantic_v2::checkpoint_prefix(&previous_view, &step.model.config);
                    let (previous_bytes, previous_estimate) = self
                        .measure_main_body(
                            step,
                            &mut previous_view,
                            &prefix.tools,
                            auxiliary,
                            reset,
                            false,
                        )
                        .await?;
                    let previous_input =
                        Self::body_input_tokens(&step.model.config, previous_estimate);
                    if keep_cached {
                        Self::l2_admission(step, previous_bytes, previous_input, anchor).is_err()
                    } else {
                        let (pressure, _, calibrated, _) =
                            Self::compaction_pressure(step, previous_input, anchor);
                        previous_bytes as u64 > crate::compaction::MAX_MAIN_REQUEST_WIRE_BYTES
                            || previous_input.max(calibrated)
                                > Self::context_budget(step).hard_trigger_limit()
                            || pressure
                    }
                };
                if should_advance
                    && let Ok(Some(next)) = Self::fit_l2_input(
                        step,
                        view,
                        sources,
                        &coverage,
                        &new_ends,
                        Some((id, count, verified.rendered.as_str())),
                    )
                {
                    return Ok(Some(next));
                }
            }
            if extension.is_none() && count == initial.coverage.len() {
                // The verified direct request is already the initial fallback.
                return Ok(None);
            }
            // A compatible wider or rolled-up prefix keeps its coverage on later
            // steps without re-sending over a lowered cap on the same transport.
            coverage.covered.truncate(count);
            if same_transport {
                if let Ok(user) = compaction::l2_summary_user_message(verified.input) {
                    return Ok(Some(L2Input {
                        input_form: verified.input_form,
                        coverage,
                        user,
                        request_sha256: candidate_sha256,
                        extension,
                    }));
                }
            } else if let Some(input) = cached_wire.unwrap_or_else(|| {
                Self::l2_input(
                    step,
                    coverage,
                    verified.input,
                    verified.input_form,
                    extension,
                )
                .ok()
                .flatten()
            }) {
                return Ok(Some(input));
            }
        }
        Ok(None)
    }

    /// Freeze, send, validate and persist exactly one tool-free summary request.
    /// Non-fatal failures are returned so the first attempt can use the existing
    /// L2 fallback path and a bounded extension retry can retain its predecessor.
    #[allow(clippy::too_many_arguments)]
    async fn request_l2_summary(
        &self,
        session: Uuid,
        run: Uuid,
        step: &Step,
        summary_user: Value,
        input_form: crate::compaction::SummaryInputForm,
        request_sha256: &str,
        extension: Option<crate::compaction::L2Extension>,
        transport_instance_id: Uuid,
    ) -> Result<Result<L2SummaryRequest, L2AttemptFailure>, RpcError> {
        let (summary_snapshot, _) = match self
            .snapshot_with(
                session,
                run,
                step,
                "context_summary",
                Vec::new(),
                Some(vec![summary_user]),
                None,
                None,
                None,
            )
            .await
        {
            Ok(snapshot) => snapshot,
            Err(error) => {
                // Don't disguise stop or storage errors as a compaction failure.
                self.wait_control(session, run, step.id).await?;
                if error.code == STORAGE_ERROR || self.is_poisoned() {
                    return Err(error);
                }
                return Ok(Err(L2AttemptFailure {
                    stage: "snapshot",
                    reason: "request_invalid",
                    provider: None,
                }));
            }
        };
        // Bind the key to the actual frozen request before admission.
        if digest(&encode(&summary_snapshot.1)?) != request_sha256 {
            return Err(problem(
                "frozen L2 summary request no longer matches its input",
            ));
        }
        let completion = match self
            .auxiliary_model(session, run, step, &summary_snapshot)
            .await
        {
            Ok(completion) => completion,
            // A cumulative refusal cancels the owner. Keep the actual reason
            // before wait_control sees the resulting cancellation.
            Err(error) if Self::summary_budget_refused(&error) => return Err(error),
            Err(error) => {
                self.wait_control(session, run, step.id).await?;
                if error.code == STORAGE_ERROR || self.is_poisoned() {
                    return Err(error);
                }
                return Ok(Err(L2AttemptFailure {
                    stage: "request",
                    reason: "provider_error",
                    provider: error
                        .data
                        .and_then(|data| data.get("summary_provider_error").cloned()),
                }));
            }
        };
        let output = if !matches!(
            completion.finish_reason.as_str(),
            "stop" | "end_turn" | "stop_sequence"
        ) {
            Err("incomplete_output")
        } else if completion.message["tool_calls"]
            .as_array()
            .is_some_and(|calls| !calls.is_empty())
        {
            Err("tool_calls_forbidden")
        } else {
            completion.message["content"]
                .as_str()
                .ok_or("missing_content")
                .and_then(crate::compaction::parse_l2_reply)
        };
        let (raw, summary) = match output {
            Ok(output) => output,
            Err(reason) => {
                return Ok(Err(L2AttemptFailure {
                    stage: "output",
                    reason,
                    provider: None,
                }));
            }
        };
        self.wait_control(session, run, step.id).await?;
        // Persist the bounded, parsed result even if main later fails to fit.
        // This is not a main snapshot or context.summary=ok.
        let candidate = crate::compaction::L2Candidate {
            input_form,
            snapshot_event_id: summary_snapshot.0,
            transport_instance_id,
            request_sha256: request_sha256.to_owned(),
            output_asset: self.asset(raw.as_bytes().to_vec()).await?,
            extension,
        };
        let event = self
            .append(
                session,
                crate::compaction::L2_CANDIDATE_EVENT,
                json!(candidate),
            )
            .await?;
        Ok(Ok(L2SummaryRequest {
            excerpted: matches!(
                input_form,
                crate::compaction::SummaryInputForm::ExcerptsV1 { .. }
            ),
            summary,
            candidate_id: event.event_id,
            snapshot_id: summary_snapshot.0,
            completion_audit: Some((completion.finish_reason, completion.usage)),
        }))
    }

    fn initial_l2_input(
        context: &SummaryContext<'_>,
        view: &[Value],
        l1: &crate::compaction::L1Draft,
        start: usize,
        skip_reason: &'static str,
    ) -> Result<L2Input, &'static str> {
        let SummaryContext {
            step,
            sources,
            keep,
            ..
        } = *context;
        let Some((mut coverage, ends)) = crate::compaction::plan_l2_coverage_for_model(
            &view[start..],
            &sources[start..],
            keep,
            &l1.skipped,
            Self::summary_budget(step).summary_input_budget(),
            None,
            Some(&step.model.config),
        )
        .map_err(|_| "l2_planning_failed")?
        else {
            return Err(if crate::compaction::has_prefix_bound_continuation(view) {
                crate::compaction::protected_l2_skip_reason_for_model(
                    view,
                    sources,
                    keep,
                    Some(&step.model.config),
                )
            } else {
                skip_reason
            });
        };
        coverage.insertion_index = start as u32;
        Self::fit_l2_input(step, view, sources, &coverage, &ends, None)?
            .ok_or("l2_summary_wire_limit")
    }

    /// One L2 attempt at a pressure, admission, or manual boundary. It freezes
    /// the step model/settings, sends at most two tool-free summary requests
    /// (one retry, extension or later segment). A checkpoint across a
    /// protected gap never authorizes sending an oversized main body.
    #[allow(clippy::too_many_arguments)]
    async fn prepare_l2(
        &self,
        context: &SummaryContext<'_>,
        mut history: Cow<'_, [JournalEvent]>,
        l1_view: Vec<Value>,
        l1: &crate::compaction::L1Draft,
        raw_detail: &Value,
        failure: GateFailure,
        manual: bool,
        fallback_raw: bool,
        defer_block: bool,
        overflow_recovery: bool,
        max_new_summaries: u8,
        attempts: &mut L2Attempts,
    ) -> Result<Option<PendingCompaction>, RpcError> {
        let SummaryContext {
            session,
            run,
            step,
            prefix,
            ids,
            sources,
            keep,
            checkpoint_id,
            anchor,
            auxiliary,
            before_body_bytes,
            before_estimate,
        } = *context;
        let standalone = manual && self.is_standalone_compaction(session, run);
        let mut remaining = if standalone {
            let spent = self.lock().sessions[&session]
                .owner
                .as_ref()
                .map_or(0, |owner| owner.requests);
            max_new_summaries.min(2u8.saturating_sub(spent.min(2) as u8))
        } else {
            max_new_summaries
        };
        let fail_non_blocking = fallback_raw || defer_block;
        let fail_manual = manual && !defer_block;
        let mut base_detail = raw_detail.clone();
        base_detail["l1"] = json!({"applied": l1.transforms.len(), "candidates": l1.candidates});
        // Retain the canonical input bound separately from the encoded
        // provider body limit, which also counts the envelope and escaping.
        let budget = Self::context_budget(step);
        let max_summary_input = Self::summary_budget(step).summary_input_budget();
        let fits_wire = |input| Self::summary_wire(step, input).map(|request| request.is_some());
        let mut skip_reason = "l2_no_legal_coverage";
        let mut start = if (manual || max_summary_input > 0)
            && !crate::compaction::has_prefix_bound_continuation(&l1_view)
        {
            match crate::compaction::l2_start_with_fit(
                &l1_view,
                sources,
                keep,
                max_summary_input,
                manual,
                &step.model.config,
                fits_wire,
            ) {
                Ok(start) => {
                    // A complete group is available. Automatic planning still
                    // has to fit it in the bounded summary input.
                    if !manual {
                        skip_reason = "l2_input_limit";
                    }
                    start
                }
                Err(reason) => {
                    skip_reason = reason;
                    sources.len()
                }
            }
        } else {
            0
        };
        let board_enabled = step.blackboard_enabled;
        let has_notes = board_enabled
            && self
                .db(move |store| Ok(!store.read_blackboard_file(session)?.is_empty()))
                .await?;
        // A short summary can be reused without a checkpoint. Only its first
        // application decides whether it carries a note, even across board edits.
        let mut original_notes = HashMap::new();
        for event in history
            .iter()
            .filter(|e| crate::projection::is_main_projection(e))
        {
            if let Some(id) = event.payload["context_summary_candidate_event_id"]
                .as_str()
                .and_then(|id| Uuid::parse_str(id).ok())
            {
                original_notes
                    .entry(id)
                    .or_insert(event.payload[crate::projection::RETAIN_NOTE_FIELD] == true);
            }
        }
        let retain_note = |id| original_notes.get(&id).copied().unwrap_or(has_notes);
        let blackboard_hint =
            |id| crate::blackboard::l2_compaction_hint(board_enabled, retain_note(id));
        let transport_instance_id = step.model.client.transport_instance_id();
        let apply = |range, result: &L2SummaryRequest| {
            crate::compaction::view_with_l2_summary(
                &l1_view,
                range,
                &result.summary,
                blackboard_hint(result.candidate_id),
                &step.model.config,
            )
        };
        let next_interval = |end: usize| {
            if crate::compaction::has_prefix_bound_continuation(&l1_view) {
                return None;
            }
            crate::compaction::l2_start_with_fit(
                &l1_view[end..],
                &sources[end..],
                keep,
                max_summary_input,
                manual,
                &step.model.config,
                fits_wire,
            )
            .ok()
            .filter(|offset| *offset > 0)
            .map(|offset| end + offset)
        };
        let recover_range = |start: usize, min_count: usize| {
            let mut range = crate::compaction::recovery_coverage(
                &l1_view[start..],
                &sources[start..],
                keep,
                &l1.skipped,
                &step.model.config,
            )
            .ok()??;
            if range.len() <= min_count {
                return None;
            }
            range.insertion_index = start as u32;
            Self::fit_recovery_input(context, &l1_view, range, max_summary_input).ok()?
        };
        // The regular reader may skip an oversized group and find a shorter
        // suffix. Only widen back across that gap if it is safe to summarize.
        let mut wider = if start > 0
            && start < sources.len()
            && (manual || overflow_recovery || !fallback_raw)
            && !(start == 1 && sources[0].kind == crate::projection::CHECKPOINT_KIND)
        {
            recover_range(0, start)
        } else {
            None
        };
        let (mut coverage, result, mut after_bytes, mut after_estimate, pressure, needs_extension) = loop {
            let initial = if let Some(input) = wider.take() {
                start = 0;
                Ok(input)
            } else {
                Self::initial_l2_input(context, &l1_view, l1, start, skip_reason)
            };
            let initial = initial.or_else(|reason| {
                if matches!(reason, "l2_input_limit" | "l2_summary_wire_limit") {
                    // A size-only rejection can leave the cursor past the last
                    // group. Re-evaluate from the beginning with the same guards.
                    let from = if start == sources.len() { 0 } else { start };
                    if let Some(input) = recover_range(from, 0) {
                        start = from;
                        return Ok(input);
                    }
                }
                Err(reason)
            });
            let initial = match initial {
                Ok(input) => input,
                Err(reason) => {
                    if reason == "l2_summary_wire_limit" {
                        base_detail["l2"] = json!({"stage":"snapshot","reason":"wire_limit"});
                    } else if reason == "l2_summary_request_invalid" {
                        base_detail["l2"] =
                            json!({"stage": "snapshot", "reason": "request_invalid"});
                    }
                    return self
                        .l2_failure(
                            session,
                            failure,
                            reason,
                            base_detail,
                            fail_non_blocking,
                            fail_manual,
                            defer_block.then_some(&mut attempts.failure),
                        )
                        .await;
                }
            };
            let advanced = if start == 0 {
                self.advance_l2(
                    step,
                    prefix,
                    &history,
                    sources,
                    &l1_view,
                    keep,
                    &l1.skipped,
                    auxiliary,
                    &initial,
                    max_summary_input,
                    anchor,
                    manual,
                    fallback_raw,
                    overflow_recovery,
                    blackboard_hint,
                )
                .await?
            } else {
                None
            };
            let L2Input {
                input_form,
                coverage,
                user: summary_user,
                request_sha256,
                extension,
            } = advanced.unwrap_or(initial);
            // Wire fitting can shorten the prefix to the previous checkpoint alone.
            if manual
                && coverage.covered.len() == 1
                && Some(coverage.covered[0].event_id) == checkpoint_id
            {
                return self
                    .l2_failure(
                        session,
                        failure,
                        "l2_input_limit",
                        base_detail,
                        fail_non_blocking,
                        fail_manual,
                        defer_block.then_some(&mut attempts.failure),
                    )
                    .await;
            }
            let config = crate::compaction::summary_request_config(&step.model.config);
            let frozen_config = json!(config);
            let selection = json!(step.model.selection);
            // Use this session's verified history only. The actual summary body
            // digest includes the fixed prompt and each covered entry, not just
            // the count/range. A rebuilt transport differs even after a restart.
            let candidate = history.iter().enumerate().rev().find_map(|(index, event)| {
                if event.kind != crate::compaction::L2_CANDIDATE_EVENT
                    || event.payload["request_sha256"] != request_sha256
                    || event.payload["transport_instance_id"] != json!(transport_instance_id)
                {
                    return None;
                }
                let candidate: crate::compaction::L2Candidate =
                    serde_json::from_value(event.payload.clone()).ok()?;
                let snapshot = history[..index]
                    .iter()
                    .rev()
                    .find(|snapshot| snapshot.event_id == candidate.snapshot_event_id)?;
                (candidate.matches_snapshot(snapshot)
                    && candidate.extension == extension
                    && snapshot.payload["selection"] == selection
                    && snapshot.payload["provider_config"] == frozen_config)
                    .then_some((
                        event.event_id,
                        candidate,
                        snapshot.payload["run_id"] == json!(run)
                            && snapshot.payload["step_id"] == json!(step.id),
                    ))
            });
            // A later interval only needs candidate proofs. Release message
            // bodies before inference unless the caller still needs them.
            if let Cow::Owned(events) = &mut history {
                events.retain(|event| {
                    event.kind == crate::compaction::L2_CANDIDATE_EVENT
                        || (event.kind == "request.snapshot"
                            && event.payload["purpose"] == "context_summary")
                });
            }
            // Archive verification forbids marking a candidate generated in the same
            // (run_id, step_id) as `reused: true`, and re-sending the identical
            // summary request during overflow recovery cannot add coverage.
            if overflow_recovery
                && candidate
                    .as_ref()
                    .is_some_and(|(_, _, same_step)| *same_step)
            {
                return Ok(None);
            }
            let candidate = candidate.map(|(id, candidate, _)| (id, candidate));
            // The same input may have succeeded via a smaller excerpt. Its
            // own snapshot and audit still describe the actual wire request.
            let key = (request_sha256.clone(), extension);
            let generated = attempts.generated.get(&key);
            if generated.is_none() && candidate.is_none() && remaining == 0 {
                if !defer_block && let Some(prior) = attempts.failure.take() {
                    return self
                        .l2_failure(
                            session,
                            prior.failure,
                            prior.reason,
                            prior.detail,
                            fail_non_blocking,
                            fail_manual,
                            None,
                        )
                        .await;
                }
                let mut detail = base_detail.clone();
                detail["l2"] = json!({"stage":"summary_limit"});
                return self
                    .l2_failure(
                        session,
                        failure,
                        "l2_summary_insufficient",
                        detail,
                        fail_non_blocking,
                        fail_manual,
                        defer_block.then_some(&mut attempts.failure),
                    )
                    .await;
            }
            let result = if let Some(generated) = generated {
                generated.clone()
            } else if let Some((candidate_id, candidate)) = candidate {
                let summary = self
                    .db(move |store| {
                        let bytes = store.read_asset(&candidate.output_asset)?;
                        crate::compaction::parse_l2_summary(&bytes)
                            .map(|(_, rendered)| rendered)
                            .map_err(|_| problem("invalid frozen L2 candidate output"))
                    })
                    .await?;
                self.wait_control(session, run, step.id).await?;
                L2SummaryRequest {
                    excerpted: matches!(
                        candidate.input_form,
                        crate::compaction::SummaryInputForm::ExcerptsV1 { .. }
                    ),
                    summary,
                    candidate_id,
                    snapshot_id: candidate.snapshot_event_id,
                    completion_audit: None,
                }
            } else {
                // Each attempt is admitted, charged and journaled independently.
                // A format retry spends the slot otherwise available for extension.
                let send = |user| {
                    self.request_l2_summary(
                        session,
                        run,
                        step,
                        user,
                        input_form,
                        &request_sha256,
                        extension,
                        transport_instance_id,
                    )
                };
                remaining -= 1;
                let result = if remaining > 0 && step.settings.model_retry_limit > 0 {
                    match send(summary_user.clone()).await? {
                        Err(failed)
                            if matches!(
                                failed.reason,
                                "invalid_json" | "invalid_summary_fields"
                            ) =>
                        {
                            self.wait_control(session, run, step.id).await?;
                            remaining -= 1;
                            send(summary_user).await?
                        }
                        Err(failed)
                            if failed
                                .provider
                                .as_ref()
                                .is_some_and(|p| p["code"] == "context_window_exceeded") =>
                        {
                            let ceiling = summary_user["content"].as_str().map_or(0, str::len) / 2;
                            if let Some(smaller) = Self::fit_recovery_input(
                                context,
                                &l1_view,
                                coverage.clone(),
                                ceiling,
                            )
                            .ok()
                            .flatten()
                            {
                                self.wait_control(session, run, step.id).await?;
                                remaining -= 1;
                                self.request_l2_summary(
                                    session,
                                    run,
                                    step,
                                    smaller.user,
                                    smaller.input_form,
                                    &smaller.request_sha256,
                                    None,
                                    transport_instance_id,
                                )
                                .await?
                            } else {
                                Err(failed)
                            }
                        }
                        result => result,
                    }
                } else {
                    send(summary_user).await?
                };
                match result {
                    Ok(created) => {
                        if defer_block {
                            attempts.generated.insert(key, created.clone());
                        }
                        created
                    }
                    Err(failed) => {
                        let mut detail = base_detail.clone();
                        detail["l2"] = failed.detail(step);
                        let reason = failed.code();
                        // A speculative pass defers the gate verdict, but an
                        // actual failed request must survive a successful retry.
                        if defer_block {
                            self.record_compaction_failure(session, manual, reason, detail.clone())
                                .await?;
                        }
                        return self
                            .l2_failure(
                                session,
                                failure,
                                reason,
                                detail,
                                fail_non_blocking,
                                fail_manual,
                                defer_block.then_some(&mut attempts.failure),
                            )
                            .await;
                    }
                }
            };
            let end = start + coverage.len();
            let mut applied_view = apply(start..end, &result);
            let reset = chat::semantic_v2::checkpoint_prefix(&applied_view, &step.model.config);
            let measured = match self
                .measure_main_body(
                    step,
                    &mut applied_view,
                    &prefix.tools,
                    auxiliary,
                    reset,
                    false,
                )
                .await
            {
                Ok(value) => value,
                Err(_) => {
                    let mut detail = base_detail.clone();
                    detail["l2"] = json!({"stage": "final_request"});
                    return self
                        .l2_failure(
                            session,
                            failure,
                            "l2_summary_request_invalid",
                            detail,
                            fail_non_blocking,
                            fail_manual,
                            defer_block.then_some(&mut attempts.failure),
                        )
                        .await;
                }
            };
            let (bytes, estimate) = measured;
            let input = Self::body_input_tokens(&step.model.config, estimate);
            let (pressure, _, calibrated, _) = Self::compaction_pressure(step, input, anchor);
            let needs_extension = bytes as u64 > crate::compaction::MAX_MAIN_REQUEST_WIRE_BYTES
                || input.max(calibrated) > budget.hard_trigger_limit();
            // A valid summary can cost more than the original interval.
            // Keep it raw and try beyond the gap under the same call limit.
            if (bytes >= before_body_bytes || estimate >= before_estimate)
                && remaining > 0
                && (manual || result.completion_audit.is_none() || needs_extension)
                && let Some(next) = next_interval(end)
            {
                start = next;
                continue;
            }
            break (coverage, result, bytes, estimate, pressure, needs_extension);
        };
        drop(history);
        let L2SummaryRequest {
            mut excerpted,
            mut summary,
            mut candidate_id,
            snapshot_id: mut summary_snapshot_id,
            mut completion_audit,
        } = result;
        let first_was_new = completion_audit.is_some();
        let summary_event_candidate = candidate_id;
        // A reused summary costs no request. If raw/L1 cannot be sent, try
        // advancing from this fallback once under soft pressure or on /compact.
        // A freshly generated summary still needs hard pressure for a second
        // automatic request.
        let mut extension_retry: Option<Value> = None;
        let try_extension = (remaining > 0 || !attempts.generated.is_empty())
            && if first_was_new {
                needs_extension || (manual && pressure)
            } else {
                !fallback_raw && (manual || pressure || needs_extension)
            };
        if try_extension && (after_bytes < before_body_bytes || needs_extension) {
            let prior_count = coverage.len();
            let prior_summary = summary.as_str();
            let extension_plan = crate::compaction::plan_l2_coverage_for_model(
                &l1_view[start..],
                &sources[start..],
                keep,
                &l1.skipped,
                max_summary_input,
                Some((prior_count, prior_summary)),
                Some(&step.model.config),
            )
            .ok()
            .flatten();
            let mut next = extension_plan.and_then(|(mut range, ends)| {
                range.insertion_index = start as u32;
                Self::fit_l2_input(
                    step,
                    &l1_view,
                    sources,
                    &range,
                    &ends,
                    Some((candidate_id, prior_count, prior_summary)),
                )
                .ok()
                .flatten()
            });
            // The second call is the last slot. If the ordinary extension would
            // still strand the main request, use a broader bounded reading.
            let blocked = Self::l2_admission(
                step,
                after_bytes,
                Self::body_input_tokens(&step.model.config, after_estimate),
                anchor,
            )
            .is_err();
            if blocked {
                let still_blocked = if let Some(proposed) = &next {
                    let mut probe = crate::compaction::view_with_l2_summary(
                        &l1_view,
                        start..start + proposed.coverage.len(),
                        prior_summary,
                        blackboard_hint(candidate_id),
                        &step.model.config,
                    );
                    let reset = chat::semantic_v2::checkpoint_prefix(&probe, &step.model.config);
                    let (bytes, estimate) = self
                        .measure_main_body(step, &mut probe, &prefix.tools, auxiliary, reset, false)
                        .await?;
                    Self::l2_admission(
                        step,
                        bytes,
                        Self::body_input_tokens(&step.model.config, estimate),
                        anchor,
                    )
                    .is_err()
                } else {
                    true
                };
                let planned = next
                    .as_ref()
                    .map_or(prior_count, |input| input.coverage.len());
                if still_blocked && let Some(wider) = recover_range(start, planned) {
                    next = Some(wider);
                }
            }
            if let Some(next) = next
                && let key = (next.request_sha256.clone(), next.extension)
                && (remaining > 0 || attempts.generated.contains_key(&key))
            {
                let L2Input {
                    input_form: next_form,
                    coverage: next_coverage,
                    user: next_user,
                    request_sha256: next_request_sha256,
                    extension: next_extension,
                } = next;
                // A non-fatal second failure retains the first candidate;
                // storage, stop and poisoned errors still propagate.
                let response = if let Some(previous) = attempts.generated.get(&key) {
                    Ok(previous.clone())
                } else {
                    self.request_l2_summary(
                        session,
                        run,
                        step,
                        next_user,
                        next_form,
                        &next_request_sha256,
                        next_extension,
                        transport_instance_id,
                    )
                    .await?
                };
                match response {
                    Ok(second) => {
                        if defer_block {
                            attempts.generated.insert(key, second.clone());
                        }
                        let mut second_view = apply(start..start + next_coverage.len(), &second);
                        let reset =
                            chat::semantic_v2::checkpoint_prefix(&second_view, &step.model.config);
                        match self
                            .measure_main_body(
                                step,
                                &mut second_view,
                                &prefix.tools,
                                auxiliary,
                                reset,
                                false,
                            )
                            .await
                        {
                            Ok((second_bytes, second_estimate))
                                if second_bytes < after_bytes
                                    && second_estimate < before_estimate
                                    && Self::l2_admission(
                                        step,
                                        second_bytes,
                                        Self::body_input_tokens(
                                            &step.model.config,
                                            second_estimate,
                                        ),
                                        anchor,
                                    )
                                    .is_ok() =>
                            {
                                excerpted =
                                    second.excerpted || (next_extension.is_some() && excerpted);
                                summary = second.summary;
                                candidate_id = second.candidate_id;
                                summary_snapshot_id = second.snapshot_id;
                                completion_audit = second.completion_audit;
                                coverage = next_coverage;
                                after_bytes = second_bytes;
                                after_estimate = second_estimate;
                            }
                            Ok((second_bytes, _)) => {
                                extension_retry = Some(json!({
                                    "attempted": true,
                                    "outcome": "not_adopted",
                                    "candidate_event_id": second.candidate_id,
                                    "after_body_bytes": second_bytes as u64,
                                    "shorter": second_bytes < after_bytes,
                                }));
                            }
                            Err(_) => {
                                extension_retry = Some(json!({
                                    "attempted": true,
                                    "outcome": "measure_failed",
                                    "candidate_event_id": second.candidate_id,
                                }));
                            }
                        }
                    }
                    Err(failed) => {
                        let mut detail = failed.detail(step);
                        detail["extension"] = json!(true);
                        self.record_compaction_failure(
                            session,
                            manual,
                            failed.code(),
                            json!({"l2":detail}),
                        )
                        .await?;
                        extension_retry = Some(json!({
                            "attempted": true,
                            "outcome": "failed",
                            "stage": failed.stage,
                            "reason": failed.reason,
                        }));
                    }
                }
            }
        }
        // A gap prevents a contiguous extension. Keep the current interval
        // as a checkpoint so the next pass can start beyond the gap.
        let end = start + coverage.len();
        let final_after_input = Self::body_input_tokens(&step.model.config, after_estimate);
        let admission = Self::l2_admission(step, after_bytes, final_after_input, anchor);
        let can_continue = after_bytes as u64 <= crate::compaction::MAX_MAIN_REQUEST_WIRE_BYTES
            && remaining > 0
            && extension_retry.is_none()
            && candidate_id == summary_event_candidate;
        // The first interval alone may not fit. Commit it without delivering
        // inputs, then spend at most one remaining call beyond the protected gap.
        let continue_now = can_continue
            && if standalone {
                (first_was_new && pressure) || admission.is_err()
            } else {
                admission.is_err()
                    && !fail_non_blocking
                    && max_new_summaries == 2
                    && auxiliary.is_empty()
            };
        let next_segment =
            ((!manual && start == 0) || continue_now) && next_interval(end).is_some();
        drop(l1_view);
        let intermediate = continue_now && next_segment;
        if let Err(after_failure) = admission
            && !intermediate
        {
            let mut detail = base_detail.clone();
            detail["after_body_bytes"] = json!(after_bytes as u64);
            detail["after_estimate_tokens"] = json!(after_estimate as u64);
            let mut l2_detail = json!({"stage": "gate", "reason": "still_over_budget"});
            if let Some(retry) = extension_retry {
                l2_detail["extension_retry"] = retry;
            }
            detail["l2"] = l2_detail;
            return self
                .l2_failure(
                    session,
                    after_failure,
                    "l2_summary_insufficient",
                    detail,
                    fail_non_blocking,
                    fail_manual,
                    defer_block.then_some(&mut attempts.failure),
                )
                .await;
        }
        if !manual
            && !defer_block
            && !overflow_recovery
            && pressure
            && !first_was_new
            && candidate_id == summary_event_candidate
            && extension_retry.is_none()
        {
            self.automatic_compact_skipped(session, json!(step.id), "l2_no_new_history")
                .await?;
        }
        let summary_bytes = summary.into_bytes();
        let summary_asset = self.asset(summary_bytes.clone()).await?;
        let covered_ids: std::collections::BTreeSet<Uuid> = coverage
            .covered
            .iter()
            .map(|message| message.event_id)
            .collect();
        let mut protected = std::collections::BTreeSet::new();
        for id in ids.iter().skip(ids.len().saturating_sub(keep)) {
            if !covered_ids.contains(id) {
                protected.insert(*id);
            }
        }
        for skipped in &l1.skipped {
            if matches!(
                skipped.reason.as_str(),
                crate::compaction::SKIP_RECENT_WINDOW | crate::compaction::SKIP_UNKNOWN_EFFECT
            ) && ids.contains(&skipped.target_event_id)
                && !covered_ids.contains(&skipped.target_event_id)
            {
                protected.insert(skipped.target_event_id);
            }
        }
        // Record the effective total context window so `validate_plan` enforces
        // the exact same output-reserving boundary as runtime admission.
        let gate = crate::compaction::PlanGate {
            input_limit_bytes: budget.send_limit(),
            budget_tokens: budget.effective_window(),
            window_tokens: u64::from(budget.model_window),
            output_reserve_tokens: u64::from(budget.output_reserve),
            before_body_bytes: before_body_bytes as u64,
            after_body_bytes: after_bytes as u64,
            before_estimate_tokens: before_estimate as u64,
            after_estimate_tokens: after_estimate as u64,
            estimator: crate::compaction::ESTIMATOR.into(),
            window_fallback: None,
        };
        let summary_bytes_len = summary_bytes.len() as u64;
        let plan = crate::compaction::Plan {
            version: crate::compaction::PLAN_FORMAT_VERSION_V2,
            created_at: now(),
            reason: crate::compaction::REASON_BUDGET.into(),
            contract: crate::compaction::PlanContract {
                id: crate::compaction::CONTRACT_ID.into(),
                revision: crate::compaction::CONTRACT_REVISION,
                evidence_status: crate::compaction::CONTRACT_EVIDENCE_STATUS.into(),
            },
            gate: gate.clone(),
            l1: crate::compaction::PlanL1 {
                applied: l1.transforms.len() as u32,
                replaced_bytes: l1.replaced_bytes,
                candidates: l1.candidates,
                transforms: l1.transforms.clone(),
                skipped: l1.skipped.clone(),
            },
            l2: Some(crate::compaction::PlanL2 {
                summary_asset: summary_asset.clone(),
                summary_bytes: summary_bytes_len,
                summary_estimated_tokens: summary_bytes_len.saturating_add(256),
                covered: crate::compaction::PlanCovered {
                    count: coverage.covered.len() as u32,
                    first_event_id: coverage
                        .covered
                        .first()
                        .ok_or_else(|| problem("missing L2 coverage"))?
                        .event_id,
                    last_event_id: coverage
                        .covered
                        .last()
                        .ok_or_else(|| problem("missing L2 coverage"))?
                        .event_id,
                    digest: crate::compaction::covered_digest(&coverage.covered)
                        .map_err(|_| problem("L2 coverage digest failed"))?,
                    messages: coverage.covered.clone(),
                },
                insertion_index: coverage.insertion_index,
                // Legacy plans cap the window fields at 64. The protected
                // IDs above record the full batch, including its prompt.
                keep_recent_messages: keep.min(64) as u32,
                l1_keep_recent_messages: keep.min(64) as u32,
                protected_event_ids: protected.into_iter().collect(),
                before_body_bytes: gate.before_body_bytes,
                after_body_bytes: gate.after_body_bytes,
                before_estimate_tokens: gate.before_estimate_tokens,
                after_estimate_tokens: gate.after_estimate_tokens,
                blackboard_hint: blackboard_hint(candidate_id).map(str::to_owned),
            }),
        };
        let encoded = if intermediate {
            crate::compaction::encode_plan_for_event(&plan, crate::projection::CHECKPOINT_KIND)
        } else {
            crate::compaction::encode_plan(&plan)
        };
        let plan_bytes = match encoded {
            Ok(bytes) => bytes,
            Err(error) => {
                let mut detail = base_detail.clone();
                detail["l2_error"] = json!(error.code());
                return self
                    .l2_failure(
                        session,
                        failure,
                        "l2_plan_invalid",
                        detail,
                        fail_non_blocking,
                        fail_manual,
                        defer_block.then_some(&mut attempts.failure),
                    )
                    .await;
            }
        };
        let covered_event_ids: Vec<Uuid> = coverage
            .covered
            .iter()
            .map(|message| message.event_id)
            .collect();
        let mut summary_event = json!({
            "run_id": run,
            "step_id": step.id,
            "snapshot_event_id": summary_snapshot_id,
            "candidate_event_id": candidate_id,
            "reused": completion_audit.is_none(),
            "purpose": "context_summary",
            "status": "ok",
            "mode": if manual { "manual" } else { "automatic" },
            "summary_asset": summary_asset,
            "summary_sha256": summary_asset.sha256,
            "summary_bytes": summary_bytes_len,
            "covered_event_ids": covered_event_ids,
            "covered_count": coverage.covered.len(),
            "selection": step.model.selection,
        });
        if excerpted {
            summary_event["excerpted"] = json!(true);
        }
        if let Some((finish_reason, usage)) = completion_audit {
            summary_event["finish_reason"] = json!(finish_reason);
            if let Some(usage) = usage.filter(Value::is_object) {
                summary_event["usage"] = usage;
            }
        }
        Ok(Some(PendingCompaction {
            plan,
            plan_bytes,
            replacements: l1.replacements.clone(),
            summary: Some(summary_bytes),
            summary_audit: Some(summary_event),
            retain_blackboard_note: retain_note(candidate_id),
            next_segment,
            checkpoint_only: intermediate,
            manual_l1_reuse: false,
            prefix: prefix.clone(),
        }))
    }

    /// Select the checkpoint and its latest compacted child once. A manual
    /// checkpoint keeps its tail across requests. An automatic one hands it
    /// to the first child, which may explicitly return to raw history.
    async fn preview_history(
        &self,
        history: &[JournalEvent],
        step: &Step,
        checkpoint_id: Option<Uuid>,
    ) -> Result<PreviewHistory, RpcError> {
        let checkpoint =
            checkpoint_id.and_then(|id| history.iter().rposition(|e| e.event_id == id));
        let children = &history[checkpoint.map_or(0, |i| i + 1)..];
        let manual_checkpoint =
            checkpoint.is_some_and(|i| history[i].payload["manual_compact"] == true);
        let fresh_auto = checkpoint.filter(|_| {
            !manual_checkpoint && !children.iter().any(crate::projection::is_main_projection)
        });
        let mut previews = PreviewHistory {
            prev_main_pv: Self::last_main_snapshot_pv(children, step, checkpoint_id),
            manual_checkpoint,
            fresh_auto,
            ..Default::default()
        };
        if !step.settings.compaction.l1_enabled && fresh_auto.is_none() {
            return Ok(previews);
        }

        if let Some(i) = checkpoint
            && (manual_checkpoint || fresh_auto.is_some())
            && let Some(plan) = self.preview_plan(&history[i], step, true).await?
            && let Some(l2) = plan.l2
        {
            let mut tail = Self::preview_pins(plan.l1);
            for message in l2.covered.messages {
                tail.remove(&message.event_id);
            }
            previews.checkpoint_tail = Some(tail);
        }

        let selection = json!(step.model.selection);
        let Some(child) = children.iter().rev().find(|event| {
            event.kind == "request.snapshot"
                && event.payload["purpose"] == "main"
                && Self::snapshot_checkpoint_id(event) == checkpoint_id
                && (event.payload["selection"] == selection
                    || Self::portable_preview(event, checkpoint_id))
                && matches!(event.payload["projection_version"].as_u64(), Some(3 | 4))
        }) else {
            previews.all = previews.checkpoint_tail.clone().unwrap_or_default();
            return Ok(previews);
        };
        if let Some(plan) = self.preview_plan(child, step, false).await? {
            previews.all = Self::preview_pins(plan.l1);
            if let Some(l2) = plan.l2 {
                previews.prior_summary_bytes =
                    Some(usize::try_from(l2.summary_asset.bytes).unwrap_or(usize::MAX));
                for message in l2.covered.messages {
                    if let Some(hash) = previews.all.get(&message.event_id) {
                        previews.covered.insert(message.event_id, hash.clone());
                    }
                }
            }
        }
        Ok(previews)
    }

    fn preview_pins(l1: crate::compaction::PlanL1) -> PreviewPins {
        l1.transforms
            .into_iter()
            .map(|t| (t.target_event_id, t.replacement_asset.sha256))
            .collect()
    }

    async fn preview_plan(
        &self,
        event: &JournalEvent,
        step: &Step,
        checkpoint: bool,
    ) -> Result<Option<crate::compaction::Plan>, RpcError> {
        let payload = &event.payload;
        let has_summary = payload["projection_version"] == 4;
        if has_summary {
            let Ok(config) =
                serde_json::from_value::<chat::ProviderConfig>(payload["provider_config"].clone())
            else {
                return Ok(None);
            };
            // A checkpoint's retained previews are portable. Extending a
            // child summary requires matching the original summary settings.
            if !payload["context_plan_summary"]["l2"].is_object()
                || (!checkpoint
                    && json!(crate::compaction::summary_request_config(&config))
                        != json!(crate::compaction::summary_request_config(
                            &step.model.config
                        )))
            {
                return Ok(None);
            }
        }
        let Ok(reference) = serde_json::from_value::<crate::journal::AssetRef>(
            payload["context_plan_asset"].clone(),
        ) else {
            return Ok(None);
        };
        // read_asset verifies both the length and the digest.
        let bytes = match self.db(move |store| store.read_asset(&reference)).await {
            Ok(bytes) => bytes,
            Err(error) if error.code == STORAGE_ERROR || self.is_poisoned() => return Err(error),
            Err(_) => return Ok(None),
        };
        Ok(
            crate::compaction::decode_plan_for_event(&bytes, &event.kind)
                .ok()
                .filter(|plan| plan.l2.is_some() == has_summary),
        )
    }

    fn finalize_l1_only_plan(
        mut draft: crate::compaction::L1Draft,
        budget: crate::compaction::ContextBudget,
        before_body_bytes: usize,
        after_body_bytes: usize,
        before_estimate: usize,
        after_estimate: usize,
        prefix: MainPrefix,
    ) -> Result<PendingCompaction, crate::compaction::PlanError> {
        // Record the effective total context window so `input_limit_bytes`
        // deducts output_reserve_tokens + 256 and matches `send_limit()`.
        let gate = crate::compaction::PlanGate {
            input_limit_bytes: budget.send_limit(),
            budget_tokens: budget.effective_window(),
            window_tokens: u64::from(budget.model_window),
            output_reserve_tokens: u64::from(budget.output_reserve),
            before_body_bytes: before_body_bytes as u64,
            after_body_bytes: after_body_bytes as u64,
            before_estimate_tokens: before_estimate as u64,
            after_estimate_tokens: after_estimate as u64,
            estimator: crate::compaction::ESTIMATOR.into(),
            window_fallback: None,
        };
        let contract = crate::compaction::chat_completions_v1();
        let replacements = std::mem::take(&mut draft.replacements);
        let plan = draft.into_plan(
            &contract,
            crate::compaction::PlanMeta {
                created_at: now(),
                gate,
            },
        )?;
        let plan_bytes = crate::compaction::encode_plan(&plan)?;
        Ok(PendingCompaction {
            plan,
            plan_bytes,
            replacements,
            summary: None,
            summary_audit: None,
            retain_blackboard_note: false,
            next_segment: false,
            checkpoint_only: false,
            manual_l1_reuse: false,
            prefix,
        })
    }

    async fn build_l1_inputs(
        &self,
        session: Uuid,
        ids: &[Uuid],
        history: &[JournalEvent],
        recall: bool,
    ) -> Result<
        (
            Vec<crate::compaction::MessageSource>,
            std::collections::BTreeSet<Uuid>,
        ),
        RpcError,
    > {
        let events: HashMap<Uuid, &JournalEvent> = history
            .iter()
            .map(|event| (event.event_id, event))
            .collect();
        let mut sources = Vec::with_capacity(ids.len());
        let observed = crate::projection::observed_unknown_results(history);
        // Forked results have no local intent. Recall tools also exclude their
        // own replies, so neither should advertise a direct read.
        let readable: HashSet<&str> = history
            .iter()
            .filter_map(|e| {
                if !recall || e.kind != "tool.intent" {
                    return None;
                }
                let name = e.payload["plan"]["name"].as_str()?;
                if crate::recall::NAMES.contains(&name) {
                    return None;
                }
                e.payload["call_id"].as_str()
            })
            .collect();
        for id in ids {
            let event = events
                .get(id)
                .ok_or_else(|| problem("compaction history identity mismatch"))?;
            let tool_result = if event.kind == "tool.result" {
                let call_id = event.payload["call_id"]
                    .as_str()
                    .and_then(|value| Uuid::parse_str(value).ok())
                    .ok_or_else(|| problem("compaction tool result identity mismatch"))?;
                let provider_tool_id = event.payload["provider_tool_id"]
                    .as_str()
                    .ok_or_else(|| problem("compaction tool result provider identity mismatch"))?
                    .to_owned();
                let status = event.payload["status"].as_str().unwrap_or("").to_owned();
                let effect = event.payload["effect"].as_str().unwrap_or("").to_owned();
                Some(crate::compaction::ToolResultFacts {
                    call_id,
                    provider_tool_id,
                    status,
                    effect,
                    verified: false,
                    observed: observed.contains(id),
                    direct_read: event.payload["call_id"]
                        .as_str()
                        .is_some_and(|c| readable.contains(c)),
                })
            } else {
                None
            };
            let (seq, kind) = if matches!(
                event.kind.as_str(),
                "request.snapshot" | crate::projection::CHECKPOINT_KIND
            ) {
                let last: Uuid = serde_json::from_value(
                    event.payload["context_plan_summary"]["l2"]["covered"]["last_event_id"].clone(),
                )
                .map_err(|_| problem("invalid context checkpoint cutoff"))?;
                let original = events
                    .get(&last)
                    .ok_or_else(|| problem("missing context checkpoint cutoff"))?;
                (
                    original.seq.clone(),
                    crate::projection::CHECKPOINT_KIND.into(),
                )
            } else {
                (event.seq.clone(), event.kind.clone())
            };
            sources.push(crate::compaction::MessageSource {
                event_id: *id,
                seq,
                kind,
                tool_result,
            });
        }
        let verified: std::collections::BTreeSet<Uuid> = self
            .db(move |s| s.list_verifications(session))
            .await?
            .into_iter()
            // Acknowledgement allows the session to continue without resolving the effect.
            .filter(|record| {
                record.resolution != crate::journal::VerificationResolution::AcknowledgedUnknown
            })
            .map(|record| record.call_id)
            .collect();
        for source in &mut sources {
            if let Some(facts) = &mut source.tool_result {
                facts.verified = verified.contains(&facts.call_id);
            }
        }
        Ok((sources, verified))
    }

    pub(super) async fn snapshot_main(
        &self,
        session: Uuid,
        run: Uuid,
        step: &mut Step,
        input_ids: Vec<Uuid>,
        auxiliary: Option<Vec<Value>>,
        reminder: Option<Value>,
    ) -> Result<(Uuid, Value), RpcError> {
        self.wait_control(session, run, step.id).await?;
        let requests_before = self
            .lock()
            .sessions
            .get(&session)
            .and_then(|state| state.owner.as_ref())
            .filter(|owner| owner.run == run)
            .map(|owner| owner.requests)
            .ok_or_else(|| problem("owner ended"))?;
        let mut retried = false;
        loop {
            let mut manual_consumed = false;
            let mut measured = None;
            let prepared = self
                .prepare_main_request(
                    session,
                    run,
                    step,
                    auxiliary.as_deref().unwrap_or_default(),
                    &mut manual_consumed,
                    &mut measured,
                )
                .await;
            #[cfg(all(test, target_os = "linux"))]
            if prepared.is_ok() {
                super::tests::pause_notify_race(
                    self,
                    super::tests::NotifyRaceSite::PostPrepareMain,
                )
                .await;
            }
            let prepared_some = matches!(prepared, Ok(Some(_)));
            let result = match prepared {
                Ok(plan) => {
                    self.snapshot_with(
                        session,
                        run,
                        step,
                        "main",
                        input_ids.clone(),
                        auxiliary.clone(),
                        reminder.clone(),
                        plan.as_ref(),
                        measured,
                    )
                    .await
                }
                Err(error) => Err(error),
            }
            .map(|(snapshot, versions)| {
                step.versions = versions;
                snapshot
            });
            if retried || !result.as_ref().is_err_and(skills::selection_changed) {
                return result;
            }
            // Re-freeze just Skills, not the step, its inputs, or a goal round.
            // Never send a second summary request to recover a main snapshot.
            self.wait_control(session, run, step.id).await?;
            let can_retry = {
                let mut coord = self.lock();
                if let Some(state) = coord.sessions.get_mut(&session)
                    && state
                        .owner
                        .as_ref()
                        .is_some_and(|owner| owner.run == run && owner.requests == requests_before)
                {
                    // Only restore /compact when a cached plan (0 requests sent)
                    // was discarded by the skill switch; Ok(None) already
                    // recorded manual_compact_failed.
                    if manual_consumed && prepared_some {
                        state.manual_compact = ManualCompact::Queued;
                    }
                    true
                } else {
                    false
                }
            };
            if !can_retry {
                return result;
            }
            let skill_events = self
                .db(move |store| skills::step_evidence(store, session, None))
                .await?;
            step.skills =
                skills::load_for_step(self, skill_events, step.settings.skills.clone()).await?;
            self.wait_control(session, run, step.id).await?;
            retried = true;
        }
    }

    /// Attempts at most one bounded compaction and replacement frozen main
    /// snapshot after a provider returns structured `context_window_exceeded`.
    /// Never consumes `input_ids` or queued `/compact`, never pauses the session
    /// with `context_blocked`, never duplicates already-committed wake/interval
    /// reminders (which already live in `history` via `reminder.injected`),
    /// clears an already-started `help_reminder` so `failure_reminder` replay
    /// stays valid, and only publishes a snapshot strictly smaller than
    /// `failed_snapshot`.
    pub(super) async fn snapshot_main_for_overflow(
        &self,
        session: Uuid,
        run: Uuid,
        step: &mut Step,
        failed_snapshot: &(Uuid, Value),
    ) -> Result<Option<(Uuid, Value)>, RpcError> {
        let settings = &step.settings.compaction;
        if !settings.enabled || (!settings.l1_enabled && !settings.l2_enabled) {
            return Ok(None);
        }
        self.wait_control(session, run, step.id).await?;
        // `snapshot #1` already emitted `model.request.started`, which marks
        // this consecutive-failure streak as reminded in `failure_reminder::state`.
        step.help_reminder = None;
        let failed_body_bytes = encode(&failed_snapshot.1)?.len() as u64;
        let mut manual_consumed = false;
        let prepared = match self
            .prepare_main_request_plan(
                session,
                run,
                step,
                &[],
                &mut manual_consumed,
                Some(failed_body_bytes),
                false,
                &mut None,
            )
            .await
        {
            Ok(plan) => plan,
            Err(error) => {
                self.wait_control(session, run, step.id).await?;
                if error.code == STORAGE_ERROR || self.is_poisoned() {
                    return Err(error);
                }
                return Ok(None);
            }
        };
        let Some(pending) = prepared else {
            return Ok(None);
        };
        if pending.plan.gate.after_body_bytes >= failed_body_bytes {
            return Ok(None);
        }
        let (recovery, versions) = match self
            .snapshot_with(
                session,
                run,
                step,
                "main",
                Vec::new(),
                None,
                None,
                Some(&pending),
                None,
            )
            .await
        {
            Ok(snapshot) => snapshot,
            Err(error) => {
                self.wait_control(session, run, step.id).await?;
                if error.code == STORAGE_ERROR || self.is_poisoned() {
                    return Err(error);
                }
                return Ok(None);
            }
        };
        self.append(
            session,
            "audit.note",
            json!({
                "action": "provider_overflow_recovery",
                "run_id": run,
                "step_id": step.id,
                "failed_snapshot_event_id": failed_snapshot.0,
                "recovery_snapshot_event_id": recovery.0,
                "before_body_bytes": failed_body_bytes,
                "after_body_bytes": pending.plan.gate.after_body_bytes,
            }),
        )
        .await?;
        step.versions = versions;
        Ok(Some(recovery))
    }

    pub(super) async fn prepare_main_request(
        &self,
        session: Uuid,
        run: Uuid,
        step: &Step,
        auxiliary: &[Value],
        manual_started: &mut bool,
        measured: &mut Option<MeasuredMain>,
    ) -> Result<Option<PendingCompaction>, RpcError> {
        let result = async {
            let first = self
                .prepare_main_request_plan(
                    session,
                    run,
                    step,
                    auxiliary,
                    manual_started,
                    None,
                    false,
                    measured,
                )
                .await?;
            let Some(plan) = first.as_ref().filter(|p| p.checkpoint_only) else {
                return Ok(first);
            };
            self.snapshot_with(
                session,
                run,
                step,
                "main",
                Vec::new(),
                None,
                None,
                Some(plan),
                measured.take(),
            )
            .await?;
            self.wait_control(session, run, step.id).await?;
            drop(first);
            self.prepare_main_request_plan(
                session,
                run,
                step,
                auxiliary,
                manual_started,
                None,
                true,
                measured,
            )
            .await
        }
        .await;
        if *manual_started
            && let Some(state) = self.lock().sessions.get_mut(&session)
            && state.manual_compact == ManualCompact::InStep
        {
            state.manual_compact = ManualCompact::Idle;
        }
        result
    }

    #[cfg(test)]
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(super) async fn snapshot(
        &self,
        session: Uuid,
        run: Uuid,
        step: &Step,
        purpose: &str,
        input_ids: Vec<Uuid>,
        auxiliary: Option<Vec<Value>>,
    ) -> Result<(Uuid, Value), RpcError> {
        self.snapshot_with(
            session, run, step, purpose, input_ids, auxiliary, None, None, None,
        )
        .await
        .map(|(snapshot, _)| snapshot)
    }

    // An idle Anthropic session may end in an assistant turn. Its unsent
    // checkpoint projection needs a user boundary to pass the wire validator.
    // The placeholder never enters history or a subsequent live request.
    fn checkpoint_boundary(
        standalone: bool,
        config: &ProviderConfig,
        context: &[Value],
    ) -> Option<Vec<Value>> {
        (standalone
            && config.anthropic_thinking.is_some()
            && context.last().is_some_and(|m| m["role"] == "assistant"))
        .then(|| vec![json!({"role":"user","content":"[checkpoint]"})])
    }

    // A preview folded into the summary is no longer present in the main input.
    fn visible_l1_previews(plan: &crate::compaction::Plan) -> HashSet<(Uuid, &str)> {
        let covered: HashSet<_> = plan
            .l2
            .iter()
            .flat_map(|l2| &l2.covered.messages)
            .map(|m| m.event_id)
            .collect();
        plan.l1
            .transforms
            .iter()
            .filter(|t| !covered.contains(&t.target_event_id))
            .map(|t| (t.target_event_id, t.replacement_asset.sha256.as_str()))
            .collect()
    }

    // Compare adjacent main views, including standalone checkpoints and manual
    // reuse. An intervening raw request resets the baseline, even if an older
    // plan is still eligible for pinning.
    async fn l1_preview_delta(
        &self,
        history: &[JournalEvent],
        plan: &crate::compaction::Plan,
    ) -> Option<Value> {
        let current = Self::visible_l1_previews(plan);
        let mut reused = 0;
        if !current.is_empty()
            && let Some(last) = history
                .iter()
                .rev()
                .find(|e| crate::projection::is_main_projection(e))
        {
            match last.payload["projection_version"].as_u64()? {
                1 | 2 => {}
                3 | 4 => {
                    let reference: crate::journal::AssetRef =
                        serde_json::from_value(last.payload["context_plan_asset"].clone()).ok()?;
                    // This comparison is display-only. Missing evidence omits
                    // the counts without turning an optional read into a storage fault.
                    let bytes = self
                        .db(move |store| Ok(store.read_asset(&reference).ok()))
                        .await
                        .ok()??;
                    let prior =
                        crate::compaction::decode_plan_for_event(&bytes, &last.kind).ok()?;
                    reused = current
                        .intersection(&Self::visible_l1_previews(&prior))
                        .count();
                }
                _ => return None,
            }
        }
        Some(json!({"added": current.len() - reused, "reused": reused}))
    }

    #[allow(clippy::too_many_arguments)]
    async fn snapshot_with(
        &self,
        session: Uuid,
        run: Uuid,
        step: &Step,
        purpose: &str,
        input_ids: Vec<Uuid>,
        auxiliary: Option<Vec<Value>>,
        reminder: Option<Value>,
        compaction: Option<&PendingCompaction>,
        measured: Option<MeasuredMain>,
    ) -> Result<((Uuid, Value), state::VisibleVersions), RpcError> {
        self.wait_control(session, run, step.id).await?;
        let config = if purpose == "context_summary" {
            crate::compaction::summary_request_config(&step.model.config)
        } else {
            step.model.config.clone()
        };
        // A concurrent append may have changed the effective history. Rebuild
        // on that boundary; the final guarded append still checks Skill changes.
        let mut projected = None;
        let (main_view, prefix) = if let Some(input) = measured
            && self.db(move |s| s.event_count(session)).await? == input.history.flags.journal_len
        {
            projected = input.projected;
            (Some(input.history), input.prefix)
        } else if purpose == "main" {
            let mut main = self.main_view(session, Some((run, step))).await?;
            step.skills.verify_selection(&main.events)?;
            let prefix = match compaction {
                Some(pending) => pending.prefix.clone(),
                None => {
                    self.prepare_main_prefix(session, run, step, &mut main.events)
                        .await?
                }
            };
            (Some(main), prefix)
        } else if purpose == "context_summary" {
            (
                None,
                MainPrefix {
                    title_version: TitleVersion::RequiredV1, // auxiliary; not persisted
                    raw_prompt: crate::compaction::L2_SUMMARY_SYSTEM.to_owned(),
                    system: crate::compaction::L2_SUMMARY_SYSTEM.to_owned(),
                    instruction_offset: None,
                    policy_offset: None,
                    skills_offset: None,
                    registry: Vec::new(),
                    tools: Vec::new(),
                },
            )
        } else {
            return Err(problem("unsupported snapshot purpose"));
        };
        let auxiliary = if let Some(messages) = auxiliary {
            if purpose == "context_summary" {
                if messages.is_empty()
                    || messages
                        .iter()
                        .any(|message| message["role"] != "user" || !message["content"].is_string())
                {
                    return Err(problem("unsupported summary input message source"));
                }
                Some(messages)
            } else if reminder.is_some() {
                if messages.is_empty()
                    || messages
                        .iter()
                        .any(|message| message["role"] != "user" || !message["content"].is_string())
                {
                    return Err(problem("unsupported reminder auxiliary message"));
                }
                Some(messages)
            } else {
                let injected_at = now();
                let mut rendered = Vec::with_capacity(messages.len());
                for message in messages {
                    if message["role"] != "user" {
                        return Err(problem("unsupported auxiliary message source"));
                    }
                    let content = message["content"]
                        .as_str()
                        .ok_or_else(|| problem("auxiliary content must be text"))?;
                    rendered.push(crate::context::render_harness_message(
                        crate::context::HarnessOrigin::ApprovalRequest,
                        &injected_at,
                        &injected_at,
                        content,
                    )?);
                }
                Some(rendered)
            }
        } else {
            None
        };
        if reminder.is_some() && (purpose != "main" || auxiliary.is_none()) {
            return Err(problem(
                "reminder auxiliary is only valid for a main snapshot",
            ));
        }
        // Build the same full view the planner measured: system at index 0,
        // then one message per frozen context event. apply_transforms maps a
        // target event to messages[index + 1], so it must run on the full view.
        let flags = main_view
            .as_ref()
            .map(|main| main.flags)
            .unwrap_or_default();
        let checkpoint_id = flags.checkpoint_id;
        let main_anchor = if compaction.is_none() {
            main_view.as_ref().and_then(|main| {
                Self::scan_protocol_anchor(&main.events, step, Some(2), checkpoint_id)
            })
        } else {
            None
        };
        let preview_delta = match (&main_view, compaction) {
            (Some(main), Some(pending)) => self.l1_preview_delta(&main.events, &pending.plan).await,
            _ => None,
        };
        let (context_ids, mut messages) = if let Some(main) = main_view {
            let (ids, mut messages, _) = main.with_system(&prefix);
            if let Some(pending) = compaction {
                crate::compaction::apply_previews(
                    &mut messages,
                    &ids,
                    &pending.plan.l1.transforms,
                    &pending.replacements,
                )
                .map_err(|_| {
                    problem("frozen compaction plan no longer matches the rebuilt request")
                })?;
                if let Some(l2) = &pending.plan.l2 {
                    let summary = pending
                        .summary
                        .as_deref()
                        .ok_or_else(|| problem("frozen L2 plan has no summary asset"))?;
                    crate::compaction::apply_l2_summary(&mut messages, &ids, l2, summary, &config)
                        .map_err(|_| {
                            problem("frozen L2 summary no longer matches the rebuilt request")
                        })?;
                }
            }
            (ids, messages)
        } else {
            (
                Vec::new(),
                vec![crate::projection::system_message_for_context(
                    &prefix.system,
                    &step.clock,
                    &config,
                    purpose == "context_summary",
                )],
            )
        };
        let auxiliary = auxiliary.or_else(|| {
            Self::checkpoint_boundary(
                purpose == "main" && self.is_standalone_compaction(session, run),
                &config,
                &messages,
            )
        });
        let new_prefix = compaction
            .and_then(|c| c.plan.l2.as_ref())
            .map(|_| chat::semantic_v2::checkpoint_prefix(&messages, &config));
        let checkpoint_history = new_prefix.unwrap_or(flags.checkpoint_history);
        let retained_tail = new_prefix.is_some_and(|n| n < messages.len() - 1);
        let auxiliary_start = auxiliary.map(|extra| {
            let start = messages.len();
            messages.extend(extra);
            start
        });
        // Only a plain main request can reuse its measured wire body. Approval
        // messages are rendered here and can have a different timestamp.
        let (body, body_bytes, estimate, body_reset) = if let Some(body) = projected
            && auxiliary_start.is_none()
            && compaction.is_none()
        {
            body
        } else {
            let hydrated = self.hydrate_tool_images(&config, &messages).await?;
            Self::build_projected_body(
                &config,
                &hydrated,
                &prefix.tools,
                checkpoint_history,
                compaction.is_some_and(|c| c.plan.l2.is_none()),
            )?
        };
        let continuation_reset = body_reset || flags.pre_stripped_continuation;
        if let Some(pending) = compaction {
            if pending.plan.gate.after_body_bytes != body_bytes.len() as u64
                || pending.plan.gate.after_estimate_tokens != estimate as u64
            {
                return Err(problem(
                    "frozen compaction plan no longer matches the rebuilt request",
                ));
            }
        } else if purpose == "context_summary" {
            // Summary requests share the frozen effective window (`min(window,
            // operator_cap)`) with a separate output cap. An operator cap bounds both
            // main and auxiliary requests. No request is admitted here: let L2
            // fall back to raw if it fits, or record the main gate failure.
            let summary_input_tokens = Self::body_input_tokens(&config, estimate);
            if !Self::summary_budget(step).summary_wire_fits(body_bytes.len(), summary_input_tokens)
            {
                return Err(problem("summary request exceeds the frozen context budget"));
            }
        } else if let Some(failure) = Self::gate_failure(
            step,
            body_bytes.len(),
            Self::body_input_tokens(&config, estimate),
            main_anchor,
        ) {
            let settings = &step.settings.compaction;
            let reason = if !settings.enabled {
                "compaction_disabled"
            } else if messages
                .iter()
                .any(|m| m.get(crate::images::MESSAGE_FIELD).is_some())
            {
                "root_image_context_protected"
            } else if !settings.l2_enabled {
                "l2_disabled"
            } else {
                "no_legal_transform"
            };
            let (input, _) = crate::compaction::calibrate_input_tokens(
                Self::body_input_tokens(&config, estimate),
                main_anchor,
            );
            self.flag(session, ControlFlag::BudgetExhausted).await?;
            return Err(Self::context_gate_error(
                failure,
                reason,
                &json!({
                    "before_body_bytes": body_bytes.len(),
                    "pressure_input_tokens": input,
                    "input_limit_tokens": Self::context_budget(step).send_limit(),
                }),
            ));
        }
        // Keep only the auxiliary tail for its separate snapshot asset. The
        // main request and visible versions no longer borrow the message view.
        let mut versions = tool_loop::visible_versions(&messages, session);
        let auxiliary = auxiliary_start.map(|start| messages.split_off(start));
        drop(messages);
        let prompt_asset = self.asset(prefix.raw_prompt.into_bytes()).await?;
        let system_asset = self.asset(prefix.system.into_bytes()).await?;
        let tools_asset = self.asset(encode(&prefix.tools)?).await?;
        let tool_registry_asset = self.asset(encode(&prefix.registry)?).await?;
        let request_asset = self.asset(body_bytes).await?;
        let request_sha256 = &request_asset.sha256;
        let projection_version = match compaction {
            Some(pending) if pending.plan.l2.is_some() => 4,
            Some(_) => 3,
            None => 2,
        };
        let mut payload = json!({"run_id":run,"step_id":step.id,"generation":self.generation,"purpose":purpose,
            "selection":step.model.selection,"model_capabilities":step.model.capabilities,"prompt_source":if purpose == "main" { step.prompt.source } else { prompts::PromptSource::Builtin },
            "provider_config":config,"prompt_asset":prompt_asset,"system_context_version":match purpose {
                "main" => crate::projection::STABLE_SYSTEM_CONTEXT_VERSION,
                "context_summary" => crate::projection::SUMMARY_SYSTEM_CONTEXT_VERSION,
                _ => 1,
            },"system_asset":system_asset,"tools_asset":tools_asset,"tool_registry_asset":tool_registry_asset,
            "tool_name_mapping":Self::tool_name_mapping(&prefix.tools),"context_event_ids":context_ids,
            "input_ids":input_ids,"step_clock":step.clock,"projection_version":projection_version,
            "request_sha256":request_sha256,"context_estimate_tokens":estimate,"context_estimator":crate::compaction::ESTIMATOR});
        if let Some(id) = checkpoint_id {
            payload[crate::projection::CHECKPOINT_FIELD] = json!(id);
            if flags.checkpoint_blackboard_hint {
                payload[crate::projection::CHECKPOINT_HINT_FIELD] = json!(true);
            }
        }
        payload["request_body_asset"] = json!(request_asset);
        if purpose == "main" {
            RejectionHistory::live(&config).record(&mut payload);
            if prefix.title_version == TitleVersion::OptionalV2 {
                payload[tool_description::VERSION_FIELD] = json!(prefix.title_version as u8);
            }
            if step.settings.context_policy.active() {
                payload["context_policy"] = json!(crate::context_policy::FrozenPolicy {
                    version: 1,
                    settings: step.settings.context_policy.clone(),
                    system_offset: prefix
                        .policy_offset
                        .ok_or_else(|| problem("main snapshot lacks policy offset"))?,
                });
            }
            // The additive instruction body is an immutable request asset. The
            // existing raw prompt asset remains exactly the selected base prompt.
            let instruction_asset = self
                .asset(step.instructions.prompt_suffix().as_bytes().to_vec())
                .await?;
            let instruction_sha256 = instruction_asset.sha256.clone();
            payload["project_instructions_version"] = json!(1);
            payload["project_instructions_asset"] = json!(instruction_asset);
            payload["project_instructions_sha256"] = json!(instruction_sha256);
            let mut metadata = step.instructions.snapshot_json();
            metadata["base_prompt_source"] = json!(step.prompt.source);
            metadata["system_offset"] = json!(
                prefix
                    .instruction_offset
                    .ok_or_else(|| problem("main snapshot lacks instruction offset"))?
            );
            metadata["scope_dirs"] = json!(
                step.instruction_scope_dirs
                    .iter()
                    .map(|path| {
                        path.components()
                            .filter_map(|c| match c {
                                std::path::Component::Normal(part) => Some(part.to_string_lossy()),
                                _ => None,
                            })
                            .collect::<Vec<_>>()
                            .join("/")
                    })
                    .collect::<Vec<_>>()
            );
            payload["project_instructions"] = metadata;
            if step.skills.recorded {
                let asset = self
                    .asset(step.skills.prompt_suffix().as_bytes().to_vec())
                    .await?;
                payload["skills_version"] = json!(1);
                payload["skills_sha256"] = json!(asset.sha256.clone());
                payload["skills_asset"] = json!(asset);
                payload["skills"] = json!({
                    "catalog":step.skills.metadata,
                    "system_offset":prefix.skills_offset.ok_or_else(|| problem("main snapshot lacks skills offset"))?,
                    "selection_event_id":step.skills.selection_event_id,
                });
            }
        }
        if let Some(pending) = compaction {
            let plan_asset = self.asset(pending.plan_bytes.clone()).await?;
            for replacement in &pending.replacements {
                let _ = self.asset(replacement.content.clone()).await?;
            }
            if let Some(summary) = &pending.summary {
                let _ = self.asset(summary.clone()).await?;
            }
            payload["context_plan_asset"] =
                serde_json::to_value(&plan_asset).map_err(|_| problem("asset encoding"))?;
            payload["context_plan_sha256"] = json!(plan_asset.sha256);
            payload["context_plan_format_version"] = json!(pending.plan.version);
            payload["context_plan_summary"] = crate::compaction::plan_summary(&pending.plan);
            if let Some(delta) = preview_delta {
                payload["l1_preview_delta"] = delta;
            }
            if pending.manual_l1_reuse {
                payload["manual_l1_reuse"] = json!(true);
            }
            if let Some(audit) = &pending.summary_audit {
                payload["context_summary_candidate_event_id"] = audit["candidate_event_id"].clone();
                if audit["excerpted"] == true {
                    payload["context_summary_excerpted"] = json!(true);
                }
                if pending.retain_blackboard_note {
                    payload[crate::projection::RETAIN_NOTE_FIELD] = json!(true);
                }
                if audit["mode"] == "manual" {
                    payload["manual_compact"] = json!(true);
                }
                if pending.next_segment && (audit["mode"] != "manual" || pending.checkpoint_only) {
                    payload["context_summary_segmented"] = json!(true);
                }
            }
            payload["context_estimate_before_tokens"] =
                json!(pending.plan.gate.before_estimate_tokens);
        }
        if let Some(extra) = auxiliary {
            payload["auxiliary_messages_asset"] =
                serde_json::to_value(self.asset(encode(&extra)?).await?)
                    .map_err(|_| problem("asset encoding"))?;
        }
        if let Some(reminder) = reminder {
            payload["reminder"] = reminder;
        }
        if continuation_reset {
            payload["continuation_reset"] = json!(true);
        }
        if retained_tail {
            payload["context_v2_reset_prefix"] = json!(checkpoint_history);
        }
        if config.provider_v2.is_some() && flags.pre_stripped_continuation {
            payload["context_v2_strip_stale"] = json!(true);
        }
        let snapshot = if purpose == "main"
            && (self.is_standalone_compaction(session, run)
                || compaction.is_some_and(|c| c.checkpoint_only))
        {
            self.wait_control(session, run, step.id).await?;
            self.append_id_guarded(
                session,
                Uuid::new_v4(),
                crate::projection::CHECKPOINT_KIND,
                payload,
                Some(AppendGuard::SnapshotSkillSelection(
                    step.skills.latest_selection_event_id,
                )),
            )
            .await?
        } else if purpose == "main" {
            self.append_main_snapshot(session, payload, step.skills.latest_selection_event_id)
                .await?
        } else {
            self.append(session, "request.snapshot", payload).await?
        };
        let id = snapshot.event_id;
        // context.summary is asset-only and is published only after the v4 plan
        // snapshot exists, so every status=ok audit has a verifiable plan.
        if let Some(mut audit) = compaction.and_then(|pending| pending.summary_audit.clone()) {
            audit["main_snapshot_event_id"] = json!(id);
            self.append(session, "context.summary", audit).await?;
        }
        if !input_ids.is_empty() {
            self.db(move |s| s.consume_inputs(session, &input_ids, id))
                .await?;
        }
        versions.required_descriptions =
            tool_description::required_descriptions(prefix.title_version, &prefix.tools);
        // A protected continuation can still carry the old long-reference schema.
        versions.recall_refs = prefix.tools.iter().any(|tool| {
            tool["function"]["name"] == "context_event_get"
                && tool["function"]["parameters"]["properties"]
                    .get("ref")
                    .is_some()
        });
        Ok(((id, body), versions))
    }

    pub(super) async fn model(
        &self,
        session: Uuid,
        run: Uuid,
        step: &Step,
        snapshot: &(Uuid, Value),
    ) -> Result<Completion, RpcError> {
        self.model_with(
            session,
            run,
            step,
            &step.model.client,
            snapshot,
            chat::CompletionMode::Conversation,
        )
        .await
    }

    pub(super) async fn auxiliary_model(
        &self,
        session: Uuid,
        run: Uuid,
        step: &Step,
        snapshot: &(Uuid, Value),
    ) -> Result<Completion, RpcError> {
        // Auxiliary requests have no retry loop and no conversation previews.
        // The frozen body is built without reasoning, so its client must use
        // the exact same canonical generation config or the provider layer
        // rejects the frozen body as noncanonical.
        let config = crate::compaction::summary_request_config(&step.model.config);
        let client = step
            .model
            .client
            .with_generation_config(config)
            .map_err(|error| {
                problem("context summary provider configuration is invalid").with_data(
                    json!({"summary_provider_error":{"kind":error.kind(),"code":error.code()}}),
                )
            })?;
        self.model_with(
            session,
            run,
            step,
            &client,
            snapshot,
            chat::CompletionMode::StandaloneText,
        )
        .await
    }

    async fn model_with(
        &self,
        session: Uuid,
        run: Uuid,
        step: &Step,
        provider: &ChatClient,
        snapshot: &(Uuid, Value),
        mode: chat::CompletionMode,
    ) -> Result<Completion, RpcError> {
        let (purpose, attempts) = match mode {
            chat::CompletionMode::Conversation => ("main", step.settings.model_retry_limit + 1),
            chat::CompletionMode::StandaloneText => ("context_summary", 1),
        };
        // A malformed tool-call response never became a committed Completion,
        // so it may be replayed once per step. This is separate from the
        // transient retry budget but still bounded by `attempts`.
        let mut protocol_retry_used = false;
        let mut empty_replies = 0;
        for attempt in 0..attempts {
            self.wait_control(session, run, step.id).await?;
            let attempt_id = Uuid::new_v4();
            self.admit_budget(session, run, attempt_id, purpose, &step.model, &snapshot.1)
                .await?;
            {
                let mut c = self.lock();
                let o = c
                    .sessions
                    .get_mut(&session)
                    .and_then(|s| s.owner.as_mut())
                    .ok_or_else(|| problem("owner ended"))?;
                o.requests += 1;
            }
            self.append(session,"model.request.started",json!({"run_id":run,"step_id":step.id,"snapshot_event_id":snapshot.0,
                "attempt_id":attempt_id,"attempt":attempt,"generation":self.generation,"meaning":"durable_admission_may_send"})).await?;
            if !self.is_standalone_compaction(session, run) {
                self.save_run(session, run, "active", None).await?;
            }
            #[cfg(test)]
            {
                let gate = self.model_admission_gate.lock().unwrap().clone();
                if let Some(gate) = gate {
                    gate.entered.notify_one();
                    gate.release.notified().await;
                }
            }
            if let Err(error) = self.wait_control(session, run, step.id).await {
                self.settle_budget(session, attempt_id, "not_sent", None)
                    .await?;
                self.append(session,"audit.note",json!({"action":"model_not_sent","attempt_id":attempt_id,"snapshot_event_id":snapshot.0,"reason":"final_admission_refused"})).await?;
                return Err(error);
            }
            let context = (|| {
                let cancel = self.token(session, run)?;
                self.current(session, run, step.id)?;
                Ok::<_, RpcError>(cancel)
            })();
            let cancel = match context {
                Ok(cancel) => cancel,
                Err(error) => {
                    self.settle_budget(session, attempt_id, "not_sent", None)
                        .await?;
                    self.append(session, "audit.note", json!({"action":"model_not_sent","attempt_id":attempt_id,"snapshot_event_id":snapshot.0,"reason":"final_admission_refused"})).await?;
                    return Err(error);
                }
            };
            let (tx, mut rx) = tokio::sync::mpsc::channel(16);
            let preview_tx = (mode == chat::CompletionMode::Conversation).then_some(tx);
            // This callback also runs after a preset plugin's asynchronous
            // handshake. Frozen snapshots and retries never carry authority.
            let admission = || {
                self.current(session, run, step.id)
                    .map_err(|_| chat::ProviderError::admission_refused())?;
                self.check_step_access(session, step, None)?;
                if purpose == "main"
                    && let Some((failures, _)) = step.help_reminder
                {
                    let mut coordinator = self.lock();
                    let state = coordinator
                        .sessions
                        .get_mut(&session)
                        .ok_or_else(chat::ProviderError::admission_refused)?;
                    state.help_reminded_failures = state.help_reminded_failures.max(failures);
                }
                Ok(())
            };
            let completion = provider.complete_for(
                mode,
                Some(session),
                snapshot.1.clone(),
                cancel.clone(),
                preview_tx,
                Some(&admission),
            );
            tokio::pin!(completion);
            let result = loop {
                tokio::select! { biased;
                    result=&mut completion=>break result,
                    Some(preview)=rx.recv()=>self.emit("model.preview",json!({"session_id":session,"run_id":run,"step_id":step.id,"attempt_id":attempt_id,"preview":bound_model_preview(preview)})),
                }
            };
            match result {
                Ok(completion) => {
                    self.settle_budget(session, attempt_id, "completed", completion.usage.clone())
                        .await?;
                    return Ok(completion);
                }
                Err(error) => {
                    if error.code() == "model_admission_refused" {
                        self.settle_budget(session, attempt_id, "not_sent", None)
                            .await?;
                        self.append(
                            session,
                            "audit.note",
                            json!({"action":"model_not_sent","attempt_id":attempt_id,
                            "snapshot_event_id":snapshot.0,"reason":"transport_admission_refused"}),
                        )
                        .await?;
                        return Err(problem("model request authority revoked")
                            .with_data(json!({"reason":"transport_admission_refused"})));
                    }
                    // A failed stream can still carry the provider's reported
                    // usage in its partial audit. Charge that actual usage
                    // instead of silently settling the request as unknown.
                    let usage = error
                        .partial()
                        .and_then(|value| value.get("usage"))
                        .filter(|value| value.is_object())
                        .cloned();
                    self.settle_budget(session, attempt_id, "failed", usage.clone())
                        .await?;
                    // A transient failure is bounded by `model_retry_limit`; a
                    // malformed response tool call may use one additional
                    // recovery attempt because no assistant message or tool was
                    // committed. Both reuse the same frozen request.
                    let delay = retry::provider_retry_delay(
                        &error,
                        attempt,
                        attempts,
                        &mut protocol_retry_used,
                        &mut empty_replies,
                        step.settings.empty_reply_limit,
                    );
                    let partial = match error.partial() {
                        Some(value) => Some(self.asset(encode(value)?).await?),
                        None => None,
                    };
                    let mut failure = json!({"run_id":run,"step_id":step.id,"purpose":purpose,"attempt_id":attempt_id,
                        "snapshot_event_id":snapshot.0,"kind":error.kind(),"code":error.code(),"http_status":error.http_status(),
                        "usage":usage,"partial_audit_asset":partial,"retryable":delay.is_some(),
                        "attempt":attempt,"max_attempts":attempts});
                    if error.retry_policy() == chat::RetryPolicy::Empty {
                        failure["empty_replies"] = empty_replies.into();
                        failure["empty_reply_limit"] = step.settings.empty_reply_limit.into();
                    }
                    if let Some(counts) = error
                        .partial()
                        .and_then(|p| p["metadata"].get("responses_output"))
                    {
                        failure["responses_output"] = counts.clone();
                    }
                    self.append(session, "model.failed", failure).await?;
                    let Some(delay) = delay else {
                        let mut data = json!({"model_failure_attempt_id": attempt_id});
                        if purpose == "context_summary" {
                            data["summary_provider_error"] = json!({
                                "kind":error.kind(),"code":error.code(),"http_status":error.http_status()
                            });
                        }
                        if error.code() == "context_window_exceeded" {
                            data["provider_code"] = json!(error.code());
                        }
                        return Err(problem("model attempt failed").with_data(data));
                    };
                    // A retry is the same frozen body/clock, a new admission and
                    // budgeted attempt. Cancellation interrupts backoff immediately.
                    retry::wait_retry_backoff(&cancel, delay).await?;
                }
            }
        }
        Err(problem("model retry exhausted"))
    }
}

/// Keep live streaming `model.preview` frames safely below `MAX_FRAME_BYTES`
/// (1 MiB) by bounding the combined JSON-encoded size of `content` and
/// `reasoning_content` in a single zero-allocation scan.
fn bound_model_preview(mut preview: Value) -> Value {
    const MAX_PREVIEW_TOTAL_BYTES: usize = 384 * 1024;
    const MAX_PREVIEW_FIELD_BYTES: usize = 256 * 1024;
    const MARKER: &str = "\n… [live preview truncated]";
    let marker_extra = crate::team::json_string_encoded_len(MARKER).saturating_sub(2);
    if let Some(msg) = preview.get_mut("message").and_then(Value::as_object_mut) {
        let mut remaining = MAX_PREVIEW_TOTAL_BYTES;
        for field in ["content", "reasoning_content"] {
            let cap = remaining.min(MAX_PREVIEW_FIELD_BYTES);
            let action = msg.get(field).and_then(Value::as_str).map(|text| {
                let encoded_len = crate::team::json_string_encoded_len(text);
                if encoded_len <= cap {
                    (None, encoded_len)
                } else {
                    let prefix_budget = cap.saturating_sub(marker_extra);
                    let (prefix, _) =
                        crate::team::truncate_str_to_json_encoded_len(text, prefix_budget);
                    let clipped = format!("{prefix}{MARKER}");
                    let used = crate::team::json_string_encoded_len(&clipped);
                    (Some(clipped), used)
                }
            });
            if let Some((clipped, used)) = action {
                if let Some(clipped) = clipped {
                    msg.insert(field.into(), Value::String(clipped));
                }
                remaining = remaining.saturating_sub(used);
            }
        }
    }
    preview
}

#[cfg(test)]
pub(super) mod legacy_prefix_fixture {
    use super::{
        PrefixLayout, TitleVersion,
        prompts::{CommandExample, ToolExampleLayout},
    };
    use std::{
        collections::HashMap,
        sync::{LazyLock, Mutex},
    };
    use uuid::Uuid;

    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    #[derive(Clone, Copy)]
    enum Version {
        LegacyTools,
        BeforeSystemClock,
        UnalignedExamples,
        PollingJobs,
        BatchCommands(CommandExample),
        BeforeConcise,
        BeforeBatchShell,
    }

    static SESSIONS: LazyLock<Mutex<HashMap<Uuid, Version>>> = LazyLock::new(Default::default);

    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(in crate::runtime) struct Guard(Uuid);

    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    impl Guard {
        pub(in crate::runtime) fn enter(session: Uuid) -> Self {
            Self::with_version(session, Version::LegacyTools)
        }

        pub(in crate::runtime) fn before_system_clock(session: Uuid) -> Self {
            Self::with_version(session, Version::BeforeSystemClock)
        }

        pub(in crate::runtime) fn previous_examples(session: Uuid) -> Self {
            Self::with_version(session, Version::UnalignedExamples)
        }

        pub(in crate::runtime) fn before_job_notifications(session: Uuid) -> Self {
            Self::with_version(session, Version::PollingJobs)
        }

        pub(in crate::runtime) fn before_concise(session: Uuid) -> Self {
            Self::with_version(session, Version::BeforeConcise)
        }

        pub(in crate::runtime) fn before_batch_shell(session: Uuid) -> Self {
            Self::with_version(session, Version::BeforeBatchShell)
        }

        pub(in crate::runtime) fn batch_commands(session: Uuid, example: CommandExample) -> Self {
            Self::with_version(session, Version::BatchCommands(example))
        }

        fn with_version(session: Uuid, version: Version) -> Self {
            assert!(SESSIONS.lock().unwrap().insert(session, version).is_none());
            Self(session)
        }
    }

    impl Drop for Guard {
        fn drop(&mut self) {
            SESSIONS.lock().unwrap().remove(&self.0);
        }
    }

    pub(super) fn apply(session: Uuid, mut layout: PrefixLayout) -> PrefixLayout {
        if let Some(version) = SESSIONS.lock().unwrap().get(&session).copied() {
            layout = match version {
                Version::LegacyTools | Version::BeforeSystemClock => {
                    PrefixLayout::for_version(TitleVersion::Legacy)
                }
                Version::UnalignedExamples | Version::PollingJobs => {
                    PrefixLayout::for_version(TitleVersion::RequiredV1)
                }
                Version::BeforeBatchShell => return layout,
                Version::BeforeConcise => {
                    layout.tool_examples = ToolExampleLayout::OptionalActionLabel;
                    return layout;
                }
                Version::BatchCommands(example) => {
                    layout.tool_examples = ToolExampleLayout::OptionalActionLabel;
                    layout.command_example = example;
                    return layout;
                }
            };
            if matches!(version, Version::UnalignedExamples) {
                layout.tool_examples = ToolExampleLayout::Legacy;
            }
        }
        layout
    }

    pub(super) fn apply_tools(
        session: Uuid,
        mut tools: Vec<serde_json::Value>,
    ) -> Vec<serde_json::Value> {
        let version = SESSIONS.lock().unwrap().get(&session).copied();
        if matches!(
            version,
            Some(Version::BeforeBatchShell | Version::BeforeConcise | Version::BatchCommands(_))
        ) {
            for tool in &mut tools {
                if matches!(
                    tool["function"]["name"].as_str(),
                    Some("command_execute" | "job_start")
                ) {
                    let item =
                        &mut tool["function"]["parameters"]["properties"]["scripts"]["items"];
                    item["properties"]
                        .as_object_mut()
                        .unwrap()
                        .remove("command");
                    item["required"] = serde_json::json!(["executor", "args"]);
                }
            }
        }
        if matches!(version, Some(Version::BatchCommands(_))) {
            for tool in &mut tools {
                if tool["function"]["name"] == "command_execute" {
                    let params = &mut tool["function"]["parameters"];
                    params["properties"]
                        .as_object_mut()
                        .unwrap()
                        .retain(|key, _| {
                            !matches!(
                                key.as_str(),
                                "executor" | "args" | "env" | "cwd" | "command"
                            )
                        });
                    params["required"]
                        .as_array_mut()
                        .unwrap()
                        .push(serde_json::json!("scripts"));
                    tool["function"]["description"] = serde_json::json!(
                        "Run registered executors sequentially. 10-second foreground wait."
                    );
                }
            }
        }
        if matches!(version, Some(Version::BeforeSystemClock)) {
            let added_later = [
                crate::tools::SYSTEM_TIME_TOOL,
                crate::tools::GIT_DIFF_TOOL,
                super::wire_tool_name(super::auto_continue_tools::TOOL_NAME),
            ];
            let prior = |name: &serde_json::Value| {
                name.as_str()
                    .is_none_or(|name| !added_later.contains(&name))
            };
            tools.retain(|tool| prior(&tool["function"]["name"]));
            for tool in &mut tools {
                if let Some(names) = tool
                    .pointer_mut("/function/parameters/properties/names/items/enum")
                    .and_then(serde_json::Value::as_array_mut)
                {
                    names.retain(prior);
                    let count = names.len();
                    tool["function"]["parameters"]["properties"]["names"]["maxItems"] =
                        serde_json::json!(count);
                }
            }
        }
        if matches!(version, Some(Version::PollingJobs)) {
            // Exact changed definitions from parent a7a7074, not today's schema
            // with only a title-version marker changed.
            for tool in &mut tools {
                match tool["function"]["name"].as_str() {
                    Some("job_start") => {
                        tool["function"]["description"] = serde_json::json!(
                            "Start a background job using command.execute policy and execution timeout. Returns a job ID for job.read; acceptance is not command completion. Track that ID instead of starting the same work again. No PTY or stdin."
                        )
                    }
                    Some("job_read") => {
                        tool["function"]["description"] = serde_json::json!(
                            "Read this session job state and incremental logs. Wait or cancel affects only this read."
                        );
                        tool["function"]["parameters"]["properties"]
                            .as_object_mut()
                            .unwrap()
                            .remove("inspect_process");
                    }
                    _ => {}
                }
            }
        }
        tools
    }
}

/// Returns `true` when an `OpenAiResponses` model's catalog contract supports
/// explicit reasoning off (`reasoning: {"effort": "none"}`), matching
/// `catalog::resolve_entry`. Models that do not declare `"none"` (e.g. o3 or
/// reasoning-only models) keep `thinking: None` to avoid 400 errors.
pub(super) fn responses_supports_explicit_off(model: &ActiveModel) -> bool {
    model.config.profile == chat::Profile::OpenAiResponses
        && model.capabilities.thinking
        && (model
            .capabilities
            .thinking_levels
            .iter()
            .any(|level| level == "none")
            || model.capabilities.thinking_levels.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protected_wire_tools_preserve_schemas_but_not_changed_visibility() {
        let registry = vec![
            json!({"type":"function","function":{"name":"job.read","description":"current","parameters":{"type":"object","properties":{}}}}),
        ];
        let mut layout = PrefixLayout::for_version(TitleVersion::RequiredV1);
        let mut frozen = wire_definitions_with_version(registry.clone(), layout.title_version);
        frozen[0]["function"]["description"] = json!("previous release");
        layout.frozen_tools = Some(frozen.clone());
        assert_eq!(layout.wire_tools(registry.clone()), frozen);
        assert!(
            layout.wire_tools(Vec::new()).is_empty(),
            "revocation must not restore old tools"
        );
        let mut expanded = registry;
        expanded.push(json!({"type":"function","function":{"name":"new.tool","parameters":{"type":"object","properties":{}}}}));
        assert_eq!(
            layout.wire_tools(expanded.clone()),
            wire_definitions_with_version(expanded, layout.title_version),
            "new grants must reach the unchanged prefix validator"
        );
    }

    #[test]
    fn protected_search_prefix_defers_new_extract_without_masking_revocations() {
        let tool = |name| json!({"type":"function","function":{"name":name,"parameters":{"type":"object","properties":{}}}});
        let search = tool("web.search");
        let read = tool("web.read");
        let extract = tool("web.extract");
        let mut layout = PrefixLayout::for_version(TitleVersion::OptionalV2);
        let frozen = layout.wire_tools(vec![search.clone(), read.clone()]);
        layout.frozen_tools = Some(frozen.clone());
        let all = vec![search.clone(), read.clone(), extract.clone()];
        assert_eq!(layout.wire_tools(all.clone()), frozen);
        let revoked = vec![search, extract];
        assert_eq!(
            layout.wire_tools(revoked.clone()),
            wire_definitions_with_version(revoked, layout.title_version)
        );
        layout.frozen_tools = Some(wire_definitions_with_version(
            vec![read],
            layout.title_version,
        ));
        assert_eq!(
            layout.wire_tools(all.clone()),
            wire_definitions_with_version(all, layout.title_version)
        );
    }

    #[test]
    fn protected_wire_tools_defer_additive_clock_and_git_diff() {
        let name = crate::tools::SYSTEM_TIME_TOOL;
        let clock = json!({"type":"function","function":{"name":name,"parameters":{"type":"object","additionalProperties":false,"properties":{}}}});
        let diff = crate::tools::GIT_DIFF_TOOL;
        let git = json!({"type":"function","function":{"name":diff,"parameters":{"type":"object","properties":{}}}});
        let read = json!({"type":"function","function":{"name":"file.read","parameters":{"type":"object","properties":{}}}});
        let write = json!({"type":"function","function":{"name":"file.write","parameters":{"type":"object","properties":{}}}});
        let help = |names| json!({"type":"function","function":{"name":"help","parameters":{"type":"object","properties":{"names":{"items":{"enum":names}}}}}});
        for version in [
            TitleVersion::Legacy,
            TitleVersion::RequiredV1,
            TitleVersion::OptionalV2,
        ] {
            let mut layout = PrefixLayout::for_version(version);
            let current = vec![
                clock.clone(),
                read.clone(),
                git.clone(),
                help(json!([name, "file.read", diff])),
            ];
            let current_wire = layout.wire_tools(current.clone());
            assert_eq!(
                current_wire[0], clock,
                "all generations use empty arguments"
            );

            let frozen = layout.wire_tools(vec![read.clone(), help(json!(["file.read"]))]);
            layout.frozen_tools = Some(frozen.clone());
            assert_eq!(layout.wire_tools(current.clone()), frozen);
            let with_clock = vec![
                clock.clone(),
                read.clone(),
                help(json!([name, "file.read"])),
            ];
            let frozen = wire_definitions_with_version(with_clock, version);
            layout.frozen_tools = Some(frozen.clone());
            assert_eq!(layout.wire_tools(current.clone()), frozen);
            let revoked = vec![clock.clone(), help(json!([name]))];
            assert_eq!(
                layout.wire_tools(revoked.clone()),
                wire_definitions_with_version(revoked, version),
                "deferred additions cannot mask a revocation"
            );
            let mut granted = current;
            granted.push(write.clone());
            assert_eq!(
                layout.wire_tools(granted.clone()),
                wire_definitions_with_version(granted, version),
                "deferred additions cannot mask another grant"
            );
        }
    }

    #[test]
    fn context_summary_caps_its_own_output_without_mutating_the_main_model() {
        let config = ProviderConfig {
            thinking: Some(true),
            reasoning_effort: Some("max".into()),
            anthropic_thinking: Some(crate::providers::chat::AnthropicThinking::Enabled {
                budget_tokens: 1024,
            }),
            ..Default::default()
        };
        let summary = crate::compaction::summary_request_config(&config);
        assert_eq!(summary.thinking, Some(false));
        assert_eq!(summary.reasoning_effort, None);
        assert!(summary.anthropic_thinking.is_none());
        assert_eq!(summary.model, config.model);
        assert_eq!(summary.max_output_tokens, 32768);
        assert_eq!(config.max_output_tokens, 128000);
        assert_eq!(crate::compaction::summary_output_tokens(4096), 4096);
        // The live step configuration is not mutated by the auxiliary request.
        assert_eq!(config.thinking, Some(true));
        assert_eq!(config.reasoning_effort.as_deref(), Some("max"));
        assert!(matches!(
            config.anthropic_thinking,
            Some(crate::providers::chat::AnthropicThinking::Enabled {
                budget_tokens: 1024
            })
        ));
    }

    #[test]
    fn context_summary_does_not_add_a_thinking_field_when_the_profile_has_none() {
        let config = ProviderConfig::default();
        let summary = crate::compaction::summary_request_config(&config);
        assert_eq!(summary.thinking, None);
        assert_eq!(summary.reasoning_effort, None);
    }

    #[test]
    fn l2_summary_clears_responses_continuation_flags_without_clearing_replay_compat_bits() {
        let responses = ProviderConfig {
            profile: crate::providers::chat::Profile::OpenAiResponses,
            reasoning_effort: Some("medium".into()),
            responses_dynamic_tools: true,
            responses_configuration_updates: true,
            responses_unencrypted_reasoning_replay: true,
            ..Default::default()
        };
        let stripped = crate::compaction::summary_request_config(&responses);
        assert_eq!(stripped.reasoning_effort, None);
        assert!(!stripped.responses_dynamic_tools);
        assert!(!stripped.responses_configuration_updates);
        // Replay equality in projection.rs:1494 must preserve benign compat flags.
        assert!(stripped.responses_unencrypted_reasoning_replay);
        assert!(stripped.validate().is_ok());

        let anthropic = ProviderConfig {
            profile: crate::providers::chat::Profile::AnthropicMessages,
            anthropic_thinking: Some(crate::providers::chat::AnthropicThinking::Adaptive {}),
            reasoning_effort: Some("high".into()),
            anthropic_allow_empty_signature: true,
            ..Default::default()
        };
        let stripped_anthropic = crate::compaction::summary_request_config(&anthropic);
        assert!(stripped_anthropic.anthropic_thinking.is_none());
        assert_eq!(stripped_anthropic.reasoning_effort, None);
        assert!(stripped_anthropic.anthropic_allow_empty_signature);
        assert!(stripped_anthropic.validate().is_ok());
    }
}

#[cfg(test)]
mod l2_candidate_tests {
    use super::l2_candidate_prior_count;
    use crate::compaction::L2Extension;
    use uuid::Uuid;

    #[test]
    fn equal_coverage_candidate_is_a_valid_prior_base() {
        let extension = L2Extension {
            previous_candidate_id: Uuid::nil(),
            previous_covered: 481,
            covered: 482,
        };
        // This is the boundary from the long-running session: the frozen
        // candidate already covered all 482 messages selected by the initial
        // plan, but it must still be usable as prior material for the next
        // contiguous span. Requiring strictly greater coverage fails closed
        // even though the candidate is valid.
        assert_eq!(
            l2_candidate_prior_count(Some(&extension), "unused", None, 482, "initial"),
            Some(482),
        );
        // Shorter verified extension remains reusable as normal turn growth
        // expands `initial_coverage` on large-window models.
        assert_eq!(
            l2_candidate_prior_count(Some(&extension), "unused", None, 483, "initial"),
            Some(482),
        );
        let zero = L2Extension {
            covered: 0,
            ..extension
        };
        assert_eq!(
            l2_candidate_prior_count(Some(&zero), "unused", None, 483, "initial"),
            None,
        );
        let larger = L2Extension {
            covered: 483,
            ..extension
        };
        assert_eq!(
            l2_candidate_prior_count(Some(&larger), "unused", None, 482, "initial"),
            Some(483),
        );
        assert_eq!(
            l2_candidate_prior_count(None, "same", None, 482, "same"),
            Some(482),
        );
        assert_eq!(
            l2_candidate_prior_count(None, "different", None, 482, "same"),
            None
        );
        assert_eq!(
            l2_candidate_prior_count(None, "wider", Some(483), 482, "same"),
            Some(483),
        );
        // Shorter applied direct summary is reused instead of re-summarizing
        // from message 0 on every step of a large-window session.
        assert_eq!(
            l2_candidate_prior_count(None, "shorter", Some(230), 232, "same"),
            Some(230),
        );
        assert_eq!(
            l2_candidate_prior_count(None, "empty", Some(0), 232, "same"),
            None,
        );
        assert_eq!(
            l2_candidate_prior_count(None, "changed", Some(482), 482, "same"),
            None,
        );
    }

    #[test]
    fn bound_model_preview_caps_combined_escaped_size_safely_below_frame_limit() {
        // Heavily escaped quotes/backslashes expand 2x; control chars expand 6x.
        let escaped = "\x1b\"".repeat(120 * 1024);
        let preview = serde_json::json!({
            "message": {
                "role": "assistant",
                "content": escaped,
                "reasoning_content": escaped,
            }
        });
        let bounded = super::bound_model_preview(preview);
        let encoded = serde_json::to_vec(&bounded).unwrap();
        assert!(
            encoded.len() < 400 * 1024,
            "bounded preview frame too large: {} bytes",
            encoded.len()
        );
        assert!(
            bounded["message"]["content"]
                .as_str()
                .unwrap()
                .ends_with("… [live preview truncated]")
        );
    }
}
