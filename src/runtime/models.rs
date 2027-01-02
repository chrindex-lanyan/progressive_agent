//! Session configuration and explicit operator management.
use super::*;
use crate::journal::SessionAction;
use crate::permission::PermissionMode;
use crate::providers::discovery::DiscoverModelsParams;

impl RuntimeService {
    pub fn new_configured(
        store: Arc<Mutex<Storage>>,
        tools: Arc<ToolHost>,
        registry: Arc<ProviderRegistry>,
        prompts: PromptSettings,
        settings: RuntimeSettings,
        events: broadcast::Sender<Value>,
    ) -> Arc<Self> {
        Self::new_with_provider_settings(
            store,
            tools,
            registry,
            None,
            CatalogSource::Config,
            prompts,
            settings,
            events,
        )
    }

    /// Startup constructor carrying the durable settings overlay owner and the
    /// source of the initial catalog. Kept separate so the M1 constructor above
    /// keeps working for callers without a data directory.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new_with_provider_settings(
        store: Arc<Mutex<Storage>>,
        tools: Arc<ToolHost>,
        registry: Arc<ProviderRegistry>,
        provider_settings: Option<ProviderSettings>,
        source: CatalogSource,
        prompts: PromptSettings,
        settings: RuntimeSettings,
        events: broadcast::Sender<Value>,
    ) -> Arc<Self> {
        Self::new_with_provider_settings_and_backend(
            store,
            tools,
            None,
            registry,
            provider_settings,
            source,
            prompts,
            settings,
            events,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new_with_provider_settings_and_backend(
        store: Arc<Mutex<Storage>>,
        tools: Arc<ToolHost>,
        backend: Option<Arc<dyn crate::workspace_backend::WorkspaceBackend>>,
        registry: Arc<ProviderRegistry>,
        provider_settings: Option<ProviderSettings>,
        source: CatalogSource,
        prompts: PromptSettings,
        settings: RuntimeSettings,
        events: broadcast::Sender<Value>,
    ) -> Arc<Self> {
        let storage_poisoned = Self::storage_guard(&store);
        let workspace_gate = store
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .workspace_gate();
        let backend = backend.unwrap_or_else(|| {
            Arc::new(crate::workspace_backend::LocalBackend::new(tools.clone()))
        });
        Arc::new(Self {
            store_worker: OnceLock::new(),
            legacy_budget: Mutex::new(HashMap::new()),
            store,
            storage_poisoned,
            transcript_preview_cache: Arc::default(),
            state_window_cache: Mutex::default(),
            workspace_gate,
            backend,
            tools,
            instruction_user_file: RwLock::new(default_instruction_user_file()),
            skill_user_dir: RwLock::new(skills::default_user_dir()),
            history_access: OnceLock::new(),
            jobs: OnceLock::new(),
            team_member_runs: OnceLock::new(),
            team_coordinator: OnceLock::new(),
            member_model_permits: Arc::new(tokio::sync::Semaphore::new(
                MAX_CONCURRENT_MEMBER_REQUESTS,
            )),
            plugin_supervisor: OnceLock::new(),
            webui_port: AtomicU16::new(0),
            plugin_registry: OnceLock::new(),
            mcp_manager: OnceLock::new(),
            registry: RwLock::new(registry),
            catalog_source: RwLock::new(source),
            provider_settings,
            catalog_write: tokio::sync::Mutex::new(()),
            configuration: RwLock::new(Arc::new(LiveConfiguration { settings, prompts })),
            events,
            // Retained only for old constructors/tests; never used for dispatch.
            #[cfg(test)]
            provider: None,
            #[cfg(test)]
            provider_config: None,
            generation: Uuid::new_v4(),
            coord: Mutex::new(Coordinator::default()),
            ready: AtomicBool::new(false),
            recovered: AtomicBool::new(false),
            closing: AtomicBool::new(false),
            shutdown_token: CancellationToken::new(),
            poisoned: AtomicBool::new(false),
            leaders: AtomicUsize::new(0),
            changed: Notify::new(),
            #[cfg(test)]
            control_commit_gate: Mutex::new(None),
            #[cfg(test)]
            append_rejection_gate: Mutex::new(None),
            #[cfg(test)]
            model_admission_gate: Mutex::new(None),
            #[cfg(test)]
            question_answer_gate: Mutex::new(None),
            #[cfg(test)]
            input_batch_gate: Mutex::new(None),
            #[cfg(test)]
            pending_input_fence_gate: Mutex::new(None),
            #[cfg(test)]
            snapshot_gate: Mutex::new(None),
            #[cfg(all(test, target_os = "linux"))]
            notify_race_gates: Mutex::new(HashMap::new()),
            #[cfg(any(test, debug_assertions))]
            team_notify_failure: AtomicBool::new(false),
        })
    }

    /// Pure selection validation: no credentials, clients or network.
    pub fn validate_selection(&self, selection: &ModelSelection) -> Result<(), RpcError> {
        self.validate_selection_with_thinking(selection, None)
    }

    pub fn validate_selection_with_thinking(
        &self,
        selection: &ModelSelection,
        thinking_level: Option<&str>,
    ) -> Result<(), RpcError> {
        self.registry()
            .resolve_config(selection, thinking_level)
            .map(|_| ())
            .map_err(|error| {
                problem("model selection is not supported").with_data(json!({
                    "kind":error.kind(),"code":error.code()
                }))
            })
    }

    /// Enabled models in the current catalog for team child spawning
    /// (both tool-capable and text-only models, deterministically ordered).
    pub fn available_team_models(&self) -> Vec<Value> {
        let registry = self.registry();
        let catalog = registry.available_catalog();
        let mut models = Vec::new();
        for (provider_id, provider) in &catalog.providers {
            if !provider.enabled {
                continue;
            }
            for (model_id, model) in &provider.models {
                if !model.enabled {
                    continue;
                }
                models.push(json!({
                    "provider_id": provider_id,
                    "model_id": model_id,
                    "label": model.label,
                    "tools": model.tools,
                    "thinking": model.thinking,
                    "thinking_levels": model.thinking_levels,
                    "default_thinking_level": model.default_thinking_level,
                }));
            }
        }
        models
    }

    /// Enabled tool-capable models in the current catalog for team member
    /// creation and task model affinity.
    pub fn available_tool_models(&self) -> Vec<Value> {
        let registry = self.registry();
        let catalog = registry.available_catalog();
        let mut models = Vec::new();
        for (provider_id, provider) in &catalog.providers {
            if !provider.enabled {
                continue;
            }
            for (model_id, model) in &provider.models {
                if !model.enabled || !model.tools {
                    continue;
                }
                models.push(json!({
                    "provider_id": provider_id,
                    "model_id": model_id,
                    "label": model.label,
                    "thinking": model.thinking,
                    "thinking_levels": model.thinking_levels,
                    "default_thinking_level": model.default_thinking_level,
                }));
            }
        }
        models
    }

    pub fn default_selection(&self) -> Option<ModelSelection> {
        self.registry()
            .default_selection()
            .filter(|selection| self.validate_selection(selection).is_ok())
    }

    pub fn catalog_info(&self) -> Value {
        self.registry().describe()
    }

    /// An explicit management GET, never an agent turn or inference request.
    pub async fn probe_model(&self, selection: ModelSelection) -> Result<Value, RpcError> {
        if self.closing.load(Ordering::SeqCst) || self.is_poisoned() {
            return Err(RpcError::new(
                NOT_READY,
                "runtime is closing or requires recovery",
            ));
        }
        self.validate_selection(&selection)?;
        let cancel = CancellationToken::new();
        let _cancel_on_exit = cancel.clone().drop_guard();
        // Hold the snapshot for the whole probe; a concurrent catalog swap must
        // not drop the registry the future borrows.
        let registry = self.registry();
        let probe = registry.probe(&selection, cancel);
        tokio::pin!(probe);
        let deadline = tokio::time::sleep(Duration::from_secs(10));
        tokio::pin!(deadline);
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if self.closing.load(Ordering::SeqCst) || self.is_poisoned() {
                return Err(RpcError::new(
                    NOT_READY,
                    "runtime is closing or requires recovery",
                ));
            }
            tokio::select! { biased;
                _ = &mut deadline => return Err(RpcError::new(NOT_READY, "model probe timed out")),
                result = &mut probe => return result,
                _ = changed => {}
            }
        }
    }

    /// An explicit management GET, never an inference request or agent turn.
    ///
    /// Discovery is read-only: it holds one immutable registry snapshot and
    /// never writes a catalog, revision, default, credential, cache or journal
    /// record. A snapshot also keeps a concurrent settings save from changing
    /// the target half way through a paginated request.
    pub(crate) async fn discover_models(
        &self,
        params: DiscoverModelsParams,
    ) -> Result<Value, RpcError> {
        if self.closing.load(Ordering::SeqCst) || self.is_poisoned() {
            return Err(RpcError::new(
                NOT_READY,
                "runtime is closing or requires recovery",
            ));
        }
        let registry = self.registry();
        let cancel = CancellationToken::new();
        let _cancel_on_exit = cancel.clone().drop_guard();
        let report = registry.discover(params, cancel).await?;
        serde_json::to_value(report).map_err(|_| problem("provider model discovery is unavailable"))
    }

    // Test convenience: production projections load one live generation and
    // call configuration_for_metadata_with directly.
    #[cfg(test)]
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(super) fn configuration_for_metadata(&self, metadata: &SessionMetadata) -> Value {
        let live = self.live_configuration();
        self.configuration_for_metadata_with(metadata, &live)
    }

    pub(super) fn configuration_for_metadata_with(
        &self,
        metadata: &SessionMetadata,
        live: &LiveConfiguration,
    ) -> Value {
        self.configuration_from_registry(metadata, live, &self.registry())
    }

    pub(super) fn configuration_from_registry(
        &self,
        metadata: &SessionMetadata,
        live: &LiveConfiguration,
        registry: &ProviderRegistry,
    ) -> Value {
        let selection = metadata.selection.clone();
        let catalog = registry.catalog();
        let requested = metadata.thinking_level.as_deref();
        let resolved = selection
            .as_ref()
            .and_then(|s| registry.resolve_config(s, requested).ok());
        let defaults = selection.as_ref().and_then(|s| catalog.resolve(s).ok());
        let thinking_levels = selection
            .as_ref()
            .and_then(|selection| registry.selectable_thinking_levels(selection).ok())
            .unwrap_or_default();
        let thinking = selection
            .as_ref()
            .and_then(|s| catalog.thinking_description(s, &thinking_levels));
        let effective_thinking_level = resolved.as_ref().and_then(|_| {
            requested.or_else(|| {
                defaults
                    .as_ref()
                    .and_then(|m| m.capabilities.default_thinking_level.as_deref())
            })
        });
        let configured = resolved.is_some();
        let available = selection
            .as_ref()
            .is_some_and(|s| registry.resolve_with_thinking(s, requested).is_ok());
        let settings = live.settings.clone();
        let prompt = prompts::resolve_with_mode(
            &live.prompts,
            metadata.system_prompt.as_deref(),
            metadata.prompt_mode,
        );
        let settings_valid = settings.validate().is_ok() && prompt.is_ok();
        json!({"declared":configured,"configured":available,"available":available,
            "ready":available && settings_valid && metadata.lifecycle == SessionLifecycle::Active && self.available(),
            "selection":selection,"selection_required":selection.is_none(),
            "capabilities":resolved.as_ref().map(|m| &m.capabilities),
            "vision_enabled":resolved.as_ref().is_some_and(|m| m.config.vision_enabled),
            "output_reserve_tokens":resolved.as_ref().map(|m| m.config.max_output_tokens),
            "thinking":thinking,"thinking_levels":thinking_levels,"effective_thinking_level":effective_thinking_level,
            "prompt_source":prompt.as_ref().ok().map(|p|p.source),
            "prompt_bytes":prompt.as_ref().ok().map(|p|p.content.len()),
            "settings":settings,"settings_valid":settings_valid,
            "permission_mode":metadata.permission_mode,"revision":metadata.revision,
            "recovered":self.recovered.load(Ordering::SeqCst),
            "storage_poisoned":self.is_poisoned(),
            "connectivity_verified":false,
            "unavailable_reason":if self.is_poisoned() { Some("storage_poisoned") } else if available { None } else if selection.is_none() { Some("selection_required") } else { Some("model_or_credentials_unavailable") }})
    }

    /// Inspection is read-only with respect to durable metadata, including legacy sessions.
    pub async fn session_configuration(&self, session: Uuid) -> Result<Value, RpcError> {
        let metadata = self
            .db(move |store| store.session_metadata(session))
            .await?;
        let live = self.live_configuration();
        Ok(self.configuration_for_metadata_with(&metadata, &live))
    }

    pub(super) fn adopt_metadata(&self, metadata: SessionMetadata) {
        let mut coord = self.lock();
        if let Some(state) = coord.sessions.get_mut(&metadata.session_id) {
            // A delayed submit/read must never overwrite a newer operator selection.
            if state
                .metadata
                .as_ref()
                .is_none_or(|old| old.revision <= metadata.revision)
            {
                if state.metadata.as_ref().is_some_and(|old| {
                    old.permission_mode != metadata.permission_mode
                        || old.lifecycle != metadata.lifecycle
                }) {
                    state.session_grants.clear();
                    state.revoke_member_approvals(&self.changed);
                }
                state.metadata = Some(metadata);
            }
        }
    }

    /// Run only before create_run. The same Store lock rechecks and commits the
    /// initial selection, so a concurrent explicit selection always wins.
    pub(super) async fn bind_session_model(&self, session: Uuid) -> Result<ActiveModel, RpcError> {
        let registry = self.registry();
        // The migration decision and the final resolve share one immutable
        // snapshot even if an operator save lands in between.
        let resolve_registry = registry.clone();
        let metadata = self
            .db(move |store| {
                let mut metadata = store.session_metadata(session)?;
                if metadata.lifecycle != SessionLifecycle::Active {
                    return Err(problem("session is not active"));
                }
                if metadata.selection.is_none() {
                    let history = all_events(store, session)?;
                    let selection = legacy_selection(&registry, &history)?;
                    let operation = history
                        .iter()
                        .find(|e| e.kind == "session.created")
                        .map(|e| e.event_id)
                        .ok_or_else(|| problem("session creation identity missing"))?;
                    metadata = store
                        .apply_session_action(
                            session,
                            operation,
                            SessionAction::SelectModel { selection },
                        )?
                        .metadata;
                }
                Ok(metadata)
            })
            .await?;
        let selection = metadata
            .selection
            .clone()
            .ok_or_else(|| problem("session model missing"))?;
        let level = metadata.thinking_level.clone();
        self.adopt_metadata(metadata);
        // Do not swallow client construction/credential errors as successful execution.
        resolve_registry.resolve_with_thinking(&selection, level.as_deref())
    }

    pub(super) async fn freeze_session_configuration(
        self: &Arc<Self>,
        session: Uuid,
        run: Uuid,
        prompts: &PromptSettings,
    ) -> Result<(ActiveModel, ResolvedPrompt), RpcError> {
        let registry = self.registry();
        let runtime = self.clone();
        let freeze_registry = registry.clone();
        let metadata = self
            .db(move |store| {
                let metadata = store.session_metadata(session)?;
                let selection = metadata
                    .selection
                    .as_ref()
                    .ok_or_else(|| problem("session model is not bound"))?;
                // A writer either wins before this read, or must preserve the config
                // that could still produce a response. Publish before releasing Store.
                // Catalog resolution here touches neither credentials nor the network.
                let frozen = freeze_registry
                    .resolve_config(selection, metadata.thinking_level.as_deref())
                    .ok();
                let mut coord = runtime.lock();
                let owner = coord
                    .sessions
                    .get_mut(&session)
                    .and_then(|state| state.owner.as_mut())
                    .filter(|owner| owner.run == run)
                    .ok_or_else(|| problem("owner ended before model freeze"))?;
                owner.frozen_model = frozen;
                Ok(metadata)
            })
            .await?;
        let selection = metadata
            .selection
            .as_ref()
            .ok_or_else(|| problem("session model is not bound"))?;
        let model =
            registry.resolve_with_thinking(selection, metadata.thinking_level.as_deref())?;
        let prompt = prompts::resolve_with_mode(
            prompts,
            metadata.system_prompt.as_deref(),
            metadata.prompt_mode,
        )?;
        Ok((model, prompt))
    }

    /// Call under the Store lock to order live writes with the next model freeze
    /// and with publication of any response from the previously frozen model.
    pub(super) fn frozen_session_model(
        &self,
        session: Uuid,
    ) -> (
        Option<Uuid>,
        Option<crate::providers::catalog::ResolvedModel>,
    ) {
        match self
            .lock()
            .sessions
            .get(&session)
            .and_then(|state| state.owner.as_ref())
        {
            Some(owner) => (Some(owner.run), owner.frozen_model.clone()),
            None => (None, None),
        }
    }

    pub(super) async fn check_exposed_tools(
        &self,
        session: Uuid,
        run: Uuid,
        step: &Step,
        snapshot: Uuid,
        completion: &Completion,
    ) -> Result<(), RpcError> {
        if !step.model.capabilities.tools
            && completion
                .message
                .get("tool_calls")
                .and_then(Value::as_array)
                .is_some_and(|calls| !calls.is_empty())
        {
            let partial = self.asset(encode(completion)?).await?;
            self.append(
                session,
                "model.failed",
                json!({
                    "purpose":"main","run_id":run,"step_id":step.id,
                    "snapshot_event_id":snapshot,"kind":"protocol",
                    "code":"model_tool_calls_forbidden","retryable":false,
                    "usage":completion.usage,"partial_audit_asset":partial
                }),
            )
            .await?;
            return Err(problem("model returned tool calls without exposed tools"));
        }
        Ok(())
    }

    pub async fn select_model(
        self: &Arc<Self>,
        session: Uuid,
        operation: Uuid,
        selection: ModelSelection,
    ) -> Result<Value, RpcError> {
        self.configure_session(session, operation, SessionAction::SelectModel { selection })
            .await
    }

    /// Operator RPC only. Replays validate the original operation identity but
    /// return the current configuration, never a historical permission grant.
    pub async fn set_permission_mode(
        self: &Arc<Self>,
        session: Uuid,
        operation: Uuid,
        expected_revision: u64,
        mode: PermissionMode,
        confirm_dangerous: bool,
    ) -> Result<Value, RpcError> {
        let action = SessionAction::SetPermissionMode {
            mode,
            expected_revision,
            confirm_dangerous,
        };
        let replay_action = action.clone();
        let replay = self
            .db(move |store| {
                if store.session_action_status(operation)?.is_none() {
                    return Ok(None);
                }
                store.apply_session_action(session, operation, replay_action)?;
                store.session_metadata(session).map(Some)
            })
            .await?;
        let metadata = if let Some(metadata) = replay {
            metadata
        } else {
            let guard = self.begin_management(session, operation).await?;
            self.write_permission_mode(session, operation, action, guard)
                .await?
        };
        let live = self.live_configuration();
        Ok(self.configuration_for_metadata_with(&metadata, &live))
    }

    async fn write_permission_mode(
        self: &Arc<Self>,
        session: Uuid,
        operation: Uuid,
        action: SessionAction,
        guard: super::management::ManagementGuard,
    ) -> Result<SessionMetadata, RpcError> {
        let runtime = self.clone();
        self.db(move |store| {
            let change = store.session_action_status(operation).and_then(|old| {
                store
                    .apply_session_action(session, operation, action)
                    .map(|record| (old.is_some(), record))
            });
            let (result, changed) = match change {
                Ok((replayed, record)) => {
                    let metadata = if replayed {
                        store.session_metadata(session)?
                    } else {
                        record.metadata
                    };
                    // The worker owns the guard even if the RPC is cancelled.
                    // Publish durable metadata before releasing admission.
                    runtime.adopt_metadata(metadata.clone());
                    if !replayed {
                        let event =
                            store
                                .event_status(session, record.event_id)?
                                .ok_or_else(|| {
                                    problem("committed permission change lacks its audit event")
                                })?;
                        runtime.emit("session.event", json!({"session_id":session,"event":event}));
                    }
                    (Ok(metadata), !replayed)
                }
                // These business rejections precede the write. If audit settlement
                // fails after the write, Store poisons itself: do not kick then.
                Err(error)
                    if !store.is_poisoned()
                        && matches!(error.code, CONFLICT | crate::wire::NOT_FOUND | -32602) =>
                {
                    (Err(error), false)
                }
                Err(error) => return Err(error),
            };

            // Keep the Store lock across this check and guard release. An input
            // persisted earlier may have missed admission; a later submit can
            // kick itself. The ordinary admission checks still apply.
            let pending = store.pending_inputs(session).and_then(|inputs| {
                if inputs.is_empty() || result.is_ok() {
                    return Ok(!inputs.is_empty());
                }
                // The rejection can be due to a durable run not represented by
                // an in-memory owner. Leave its input queue alone as well.
                match store.require_no_active_run(session) {
                    Ok(()) => Ok(true),
                    Err(error) if error.code == CONFLICT => Ok(false),
                    Err(error) => Err(error),
                }
            });
            if pending
                .as_ref()
                .is_err_and(|error| error.code == STORAGE_ERROR)
            {
                // Let db revoke admission after unlocking Store, without
                // replacing the original business rejection with this error.
                runtime.storage_poisoned.store(true, Ordering::Release);
            }
            drop(guard);
            match pending {
                Ok(pending) => {
                    if changed {
                        runtime.emit("session.state", json!({"session_id":session}));
                    }
                    if pending {
                        runtime.kick(session);
                    }
                    result
                }
                Err(error) => result.and(Err(error)),
            }
        })
        .await
    }

    pub async fn set_thinking_level(
        self: &Arc<Self>,
        session: Uuid,
        operation: Uuid,
        expected_revision: u64,
        level: Option<String>,
    ) -> Result<Value, RpcError> {
        self.configure_session(
            session,
            operation,
            SessionAction::SetThinkingLevel {
                level,
                expected_revision: Some(expected_revision),
            },
        )
        .await
    }

    pub async fn set_prompt(
        self: &Arc<Self>,
        session: Uuid,
        operation: Uuid,
        prompt: Option<String>,
    ) -> Result<Value, RpcError> {
        self.set_prompt_with_mode(session, operation, prompt, prompts::PromptMode::Override)
            .await
    }

    pub async fn set_prompt_with_mode(
        self: &Arc<Self>,
        session: Uuid,
        operation: Uuid,
        prompt: Option<String>,
        mode: prompts::PromptMode,
    ) -> Result<Value, RpcError> {
        self.configure_session(
            session,
            operation,
            SessionAction::SetPrompt { prompt, mode },
        )
        .await
    }

    async fn configure_session(
        self: &Arc<Self>,
        session: Uuid,
        operation: Uuid,
        action: SessionAction,
    ) -> Result<Value, RpcError> {
        // Historical operation reads validate identity in Storage but do not
        // reapply old settings, revalidate a now-removed catalog entry, or kick.
        if self
            .db(move |store| store.session_action_status(operation))
            .await?
            .is_some()
        {
            let record = self
                .db(move |store| store.apply_session_action(session, operation, action))
                .await?;
            let metadata = self
                .db(move |store| store.session_metadata(session))
                .await?;
            self.adopt_metadata(metadata.clone());
            return Ok(
                json!({"session_id":session,"operation":record,"metadata":metadata,"already_recorded":true}),
            );
        }
        let live = match &action {
            SessionAction::SelectModel { .. } | SessionAction::SetThinkingLevel { .. } => true,
            SessionAction::SetPrompt { prompt, mode } => {
                prompts::resolve_with_mode(&self.live_prompts(), prompt.as_deref(), *mode)?;
                false
            }
            _ => return Err(RpcError::invalid_params("not a configuration action")),
        };
        let guard = if live {
            self.begin_live_settings(session, operation).await?
        } else {
            self.begin_management(session, operation).await?
        };
        let prompts = self.live_prompts();
        let (environment, definitions) = self.backend.prompt_parts();
        let registry = self.registry();
        let runtime = self.clone();
        let (record, running, guard) = self.db(move |store| {
            let metadata = store.session_metadata(session)?;
            if metadata.lifecycle != SessionLifecycle::Active {
                return Err(problem("session is not active; create a new session"));
            }
            let (running, frozen) = runtime.frozen_session_model(session);
            let target = match &action {
                SessionAction::SetThinkingLevel { level, expected_revision } => {
                    crate::storage::check_thinking_revision(&metadata, *expected_revision)?;
                    if store.controls(session)?.needs_review {
                        return Err(problem("unverified effects protect this history; verify effects before changing thinking"));
                    }
                    let selection = metadata.selection.as_ref().ok_or_else(|| problem("select a model before changing its thinking level"))?;
                    let target = registry.resolve_config(selection, level.as_deref()).map_err(|error|
                        problem("session thinking level is not supported").with_data(json!({"code":error.code()})))?;
                    Some(target)
                }
                SessionAction::SelectModel { selection } => {
                    if store.controls(session)?.needs_review {
                        return Err(problem("unverified effects protect this history; verify effects or create a new session"));
                    }
                    // Selecting the same model does not clear its thinking override.
                    let level = if metadata.selection.as_ref() == Some(selection) {
                        metadata.thinking_level.as_deref()
                    } else { None };
                    let target = registry.resolve_config(selection, level).map_err(|error| {
                        problem("model selection is not supported").with_data(json!({"kind":error.kind(),"code":error.code()}))
                    })?;
                    Some(target)
                }
                _ => None,
            };
            if let Some(target) = target {
                validate_frozen_model_change(frozen.as_ref(), &target)?;
                let history = all_events(store, session)?;
                let live_history = crate::projection::live_model_history(&history);
                let mut messages = Vec::new();
                let mut image_ids = Vec::new();
                let mut current_tool_tail = false;
                let prompt = prompts::resolve_with_mode(&prompts, metadata.system_prompt.as_deref(), metadata.prompt_mode)?;
                // Use the same title generation and example layout as the next
                // main request; never project the rollout's V2 schema into a
                // protected or unmarked older session during model selection.
                let layout = Self::request_prefix_layout(store, &history, &target.config)?;
                let (system, schemas) = layout.probe_prefix(
                    &prompt.content,
                    &environment,
                    definitions,
                    target.capabilities.tools,
                );
                messages.push(json!({"role":"system","content":system}));
                for event in history
                    .iter()
                    .filter(|event| live_history(event))
                {
                    let message = model_message_from(store, event)?;
                    if message["role"] != "tool" {
                        current_tool_tail = running.is_some_and(|run| {
                            event.kind == "model.response" && event.payload["run_id"] == json!(run)
                        });
                    }
                    image_ids.push(event.event_id);
                    messages.push(message);
                }
                if messages.len() > 1 {
                    if current_tool_tail {
                        complete_trailing_tool_group_for_validation(&mut messages);
                    }
                    if messages.last().is_some_and(|message| {
                        message["role"] == "assistant"
                            && message.get("tool_calls").is_none_or(Value::is_null)
                    }) {
                        messages.push(json!({"role":"user","content":"probe"}));
                    }
                    let _ = &image_ids;
                    if let Err(error) = chat::build_request(&target.config, &messages, &schemas) {
                        if crate::providers::continuation::is_resettable_error(&error) {
                            chat::build_request_with_fallback(&target.config, &messages, &schemas, true)
                            .map_err(|fallback_error| {
                                problem("existing history is unsupported by this model or thinking configuration; create a new session")
                                    .with_data(json!({"code":fallback_error.code()}))
                            })?;
                        } else {
                            return Err(
                                problem("existing history is unsupported by this model or thinking configuration; create a new session")
                                    .with_data(json!({"code":error.code()})),
                            );
                        }
                    }
                }
            }
            let record = if live {
                store.apply_live_session_settings(session, operation, action)?
            } else {
                store.apply_session_action(session, operation, action)?
            };
            Ok((record, running, guard))
        }).await?;
        self.adopt_metadata(record.metadata.clone());
        self.publish_management_event(session, record.event_id)
            .await?;
        drop(guard);
        // No controls/permits are reset. Only already-eligible pending input may wake.
        if self
            .db(move |store| store.has_pending_inputs(session))
            .await?
        {
            self.kick(session);
        }
        if running.is_some() {
            // A live save is independent of the size of the running transcript.
            self.emit("session.state", json!({"session_id":session}));
            return Ok(json!({"session_id":session,"operation":record,"metadata":record.metadata}));
        }
        let state = self.state_window(session).await?;
        self.emit("session.state", state.clone());
        Ok(
            json!({"session_id":session,"operation":record,"metadata":record.metadata,"state":state}),
        )
    }
}

/// Compare the parts of a configuration that a carrier actually binds. Anthropic
/// signs thinking blocks and binds the thinking mode, model and endpoint, but
/// its reasoning effort is a per-request `output_config` parameter; changing
/// only the effort keeps the frozen history usable on the next step.
fn validate_frozen_model_change(
    current: Option<&crate::providers::catalog::ResolvedModel>,
    target: &crate::providers::catalog::ResolvedModel,
) -> Result<(), RpcError> {
    let Some(current) = current else {
        return Ok(());
    };
    // Only vision loss still needs the in-flight request to settle so queued
    // image inputs are not stranded on a non-vision model. Model, thinking,
    // provider and tool switches fall back cleanly via continuation_reset.
    if current.capabilities.vision && !target.capabilities.vision {
        return Err(problem("the current step could add image history incompatible with a non-vision model; wait for it to finish")
            .with_data(json!({"code":"live_model_history"})));
    }
    if target.config.profile == chat::Profile::AnthropicMessages
        && target.config.anthropic_thinking.is_some()
        && !(current.config.profile == chat::Profile::AnthropicMessages
            && current.config.model == target.config.model
            && current.config.base_url == target.config.base_url
            && current.config.anthropic_thinking == target.config.anthropic_thinking
            && current.config.anthropic_allow_empty_signature
                == target.config.anthropic_allow_empty_signature)
    {
        return Err(problem("wait for the current step to finish before switching to Anthropic thinking so active tool loops keep signed thinking blocks")
            .with_data(json!({"code":"live_model_history"})));
    }
    Ok(())
}

/// The adapter checks a fully paired history. Only the active owner's final
/// tool group can legitimately be unfinished. Check that response and its
/// completed results against the target too, using empty placeholders for the
/// remaining slots only in this throwaway compatibility probe. Actual requests
/// never use these values and still require committed tool results.
fn complete_trailing_tool_group_for_validation(messages: &mut Vec<Value>) {
    let Some(end) = messages
        .iter()
        .rposition(|message| message["role"] != "tool")
    else {
        return;
    };
    let Some(calls) = messages[end]["tool_calls"].as_array() else {
        return;
    };
    let settled: HashSet<_> = messages[end + 1..]
        .iter()
        .filter_map(|result| result["tool_call_id"].as_str())
        .collect();
    let pending: Vec<_> = calls
        .iter()
        .filter_map(|call| call["id"].as_str())
        .filter(|id| !settled.contains(id))
        .map(|id| json!({"role":"tool","tool_call_id":id,"content":""}))
        .collect();
    messages.extend(pending);
}

fn legacy_selection(
    registry: &ProviderRegistry,
    history: &[JournalEvent],
) -> Result<ModelSelection, RpcError> {
    let default = registry
        .default_selection()
        .filter(|s| registry.catalog().resolve(s).is_ok());
    let previous = history
        .iter()
        .rev()
        .find(|e| e.kind == "request.snapshot" && e.payload["purpose"] != "auto_approval")
        .or_else(|| history.iter().rev().find(|e| e.kind == "request.snapshot"));
    if let Some(snapshot) = previous {
        let previous: ProviderConfig = parse(snapshot.payload["provider_config"].clone())?;
        let candidates = registry.compatible_selections(&previous);
        if let Some(selection) = default.filter(|s| candidates.contains(s)) {
            return Ok(selection);
        }
        if candidates.len() == 1 {
            return Ok(candidates[0].clone());
        }
        return Err(problem(
            "legacy model identity is ambiguous or unavailable; select a model explicitly",
        ));
    }
    let live_history = crate::projection::live_model_history(history);
    if history
        .iter()
        // An operator can switch team mode before the first input. Its harness
        // notice does not establish prior model history or pin an identity.
        .any(|event| event.kind != crate::team::MODE_EVENT && live_history(event))
    {
        return Err(problem(
            "legacy history has no model identity; select a model explicitly",
        ));
    }
    default.ok_or_else(|| RpcError::new(NOT_READY, "provider is not configured; execution refused"))
}

#[cfg(all(test, target_os = "linux"))]
#[path = "../../tests/unit/runtime/models.rs"]
mod tests;
