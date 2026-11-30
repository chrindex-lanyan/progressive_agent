use super::*;
use crate::providers::catalog::ProviderCatalog;
use crate::providers::chat::Profile;
use crate::tools::ToolSettings;

#[path = "session_permission.rs"]
mod session_permission;

fn selection(model: &str) -> ModelSelection {
    ModelSelection {
        provider_id: "legacy".into(),
        model_id: model.into(),
    }
}

// No server, inference request, real credentials or ENV changes in these tests.
async fn fixture(prompts: PromptSettings) -> (tempfile::TempDir, Arc<RuntimeService>, Uuid) {
    fixture_with_profile(prompts, Profile::OpenAi).await
}

async fn fixture_with_profile(
    prompts: PromptSettings,
    profile: Profile,
) -> (tempfile::TempDir, Arc<RuntimeService>, Uuid) {
    let (temp, store, tools, session) = tokio::task::spawn_blocking(|| {
        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let mut store = Storage::open(&temp.path().join("data"), &workspace).unwrap();
        let session = store
            .create_session(Uuid::new_v4(), "models test")
            .unwrap()
            .id;
        let tools = ToolHost::new(&workspace, ToolSettings::default()).unwrap();
        (temp, Arc::new(Mutex::new(store)), Arc::new(tools), session)
    })
    .await
    .unwrap();
    let config = ProviderConfig {
        profile,
        base_url: "http://127.0.0.1:9".into(),
        model: "models-test".into(),
        max_output_tokens: 128,
        api_key_env: "RUNTIME_MODELS_TEST_UNUSED_KEY".into(),
        ..ProviderConfig::default()
    };
    let client = Arc::new(ChatClient::new(config.clone(), "fake-unit-test-only".into()).unwrap());
    let registry = Arc::new(ProviderRegistry::from_legacy(Some(config), Some(client)));
    let (events, _) = broadcast::channel(64);
    let runtime = RuntimeService::new_configured(
        store,
        tools,
        registry,
        prompts,
        RuntimeSettings::default(),
        events,
    );
    runtime.recover().await.unwrap();
    (temp, runtime, session)
}

async fn metadata(runtime: &RuntimeService, session: Uuid) -> SessionMetadata {
    runtime
        .db(move |store| store.session_metadata(session))
        .await
        .unwrap()
}

async fn owned_step(runtime: &Arc<RuntimeService>, session: Uuid) -> (Uuid, Step) {
    runtime.hydrate(session).await.unwrap();
    runtime.bind_session_model(session).await.unwrap();
    let run = Uuid::new_v4();
    runtime.ready.store(true, Ordering::SeqCst);
    runtime.lock().sessions.get_mut(&session).unwrap().owner = Some(Owner {
        _workspace: runtime.workspace_gate.execute().unwrap(),
        run,
        generation: runtime.generation,
        step: None,
        frozen_model: None,
        settings: runtime.live_settings(),
        cancel: CancellationToken::new(),
        steps: 0,
        requests: 0,
        tools: 0,
        active_since: Instant::now(),
        active_elapsed: Duration::ZERO,
        paused: false,
        permits: HashMap::new(),
        waiting: None,
        question_waiting: None,
        automatic_wake: false,
        human_goal_authority: false,
        goal_round: None,
        goal_admitted: false,
        goal_touched: false,
        wake: None,
        attempted_inputs: HashSet::new(),
    });
    let step = runtime.begin_step(session, run).await.unwrap();
    (run, step)
}

fn release(runtime: &RuntimeService, session: Uuid) {
    runtime.ready.store(false, Ordering::SeqCst);
    runtime.lock().sessions.get_mut(&session).unwrap().owner = None;
}

#[tokio::test]
async fn session_thinking_is_persisted_isolated_and_frozen_without_catalog_write() {
    let (temp, runtime, session) =
        fixture_with_profile(PromptSettings::default(), Profile::DeepSeek).await;
    let selection = selection("default");
    runtime
        .select_model(session, Uuid::new_v4(), selection.clone())
        .await
        .unwrap();
    let revision = metadata(&runtime, session).await.revision;
    runtime
        .append(
            session,
            "model.response",
            json!({"purpose":"main","call_slots":[],
        "message":{"role":"assistant","content":"ordinary first reply","reasoning_content":"ordinary first thought"}}),
        )
        .await
        .unwrap();
    let invalid = runtime
        .set_thinking_level(session, Uuid::new_v4(), revision, Some("unknown".into()))
        .await
        .unwrap_err();
    assert_eq!(
        invalid.data.unwrap()["code"],
        "unknown_session_thinking_level"
    );
    let op = Uuid::new_v4();
    let result = runtime
        .set_thinking_level(session, op, revision, Some("high".into()))
        .await
        .unwrap();
    assert_eq!(result["metadata"]["thinking_level"], "high");
    let configuration = &result["state"]["configuration"];
    assert_eq!(configuration["thinking"]["profile"], "deep_seek");
    assert_eq!(configuration["thinking"]["mode"], "deepseek");
    assert_eq!(
        configuration["thinking"]["selectable_levels"],
        configuration["thinking_levels"]
    );

    assert_eq!(
        result["state"]["configuration"]["effective_thinking_level"],
        "high"
    );
    assert!(
        result["state"]["configuration"]["thinking_levels"]
            .as_array()
            .unwrap()
            .contains(&json!("high"))
    );
    assert_eq!(
        runtime
            .set_thinking_level(session, op, revision, Some("high".into()))
            .await
            .unwrap()["already_recorded"],
        true
    );
    let (_, step) = owned_step(&runtime, session).await;
    assert_eq!(step.model.config.reasoning_effort.as_deref(), Some("high"));
    release(&runtime, session);
    assert_eq!(
        runtime
            .registry()
            .catalog()
            .resolve(&selection)
            .unwrap()
            .config
            .reasoning_effort,
        None
    );
    let other = runtime
        .db(move |store| Ok(store.create_session(Uuid::new_v4(), "other").unwrap().id))
        .await
        .unwrap();
    assert!(metadata(&runtime, other).await.thinking_level.is_none());

    let registry = runtime.registry();
    drop(runtime);
    let workspace = temp.path().join("workspace");
    let storage = Storage::open(&temp.path().join("data"), &workspace).unwrap();
    assert_eq!(
        storage
            .session_metadata(session)
            .unwrap()
            .thinking_level
            .as_deref(),
        Some("high")
    );
    let (events, _) = broadcast::channel(64);
    let runtime = RuntimeService::new_configured(
        Arc::new(Mutex::new(storage)),
        Arc::new(ToolHost::new(&workspace, ToolSettings::default()).unwrap()),
        registry,
        PromptSettings::default(),
        RuntimeSettings::default(),
        events,
    );
    runtime.recover().await.unwrap();
    assert!(
        runtime
            .set_thinking_level(session, Uuid::new_v4(), revision + 1, None)
            .await
            .unwrap()["metadata"]
            .get("thinking_level")
            .is_none()
    );
    let (_, step) = owned_step(&runtime, session).await;
    assert_eq!(step.model.config.reasoning_effort, None);
    release(&runtime, session);
}

#[tokio::test]
async fn live_session_thinking_preserves_current_step_and_applies_to_next_step() {
    let (_temp, runtime, session) =
        fixture_with_profile(PromptSettings::default(), Profile::DeepSeek).await;
    let (run, first) = owned_step(&runtime, session).await;
    runtime
        .db(move |store| store.create_run(session, run))
        .await
        .unwrap();
    let before = metadata(&runtime, session).await;
    let operation = Uuid::new_v4();
    assert_eq!(first.model.config.reasoning_effort, None);

    let saved = runtime
        .set_thinking_level(session, operation, before.revision, Some("high".into()))
        .await
        .unwrap();
    assert_eq!(saved["metadata"]["thinking_level"], "high");
    let replayed = runtime
        .set_thinking_level(session, operation, before.revision, Some("high".into()))
        .await
        .unwrap();
    assert_eq!(replayed["already_recorded"], true);
    assert_eq!(
        metadata(&runtime, session).await.revision,
        before.revision + 1
    );
    assert_eq!(first.model.config.reasoning_effort, None);
    runtime.current(session, run, first.id).unwrap();

    {
        let mut coordinator = runtime.lock();
        let owner = coordinator
            .sessions
            .get_mut(&session)
            .unwrap()
            .owner
            .as_mut()
            .unwrap();
        assert_eq!(owner.step.take(), Some(first.id));
    }
    let next = runtime.begin_step(session, run).await.unwrap();
    assert_ne!(first.id, next.id);
    assert_eq!(next.model.config.reasoning_effort.as_deref(), Some("high"));
    runtime.current(session, run, next.id).unwrap();
    runtime
        .db(move |store| store.update_run(run, "completed", 2, 0, None))
        .await
        .unwrap();
    release(&runtime, session);
}

#[tokio::test]
async fn session_thinking_rejects_stale_revision_when_model_changes() {
    let (_temp, original, session) =
        fixture_with_profile(PromptSettings::default(), Profile::DeepSeek).await;
    let mut catalog = original.registry().catalog().clone();
    let provider = catalog.providers.get_mut("legacy").unwrap();
    provider
        .models
        .insert("other".into(), provider.models["default"].clone());
    let runtime = RuntimeService::new_configured(
        original.store.clone(),
        original.tools.clone(),
        Arc::new(ProviderRegistry::new(catalog).unwrap()),
        PromptSettings::default(),
        RuntimeSettings::default(),
        original.events.clone(),
    );
    runtime.recover().await.unwrap();
    runtime
        .select_model(session, Uuid::new_v4(), selection("default"))
        .await
        .unwrap();
    let first = metadata(&runtime, session).await;
    runtime
        .select_model(session, Uuid::new_v4(), selection("other"))
        .await
        .unwrap();
    let before = metadata(&runtime, session).await;
    let op = Uuid::new_v4();
    let error = runtime
        .set_thinking_level(session, op, first.revision, Some("high".into()))
        .await
        .unwrap_err();
    assert_eq!(error.code, CONFLICT);
    assert_eq!(
        error.data.unwrap()["code"],
        "session_settings_revision_conflict"
    );
    assert_eq!(metadata(&runtime, session).await, before);
    assert!(
        runtime
            .db(move |store| store.session_action_status(op))
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn configured_metadata_and_management_cannot_clear_shared_poison() {
    let (_temp, runtime, session) = fixture(PromptSettings::default()).await;
    // Explicit metadata is not authorization, even when the model remains usable.
    let selected = selection("default");
    runtime
        .select_model(session, Uuid::new_v4(), selected.clone())
        .await
        .unwrap();
    let metadata = metadata(&runtime, session).await;
    runtime.ready.store(true, Ordering::SeqCst);
    assert_eq!(runtime.configuration_for_metadata(&metadata)["ready"], true);
    let guard = runtime.store.lock().unwrap().poison_flag();
    assert!(Arc::ptr_eq(&guard, &runtime.storage_poisoned));
    guard.store(true, Ordering::Release); // A non-Runtime Store writer failed.
    assert!(!runtime.poisoned.load(Ordering::Acquire));
    for status in [
        runtime.configuration_status(),
        runtime.configuration_for_metadata(&metadata),
    ] {
        assert_eq!(status["declared"], true);
        assert_eq!(status["configured"], true);
        assert_eq!(status["storage_poisoned"], true);
        assert_eq!(status["ready"], false);
        assert_eq!(status["unavailable_reason"], "storage_poisoned");
    }
    assert!(
        runtime
            .begin_management(session, Uuid::new_v4())
            .await
            .is_err()
    );
    assert!(
        runtime
            .submit(session, Uuid::new_v4(), "must not queue".into())
            .await
            .is_err()
    );
    assert!(runtime.probe_model(selected.clone()).await.is_err());
    assert!(!runtime.poisoned.load(Ordering::Acquire));
    assert!(
        runtime
            .select_model(session, Uuid::new_v4(), selected)
            .await
            .is_err()
    );
    assert!(
        runtime
            .set_prompt(session, Uuid::new_v4(), Some("cannot heal storage".into()))
            .await
            .is_err()
    );
    assert!(runtime.session_configuration(session).await.is_err());
    assert!(runtime.state(session).await.is_err());
    runtime.activate();
    assert!(!runtime.available());
    assert!(guard.load(Ordering::Acquire));
    assert!(runtime.lock().sessions[&session].owner.is_none());
    assert!(runtime.lock().sessions[&session].management.is_none());
    assert_eq!(
        runtime.configuration_for_metadata(&metadata)["storage_poisoned"],
        true
    );
}

#[tokio::test]
async fn inspection_does_not_bind_and_first_binding_is_stable() {
    let (_temp, runtime, session) = fixture(PromptSettings::default()).await;
    let before = metadata(&runtime, session).await;
    assert!(before.selection.is_none());
    assert_eq!(
        runtime.state(session).await.unwrap()["configuration"]["selection_required"],
        true
    );
    assert_eq!(metadata(&runtime, session).await, before);
    let first = runtime.bind_session_model(session).await.unwrap();
    let declared = runtime
        .registry()
        .catalog()
        .resolve(&selection("default"))
        .unwrap();
    assert_eq!(
        encode(&first.config).unwrap(),
        encode(&declared.config).unwrap()
    );
    let bound = metadata(&runtime, session).await;
    assert_eq!(bound.selection, Some(selection("default")));
    let second = runtime.bind_session_model(session).await.unwrap();
    assert!(Arc::ptr_eq(&first.client, &second.client));
    assert_eq!(metadata(&runtime, session).await, bound);
    let config = runtime.session_configuration(session).await.unwrap();
    assert_eq!(config["available"], true);
    assert_eq!(config["connectivity_verified"], false);
    assert!(!config.to_string().contains("fake-unit-test-only"));
    assert!(!config.to_string().contains("127.0.0.1"));
}

#[tokio::test]
async fn legacy_missing_client_refuses_with_zero_input_run_or_request() {
    let (_temp, original, session) = fixture(PromptSettings::default()).await;
    let config = original
        .registry()
        .catalog()
        .resolve(&selection("default"))
        .unwrap()
        .config;
    let runtime = RuntimeService::new(
        original.store.clone(),
        original.tools.clone(),
        None,
        Some(config),
        RuntimeSettings::default(),
        original.events.clone(),
    );
    runtime.recover().await.unwrap();
    let error = runtime
        .submit(session, Uuid::new_v4(), "must not enqueue".into())
        .await
        .unwrap_err();
    assert_eq!(error.code, NOT_READY);
    let state = runtime.state(session).await.unwrap();
    assert_eq!(state["inputs"], json!([]));
    assert_eq!(state["runs"], json!([]));
    assert_eq!(state["configuration"]["available"], false);
    assert!(
        runtime
            .history(session)
            .await
            .unwrap()
            .iter()
            .all(|e| !matches!(
                e.kind.as_str(),
                "user.message" | "run.started" | "request.snapshot" | "model.request.started"
            ))
    );
}

#[tokio::test]
async fn legacy_migration_requires_exact_identity_or_explicit_choice() {
    let (_temp, runtime, session) = fixture(PromptSettings::default()).await;
    let config = runtime
        .registry()
        .catalog()
        .resolve(&selection("default"))
        .unwrap()
        .config;
    let mut snapshot = runtime.history(session).await.unwrap().remove(0);
    snapshot.kind = "request.snapshot".into();
    snapshot.payload = json!({"purpose":"main","provider_config":config});
    assert_eq!(
        legacy_selection(&runtime.registry(), &[snapshot.clone()]).unwrap(),
        selection("default")
    );
    let mut catalog = runtime.registry().catalog().clone();
    let other = catalog.providers["legacy"].models["default"].clone();
    catalog
        .providers
        .get_mut("legacy")
        .unwrap()
        .models
        .insert("other".into(), other);
    catalog.default = None;
    let ambiguous = ProviderRegistry::new(catalog.clone()).unwrap();
    assert_eq!(
        legacy_selection(&ambiguous, &[snapshot.clone()])
            .unwrap_err()
            .code,
        CONFLICT
    );
    catalog.default = Some(selection("other"));
    let preferred = ProviderRegistry::new(catalog.clone()).unwrap();
    assert_eq!(
        legacy_selection(&preferred, &[snapshot.clone()]).unwrap(),
        selection("other")
    );
    catalog
        .providers
        .get_mut("legacy")
        .unwrap()
        .models
        .get_mut("other")
        .unwrap()
        .wire_model = "different-wire-model".into();
    let unique = ProviderRegistry::new(catalog).unwrap();
    assert_eq!(
        legacy_selection(&unique, &[snapshot.clone()]).unwrap(),
        selection("default")
    );
    snapshot.payload["provider_config"]["base_url"] = json!("http://127.0.0.1:10");
    assert_eq!(
        legacy_selection(&unique, &[snapshot.clone()])
            .unwrap_err()
            .code,
        CONFLICT
    );
    snapshot.payload["purpose"] = json!("auto_approval");
    assert_eq!(
        legacy_selection(&unique, &[snapshot]).unwrap_err().code,
        CONFLICT
    );
    assert_eq!(
        legacy_selection(
            &ProviderRegistry::new(ProviderCatalog::default()).unwrap(),
            &[]
        )
        .unwrap_err()
        .code,
        NOT_READY
    );
}

#[tokio::test]
async fn all_constructors_require_selection_for_unidentified_history() {
    let (_temp, configured, session) = fixture(PromptSettings::default()).await;
    configured
        .append(
            session,
            "model.response",
            json!({"purpose":"main","call_slots":[],
        "message":{"role":"assistant","content":"pre-snapshot legacy answer"}}),
        )
        .await
        .unwrap();
    assert_eq!(
        configured
            .bind_session_model(session)
            .await
            .unwrap_err()
            .code,
        CONFLICT
    );
    let active = configured
        .registry()
        .resolve(&selection("default"))
        .unwrap();
    let legacy = RuntimeService::new(
        configured.store.clone(),
        configured.tools.clone(),
        Some(active.client),
        Some(active.config),
        RuntimeSettings::default(),
        configured.events.clone(),
    );
    legacy.recover().await.unwrap();
    assert_eq!(
        legacy.bind_session_model(session).await.unwrap_err().code,
        CONFLICT
    );
    assert_eq!(metadata(&legacy, session).await.selection, None);
    legacy
        .select_model(session, Uuid::new_v4(), selection("default"))
        .await
        .unwrap();
    assert_eq!(
        legacy.bind_session_model(session).await.unwrap().selection,
        selection("default")
    );
    assert_eq!(
        metadata(&legacy, session).await.selection,
        Some(selection("default"))
    );
}

#[tokio::test]
async fn old_model_operation_never_overwrites_a_later_selection_or_coord_revision() {
    let (_temp, original, session) = fixture(PromptSettings::default()).await;
    original.bind_session_model(session).await.unwrap();
    let mut catalog = original.registry().catalog().clone();
    let mut other = catalog.providers["legacy"].models["default"].clone();
    other.wire_model = "other-wire".into();
    catalog
        .providers
        .get_mut("legacy")
        .unwrap()
        .models
        .insert("other".into(), other);
    let runtime = RuntimeService::new_configured(
        original.store.clone(),
        original.tools.clone(),
        Arc::new(ProviderRegistry::new(catalog).unwrap()),
        PromptSettings::default(),
        RuntimeSettings::default(),
        original.events.clone(),
    );
    runtime.recover().await.unwrap();
    let old = Uuid::new_v4();
    runtime
        .select_model(session, old, selection("default"))
        .await
        .unwrap();
    let earlier = metadata(&runtime, session).await;
    runtime
        .select_model(session, Uuid::new_v4(), selection("other"))
        .await
        .unwrap();
    let current = metadata(&runtime, session).await;
    let replayed = runtime
        .select_model(session, old, selection("default"))
        .await
        .unwrap();
    assert_eq!(replayed["already_recorded"], true);
    assert_eq!(metadata(&runtime, session).await, current);
    runtime.adopt_metadata(earlier);
    assert_eq!(
        runtime.lock().sessions[&session].metadata.as_ref().unwrap(),
        &current
    );
    // Failure to build this selected client is not success or fallback.
    let resolved = runtime.bind_session_model(session).await;
    if let Ok(active) = resolved {
        assert_eq!(active.selection, selection("other"));
    }
    assert_eq!(
        metadata(&runtime, session).await.selection,
        Some(selection("other"))
    );
}

#[tokio::test]
async fn every_override_keeps_raw_bytes_and_independent_first_request_guidance() {
    for (global, workspace, session_prompt, expected, source) in [
        (Some(" global\r\n"), None, None, " global\r\n", "global"),
        (
            Some("ignored"),
            Some(" workspace\n"),
            None,
            " workspace\n",
            "workspace",
        ),
        (
            Some("ignored"),
            Some("ignored too"),
            Some(" session\t"),
            " session\t",
            "session",
        ),
        (Some("ignored"), Some(""), None, "", "workspace"),
        (None, None, Some(""), "", "session"),
    ] {
        let (_temp, runtime, session) = fixture(PromptSettings {
            global: global.map(str::to_owned),
            workspace: workspace.map(str::to_owned),
        })
        .await;
        if let Some(raw) = session_prompt {
            runtime
                .set_prompt(session, Uuid::new_v4(), Some(raw.to_owned()))
                .await
                .unwrap();
        }
        let (run, step) = owned_step(&runtime, session).await;
        let (id, body) = runtime
            .snapshot(session, run, &step, "main", Vec::new(), None)
            .await
            .unwrap();
        let snapshot = runtime
            .db(move |store| store.event_status(session, id))
            .await
            .unwrap()
            .unwrap();
        let reference: AssetRef = parse(snapshot.payload["prompt_asset"].clone()).unwrap();
        let raw = runtime
            .db(move |store| store.read_asset(&reference))
            .await
            .unwrap();
        assert_eq!(raw, expected.as_bytes());
        assert_eq!(snapshot.payload["prompt_source"], source);
        let content = body["messages"][0]["content"].as_str().unwrap();
        assert!(content.starts_with(expected));
        for required in ["Workspace/environment", "First-call example", "Help usage"] {
            assert!(content.contains(required));
        }
        assert!(!content.contains("Frozen step clock"));
        assert_eq!(snapshot.payload["system_context_version"], 2);
        assert_eq!(snapshot.payload["step_clock"], step.clock);
        // Main tool-capable requests also expose the two read-only recall tools
        // when compaction is enabled by default.
        let tools = body["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 25);
        let names: Vec<_> = tools
            .iter()
            .filter_map(|tool| tool["function"]["name"].as_str())
            .collect();
        assert!(names.contains(&"job_start"));
        assert!(names.contains(&"job_read"));
        assert!(names.contains(&"document_capabilities"));
        assert!(names.contains(&"document_inspect"));
        assert!(names.contains(&"document_write"));
        assert!(names.contains(&"task_plan_get"));
        assert!(names.contains(&"task_plan_set"));
        assert!(names.contains(&"user_question"));
        assert!(names.contains(&"web_read"));
        assert!(names.contains(&"context_search"));
        assert!(names.contains(&"context_event_get"));
        assert!(names.contains(&"get_system_time"));
        assert_eq!(runtime.replay(session).await.unwrap()["replayable"], true);
        release(&runtime, session);
    }
}

async fn commit_clock_test_response(
    runtime: &RuntimeService,
    session: Uuid,
    run: Uuid,
    step: &Step,
    snapshot: Uuid,
) {
    let mut payload = json!({"run_id":run,"step_id":step.id,"purpose":"main",
        "snapshot_event_id":snapshot,"call_slots":[],"metadata":{},"finish_reason":"stop"});
    runtime
        .attach_message(&mut payload, json!({"role":"assistant","content":"done"}))
        .await
        .unwrap();
    runtime
        .append(session, "model.response", payload)
        .await
        .unwrap();
}

#[tokio::test]
async fn independent_default_time_reminders_coexist_and_preserve_the_stateless_prefix() {
    let (_temp, runtime, session) = fixture(PromptSettings::default()).await;
    let (run, mut step) = owned_step(&runtime, session).await;
    step.clock["utc"] = json!("2030-01-01T00:00:00Z");
    runtime
        .freeze_main_boundary_context(session, run, &mut step, now())
        .await
        .unwrap();
    let (_, first) = runtime
        .snapshot(session, run, &step, "main", Vec::new(), None)
        .await
        .unwrap();
    let mut step = runtime.begin_step(session, run).await.unwrap();
    step.clock = json!({"utc":"2030-01-01T00:30:00Z","elapsed_since_previous_step_ms":1800000});
    runtime
        .freeze_main_boundary_context(session, run, &mut step, now())
        .await
        .unwrap();
    let (second_id, second) = runtime
        .snapshot(session, run, &step, "main", Vec::new(), None)
        .await
        .unwrap();
    commit_clock_test_response(&runtime, session, run, &step, second_id).await;
    let mut next = runtime.begin_step(session, run).await.unwrap();
    next.clock["utc"] = json!("2030-01-01T00:59:59.999Z");
    runtime
        .freeze_main_boundary_context(session, run, &mut next, now())
        .await
        .unwrap();
    let (_, third) = runtime
        .snapshot(session, run, &next, "main", Vec::new(), None)
        .await
        .unwrap();
    let prefix = first["messages"].as_array().unwrap();
    let appended = second["messages"].as_array().unwrap();
    assert_eq!(&appended[..prefix.len()], prefix.as_slice());
    assert_eq!(appended.len(), prefix.len() + 2);
    assert!(
        appended[prefix.len()]["content"]
            .as_str()
            .unwrap()
            .contains("1800 seconds elapsed")
    );
    assert_eq!(
        appended.last().unwrap(),
        &crate::context::clock_notice_message("2030-01-01T00:30:00Z").unwrap()
    );
    let third_messages = third["messages"].as_array().unwrap();
    assert_eq!(&third_messages[..appended.len()], appended.as_slice());
    assert_eq!(third_messages.len(), appended.len() + 1);
    assert_eq!(first["tools"], second["tools"]);
    assert_eq!(runtime.replay(session).await.unwrap()["replayable"], true);
    let frozen = runtime
        .db(move |store| store.event_status(session, second_id))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(frozen.payload["step_clock"], step.clock);

    // Old v2 snapshots still reconstruct the clock exactly as it was sent.
    let legacy = runtime
        .db(move |store| {
            let mut frozen = frozen;
            frozen.payload["system_context_version"] = json!(1);
            let history = all_events(store, session)?;
            project_snapshot(&|reference| store.read_asset(reference), &frozen, &history)
        })
        .await
        .unwrap();
    let original = second["messages"][0]["content"].as_str().unwrap();
    assert_eq!(legacy["messages"][0], system_message(original, &step.clock));
    release(&runtime, session);
}

#[tokio::test]
async fn workbench_switches_freeze_per_step_and_gate_independent_due_notices() {
    let (_temp, runtime, session) = fixture(PromptSettings::default()).await;
    let policy = Arc::new(Mutex::new(ReminderSettings {
        clock_notice_enabled: false,
        clock_notice_interval_minutes: 10,
        progress_reminder_minutes: 10,
        ..Default::default()
    }));
    let shared = policy.clone();
    runtime
        .install_workbench_settings(Arc::new(move || {
            Some(WorkbenchStepSettings {
                ai_approval: false,
                reminders: Some(*shared.lock().unwrap()),
            })
        }))
        .unwrap();
    let (run, mut baseline) = owned_step(&runtime, session).await;
    baseline.clock["utc"] = json!("2030-01-01T00:00:00Z");
    runtime
        .freeze_main_boundary_context(session, run, &mut baseline, now())
        .await
        .unwrap();
    let (first, _) = runtime
        .snapshot(session, run, &baseline, "main", Vec::new(), None)
        .await
        .unwrap();
    commit_clock_test_response(&runtime, session, run, &baseline, first).await;

    let mut old = runtime.begin_step(session, run).await.unwrap();
    old.clock["utc"] = json!("2030-01-01T00:10:00Z");
    {
        let mut saved = policy.lock().unwrap();
        saved.clock_notice_enabled = true;
        saved.progress_reminder_enabled = false;
    }
    runtime
        .freeze_main_boundary_context(session, run, &mut old, now())
        .await
        .unwrap();
    let (second, progress_only) = runtime
        .snapshot(session, run, &old, "main", Vec::new(), None)
        .await
        .unwrap();
    assert!(progress_only.to_string().contains("600 seconds elapsed"));
    let old_clock = crate::context::clock_notice_message("2030-01-01T00:10:00Z").unwrap();
    assert!(
        !progress_only["messages"]
            .as_array()
            .unwrap()
            .contains(&old_clock)
    );
    commit_clock_test_response(&runtime, session, run, &old, second).await;

    let mut new = runtime.begin_step(session, run).await.unwrap();
    new.clock["utc"] = json!("2030-01-01T00:20:00Z");
    runtime
        .freeze_main_boundary_context(session, run, &mut new, now())
        .await
        .unwrap();
    let (third, clock_only) = runtime
        .snapshot(session, run, &new, "main", Vec::new(), None)
        .await
        .unwrap();
    assert_eq!(
        clock_only
            .to_string()
            .matches("Periodic progress report.")
            .count(),
        1,
        "the old report is replayed and a newly due report is suppressed"
    );
    assert_eq!(
        clock_only["messages"].as_array().unwrap().last(),
        Some(&crate::context::clock_notice_message("2030-01-01T00:20:00Z").unwrap())
    );
    assert_eq!(
        progress_only["tools"], clock_only["tools"],
        "switches affect notices, not tools"
    );
    commit_clock_test_response(&runtime, session, run, &new, third).await;
    assert_eq!(runtime.replay(session).await.unwrap()["replayable"], true);
    release(&runtime, session);
}

#[tokio::test]
async fn undelivered_periodic_notices_do_not_reset_cadence_after_reopening_storage() {
    let (temp, runtime, session) = fixture(PromptSettings::default()).await;
    let (run, mut baseline) = owned_step(&runtime, session).await;
    baseline.clock["utc"] = json!("2030-01-01T00:00:00Z");
    let (first, _) = runtime
        .snapshot(session, run, &baseline, "main", Vec::new(), None)
        .await
        .unwrap();
    commit_clock_test_response(&runtime, session, run, &baseline, first).await;

    let mut failed = runtime.begin_step(session, run).await.unwrap();
    failed.clock["utc"] = json!("2030-01-01T00:10:00Z");
    failed.settings.clock_notice_interval_minutes = 10;
    failed.settings.progress_reminder_minutes = 10;
    runtime
        .freeze_main_boundary_context(session, run, &mut failed, now())
        .await
        .unwrap();
    let failed_snapshot = runtime
        .snapshot(session, run, &failed, "main", Vec::new(), None)
        .await
        .unwrap();
    failed.settings.max_requests = 1;
    runtime
        .lock()
        .sessions
        .get_mut(&session)
        .unwrap()
        .owner
        .as_mut()
        .unwrap()
        .requests = 1;
    let refusal = runtime
        .model(session, run, &failed, &failed_snapshot)
        .await
        .err()
        .expect("request budget rejects before sending");
    assert_eq!(refusal.data.unwrap()["reason"], "turn_request_limit");
    assert_eq!(runtime.replay(session).await.unwrap()["replayable"], true);

    // The test owns the boundary rather than running the real turn loop: clear
    // the independent budget latch before testing a newly admitted owner.
    release(&runtime, session);
    let tools = runtime.tools.clone();
    let registry = runtime.registry.read().unwrap().clone();
    drop(runtime);
    let data = temp.path().join("data");
    let workspace = temp.path().join("workspace");
    let store = tokio::task::spawn_blocking(move || Storage::open(&data, &workspace).unwrap())
        .await
        .unwrap();
    let (events, _) = broadcast::channel(64);
    let runtime = RuntimeService::new_configured(
        Arc::new(Mutex::new(store)),
        tools,
        registry,
        PromptSettings::default(),
        RuntimeSettings::default(),
        events,
    );
    runtime.recover().await.unwrap();
    runtime.hydrate(session).await.unwrap();
    runtime
        .lock()
        .sessions
        .get_mut(&session)
        .unwrap()
        .controls
        .budget_exhausted = false;
    let (run, mut successful) = owned_step(&runtime, session).await;
    successful.clock["utc"] = json!("2030-01-01T00:11:00Z");
    successful.settings.clock_notice_interval_minutes = 10;
    successful.settings.progress_reminder_minutes = 10;
    runtime
        .freeze_main_boundary_context(session, run, &mut successful, now())
        .await
        .unwrap();
    let (snapshot, body) = runtime
        .snapshot(session, run, &successful, "main", Vec::new(), None)
        .await
        .unwrap();
    commit_clock_test_response(&runtime, session, run, &successful, snapshot).await;
    let accepted = crate::context::clock_notice_message("2030-01-01T00:11:00Z").unwrap();
    let rejected = crate::context::clock_notice_message("2030-01-01T00:10:00Z").unwrap();
    let messages = body["messages"].as_array().unwrap();
    assert_eq!(messages.last(), Some(&accepted));
    assert!(!messages.contains(&rejected));
    let reports: Vec<_> = messages
        .iter()
        .filter_map(|message| message["content"].as_str())
        .filter(|text| text.contains("Periodic progress report."))
        .collect();
    assert_eq!(reports.len(), 1);
    assert!(reports[0].contains("660 seconds elapsed"));
    assert_eq!(runtime.replay(session).await.unwrap()["replayable"], true);

    runtime
        .db(move |store| {
            let history = all_events(store, session)?;
            let mut replay = history
                .iter()
                .find(|event| event.event_id == snapshot)
                .unwrap()
                .clone();
            for (field, value) in [
                ("run_id", json!(Uuid::new_v4())),
                ("step_id", json!(Uuid::new_v4())),
                ("step_clock", json!({"utc":"2030-01-01T00:12:00Z"})),
            ] {
                let original = std::mem::replace(&mut replay.payload[field], value);
                assert!(
                    project_snapshot(&|asset| store.read_asset(asset), &replay, &history).is_err(),
                    "{field}"
                );
                replay.payload[field] = original;
            }
            // Before the marker existed, a later successful request could already
            // have sent the abandoned notice. Once adopted, keep that prefix too.
            let mut legacy = history;
            let orphan = legacy
                .iter_mut()
                .find(|event| {
                    event.kind == crate::context::CLOCK_NOTICE_EVENT
                        && event.payload["injected_at"] == "2030-01-01T00:10:00Z"
                })
                .unwrap();
            orphan
                .payload
                .as_object_mut()
                .unwrap()
                .remove("requires_binding");
            let orphan_id = orphan.event_id;
            assert!(
                !crate::projection::delivered_periodic_notices(&legacy).contains_key(&orphan_id)
            );
            let accepted_snapshot = legacy
                .iter_mut()
                .find(|event| event.event_id == snapshot)
                .unwrap();
            let ids = accepted_snapshot.payload["context_event_ids"]
                .as_array_mut()
                .unwrap();
            let accepted_id = ids
                .last()
                .unwrap()
                .as_str()
                .unwrap()
                .parse::<Uuid>()
                .unwrap();
            ids.insert(0, json!(orphan_id));
            let bound = crate::projection::delivered_periodic_notices(&legacy);
            assert!(bound.contains_key(&orphan_id) && bound.contains_key(&accepted_id));
            let boundary = store.main_boundary_progress_and_clock(
                session,
                now(),
                false,
                "2030-01-01T00:20:59Z",
                &RuntimeSettings {
                    clock_notice_interval_minutes: 10,
                    progress_reminder_minutes: 10,
                    progress_reminder_steps: 1,
                    ..Default::default()
                },
                Some(crate::progress::CheckpointBoundary::Current),
            )?;
            assert!(
                !boundary.clock_due,
                "the successful notice advances the durable baseline"
            );
            assert!(
                boundary.checkpoint.is_none(),
                "elapsed time and steps reset together"
            );
            Ok(())
        })
        .await
        .unwrap();
    release(&runtime, session);
}

#[tokio::test]
async fn projection_one_uses_frozen_bytes_and_two_requires_raw_prompt() {
    let (_temp, runtime, session) = fixture(PromptSettings::default()).await;
    let (run, step) = owned_step(&runtime, session).await;
    let (id, _) = runtime
        .snapshot(session, run, &step, "main", Vec::new(), None)
        .await
        .unwrap();
    let mut snapshot = runtime
        .db(move |store| store.event_status(session, id))
        .await
        .unwrap()
        .unwrap();
    let frozen = "old exact system\r\n";
    let old_system = runtime.asset(frozen.as_bytes().to_vec()).await.unwrap();
    let old_tools = runtime.asset(b"[]".to_vec()).await.unwrap();
    snapshot.payload["system_asset"] = json!(old_system);
    snapshot.payload["tools_asset"] = json!(old_tools);
    snapshot.payload["projection_version"] = json!(1);
    snapshot
        .payload
        .as_object_mut()
        .unwrap()
        .remove("prompt_asset");
    snapshot
        .payload
        .as_object_mut()
        .unwrap()
        .remove("system_context_version");
    for field in [
        "project_instructions_version",
        "project_instructions_asset",
        "project_instructions_sha256",
        "project_instructions",
    ] {
        snapshot.payload.as_object_mut().unwrap().remove(field);
    }
    let expected = chat::build_request(
        &step.model.config,
        &[system_message(frozen, &step.clock)],
        &[],
    )
    .unwrap();
    let snapshot_copy = snapshot.clone();
    let rebuilt = runtime
        .db(move |store| {
            project_snapshot(
                &|reference| store.read_asset(reference),
                &snapshot_copy,
                &[],
            )
        })
        .await
        .unwrap();
    assert_eq!(rebuilt, expected);
    snapshot.payload["projection_version"] = json!(2);
    snapshot.payload["system_context_version"] = json!(1);
    assert!(
        runtime
            .db(move |store| project_snapshot(
                &|reference| store.read_asset(reference),
                &snapshot,
                &[]
            ))
            .await
            .is_err()
    );
    release(&runtime, session);
}

#[tokio::test]
async fn prompt_sources_bytes_and_old_snapshot_hash_survive_changes() {
    let settings = PromptSettings {
        global: Some(" global\r\n".into()),
        workspace: Some(" workspace\n\t".into()),
    };
    let (_temp, runtime, session) = fixture(settings).await;
    assert_eq!(
        runtime.session_configuration(session).await.unwrap()["prompt_source"],
        "workspace"
    );
    runtime.bind_session_model(session).await.unwrap();
    let old_operation = Uuid::new_v4();
    let raw = "  exact session\r\n\t中文  \n";
    runtime
        .set_prompt(session, old_operation, Some(raw.into()))
        .await
        .unwrap();
    let (run, step) = owned_step(&runtime, session).await;
    assert_eq!(step.prompt.content, raw);
    assert_eq!(step.prompt.source, prompts::PromptSource::Session);
    let (snapshot_id, body) = runtime
        .snapshot(session, run, &step, "main", Vec::new(), None)
        .await
        .unwrap();
    let old_hash = digest(&encode(&body).unwrap());
    let snapshot = runtime
        .db(move |s| s.event_status(session, snapshot_id))
        .await
        .unwrap()
        .unwrap();
    let prompt: AssetRef = parse(snapshot.payload["prompt_asset"].clone()).unwrap();
    assert_eq!(
        runtime.db(move |s| s.read_asset(&prompt)).await.unwrap(),
        raw.as_bytes()
    );
    let system: AssetRef = parse(snapshot.payload["system_asset"].clone()).unwrap();
    let composed =
        String::from_utf8(runtime.db(move |s| s.read_asset(&system)).await.unwrap()).unwrap();
    assert!(composed.starts_with(raw));
    for required in [
        "Harness system context v1",
        "Workspace/environment",
        "First-call example",
        "Help usage",
        "not a sandbox",
    ] {
        assert!(composed.contains(required));
    }
    assert_eq!(snapshot.payload["projection_version"], 2);
    assert_eq!(snapshot.payload["system_context_version"], 2);
    assert_eq!(
        snapshot.payload["tool_name_mapping"]["file_list"],
        "file.list"
    );
    assert_eq!(
        snapshot.payload["tool_name_mapping"]["file_edit"],
        "file.edit"
    );
    assert_eq!(snapshot.payload["selection"], json!(selection("default")));
    assert_eq!(snapshot.payload["prompt_source"], "session");
    release(&runtime, session);
    runtime
        .set_prompt(session, Uuid::new_v4(), Some("new prompt".into()))
        .await
        .unwrap();
    runtime
        .set_prompt(session, old_operation, Some(raw.into()))
        .await
        .unwrap();
    assert_eq!(
        metadata(&runtime, session).await.system_prompt.as_deref(),
        Some("new prompt")
    );
    let replay = runtime.replay(session).await.unwrap();
    assert_eq!(replay["replayable"], true);
    assert_eq!(replay["requests"][0]["rebuilt_sha256"], old_hash);
    runtime
        .set_prompt(session, Uuid::new_v4(), None)
        .await
        .unwrap();
    assert_eq!(
        runtime.session_configuration(session).await.unwrap()["prompt_source"],
        "workspace"
    );
    let global = prompts::resolve(
        &PromptSettings {
            global: Some(" global\r\n".into()),
            workspace: None,
        },
        None,
    )
    .unwrap();
    assert_eq!(global.content, " global\r\n");
    assert_eq!(global.source, prompts::PromptSource::Global);
    assert_eq!(
        prompts::resolve(&PromptSettings::default(), None)
            .unwrap()
            .content,
        SYSTEM
    );
}

#[tokio::test]
async fn append_prompt_freezes_combined_body_and_survives_inherited_changes() {
    let (_temp, runtime, session) = fixture(PromptSettings {
        global: None,
        workspace: Some("workspace-v1".into()),
    })
    .await;
    runtime.bind_session_model(session).await.unwrap();
    let suffix = "  session suffix\r\n";
    runtime
        .set_prompt_with_mode(
            session,
            Uuid::new_v4(),
            Some(suffix.into()),
            prompts::PromptMode::Append,
        )
        .await
        .unwrap();
    let configuration = runtime.session_configuration(session).await.unwrap();
    assert_eq!(configuration["prompt_source"], "session_append");
    assert_eq!(
        configuration["prompt_bytes"],
        ("workspace-v1\n\n".len() + suffix.len()) as u64
    );
    let (run, step) = owned_step(&runtime, session).await;
    let combined = format!("workspace-v1\n\n{suffix}");
    assert_eq!(step.prompt.content, combined);
    assert_eq!(step.prompt.source, prompts::PromptSource::SessionAppend);
    let (snapshot_id, body) = runtime
        .snapshot(session, run, &step, "main", Vec::new(), None)
        .await
        .unwrap();
    let old_hash = digest(&encode(&body).unwrap());
    let snapshot = runtime
        .db(move |store| store.event_status(session, snapshot_id))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(snapshot.payload["prompt_source"], "session_append");
    let prompt: AssetRef = parse(snapshot.payload["prompt_asset"].clone()).unwrap();
    assert_eq!(
        runtime
            .db(move |store| store.read_asset(&prompt))
            .await
            .unwrap(),
        combined.as_bytes()
    );
    release(&runtime, session);

    runtime.install_prompt_settings(PromptSettings {
        global: None,
        workspace: Some("workspace-v2".into()),
    });
    let replay = runtime.replay(session).await.unwrap();
    assert_eq!(replay["requests"][0]["rebuilt_sha256"], old_hash);
    let (_run, step) = owned_step(&runtime, session).await;
    assert_eq!(step.prompt.content, format!("workspace-v2\n\n{suffix}"));
    assert_eq!(step.prompt.source, prompts::PromptSource::SessionAppend);
    release(&runtime, session);
    assert_eq!(
        metadata(&runtime, session).await.prompt_mode,
        prompts::PromptMode::Append
    );
    assert!(
        runtime
            .set_prompt_with_mode(session, Uuid::new_v4(), None, prompts::PromptMode::Append,)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn management_preserves_stops_budgets_and_review_and_rejects_archive() {
    let (_temp, runtime, session) = fixture(PromptSettings::default()).await;
    runtime.stop(session, StopMode::Immediate).await.unwrap();
    runtime
        .flag(session, ControlFlag::BudgetExhausted)
        .await
        .unwrap();
    runtime
        .set_prompt(session, Uuid::new_v4(), Some(String::new()))
        .await
        .unwrap();
    runtime
        .select_model(session, Uuid::new_v4(), selection("default"))
        .await
        .unwrap();
    runtime
        .flag(session, ControlFlag::NeedsReview)
        .await
        .unwrap();
    assert_eq!(
        runtime
            .select_model(session, Uuid::new_v4(), selection("default"))
            .await
            .unwrap_err()
            .code,
        CONFLICT
    );
    runtime
        .set_prompt(session, Uuid::new_v4(), None)
        .await
        .unwrap();
    let controls = runtime.db(move |s| s.controls(session)).await.unwrap();
    assert!(controls.user_stopped && controls.budget_exhausted && controls.needs_review);
    assert!(runtime.lock().sessions[&session].owner.is_none());
    runtime
        .lifecycle(session, Uuid::new_v4(), SessionAction::Archive)
        .await
        .unwrap();
    assert_eq!(
        runtime
            .set_prompt(session, Uuid::new_v4(), Some("no".into()))
            .await
            .unwrap_err()
            .code,
        CONFLICT
    );
    assert_eq!(
        runtime
            .select_model(session, Uuid::new_v4(), selection("default"))
            .await
            .unwrap_err()
            .code,
        CONFLICT
    );
}

#[tokio::test]
async fn owner_blocks_prompt_but_live_settings_honor_control_and_admin_fences() {
    let (_temp, runtime, session) = fixture(PromptSettings::default()).await;
    let (_run, _step) = owned_step(&runtime, session).await;
    assert_eq!(
        runtime
            .set_prompt(session, Uuid::new_v4(), None)
            .await
            .unwrap_err()
            .code,
        BUSY
    );
    runtime
        .select_model(session, Uuid::new_v4(), selection("default"))
        .await
        .unwrap();
    release(&runtime, session);
    runtime
        .lock()
        .sessions
        .get_mut(&session)
        .unwrap()
        .control_pending = true;
    assert_eq!(
        runtime
            .set_prompt(session, Uuid::new_v4(), None)
            .await
            .unwrap_err()
            .code,
        BUSY
    );
    assert_eq!(
        runtime
            .select_model(session, Uuid::new_v4(), selection("default"))
            .await
            .unwrap_err()
            .code,
        BUSY
    );
    runtime
        .lock()
        .sessions
        .get_mut(&session)
        .unwrap()
        .control_pending = false;
    let guard = runtime
        .begin_management(session, Uuid::new_v4())
        .await
        .unwrap();
    assert_eq!(
        runtime
            .select_model(session, Uuid::new_v4(), selection("default"))
            .await
            .unwrap_err()
            .code,
        BUSY
    );
    drop(guard);
    runtime
        .set_prompt(session, Uuid::new_v4(), None)
        .await
        .unwrap();
}

#[tokio::test]
async fn reasoning_and_unpaired_history_cannot_be_silently_switched() {
    let (_temp, runtime, session) = fixture(PromptSettings::default()).await;
    runtime.append(session, "model.response", json!({"purpose":"main","call_slots":[],
        "message":{"role":"assistant","content":"answer","reasoning_content":"exact prior reasoning"}})).await.unwrap();
    assert_eq!(
        runtime
            .select_model(session, Uuid::new_v4(), selection("default"))
            .await
            .unwrap_err()
            .code,
        CONFLICT
    );
    assert!(metadata(&runtime, session).await.selection.is_none());
    let (_temp2, runtime2, session2) = fixture(PromptSettings::default()).await;
    runtime2
        .append(
            session2,
            "model.response",
            json!({"purpose":"main",
            "message":{"role":"assistant","content":null,"tool_calls":[
                {"id":"unpaired","type":"function","function":{"name":"help","arguments":"{}"}}
            ]}}),
        )
        .await
        .unwrap();
    assert_eq!(
        runtime2
            .select_model(session2, Uuid::new_v4(), selection("default"))
            .await
            .unwrap_err()
            .code,
        CONFLICT
    );
    assert!(metadata(&runtime2, session2).await.selection.is_none());
}

#[tokio::test]
async fn thinking_profile_preflight_rejects_history_without_required_reasoning() {
    let (_temp, original, session) = fixture(PromptSettings::default()).await;
    original
        .append(
            session,
            "model.response",
            json!({"purpose":"main","call_slots":[],
        "message":{"role":"assistant","content":"prior answer"}}),
        )
        .await
        .unwrap();
    let mut catalog = original.registry().catalog().clone();
    let provider = catalog.providers.get_mut("legacy").unwrap();
    provider.profile = Profile::DeepSeek;
    let model = provider.models.get_mut("default").unwrap();
    model.thinking = true;
    model.thinking_levels = vec!["low".into()];
    model.default_thinking_level = Some("low".into());
    let runtime = RuntimeService::new_configured(
        original.store.clone(),
        original.tools.clone(),
        Arc::new(ProviderRegistry::new(catalog).unwrap()),
        PromptSettings::default(),
        RuntimeSettings::default(),
        original.events.clone(),
    );
    runtime.recover().await.unwrap();
    let error = runtime
        .select_model(session, Uuid::new_v4(), selection("default"))
        .await
        .unwrap_err();
    assert_eq!(error.code, CONFLICT);
    assert!(error.message.contains("new session"));
    assert!(metadata(&runtime, session).await.selection.is_none());
}

#[tokio::test]
async fn declared_input_window_refuses_snapshot_without_model_request() {
    let (_temp, runtime, session) = fixture(PromptSettings::default()).await;
    let (run, mut step) = owned_step(&runtime, session).await;
    step.model.capabilities.context_window = 1;
    assert!(
        runtime
            .snapshot(session, run, &step, "main", Vec::new(), None)
            .await
            .is_err()
    );
    let history = runtime.history(session).await.unwrap();
    assert!(history.iter().all(|e| !matches!(
        e.kind.as_str(),
        "request.snapshot" | "model.request.started"
    )));
    assert!(
        runtime
            .db(move |s| s.controls(session))
            .await
            .unwrap()
            .budget_exhausted
    );
    assert_eq!(
        runtime.lock().sessions[&session]
            .owner
            .as_ref()
            .unwrap()
            .requests,
        0
    );
    release(&runtime, session);
}

#[tokio::test]
async fn no_tools_exposes_empty_schema_and_forbidden_calls_are_audit_only() {
    let (_temp, runtime, session) = fixture(PromptSettings::default()).await;
    let (run, mut step) = owned_step(&runtime, session).await;
    step.model.capabilities.tools = false;
    let (snapshot_id, body) = runtime
        .snapshot(session, run, &step, "main", Vec::new(), None)
        .await
        .unwrap();
    assert!(body.get("tools").is_none());
    let system = body["messages"][0]["content"].as_str().unwrap();
    assert!(system.contains("No tools are exposed"));
    assert!(!system.contains("First-call example"));
    assert!(!system.contains("Help usage"));
    assert_eq!(
        body["max_completion_tokens"],
        step.model.config.max_output_tokens
    );
    let snapshot = runtime
        .db(move |s| s.event_status(session, snapshot_id))
        .await
        .unwrap()
        .unwrap();
    for name in ["tools_asset", "tool_registry_asset"] {
        let reference: AssetRef = parse(snapshot.payload[name].clone()).unwrap();
        assert_eq!(
            runtime.db(move |s| s.read_asset(&reference)).await.unwrap(),
            b"[]"
        );
    }
    let completion = Completion {
        message: json!({"role":"assistant","content":null,"tool_calls":[
            {"id":"forbidden","type":"function","function":{"name":"file_write","arguments":"{}"}}
        ]}),
        usage: None,
        finish_reason: "tool_calls".into(),
        metadata: json!({}),
    };
    assert!(
        runtime
            .check_exposed_tools(session, run, &step, snapshot_id, &completion)
            .await
            .is_err()
    );
    runtime.reconcile_calls(session).await.unwrap();
    let history = runtime.history(session).await.unwrap();
    assert!(
        history
            .iter()
            .any(|e| e.kind == "model.failed" && e.payload["code"] == "model_tool_calls_forbidden")
    );
    assert!(history.iter().all(|e| !matches!(
        e.kind.as_str(),
        "model.response" | "tool.intent" | "tool.started" | "tool.result"
    )));
    assert!(
        !runtime
            .db(move |s| s.controls(session))
            .await
            .unwrap()
            .needs_review
    );
    assert_eq!(runtime.replay(session).await.unwrap()["replayable"], true);
    release(&runtime, session);
}

#[tokio::test]
async fn reconcile_calls_matches_canonical_evidence_in_manifest_order() {
    let (_temp, runtime, session) = fixture(PromptSettings::default()).await;
    let calls: Vec<_> = ["first", "second", "third"]
        .into_iter()
        .map(|id| json!({"id":id,"type":"function","function":{"name":"file_read","arguments":"{}"}}))
        .collect();
    let message = json!({"role":"assistant","content":null,"tool_calls":calls});
    let mut slots = call_slots(&message).unwrap();
    // Fixed IDs guarantee that the alternate (uppercase) spelling differs.
    slots[0].call_id = Uuid::from_u128(0xabc);
    slots[1].call_id = Uuid::from_u128(0xdef);
    slots[2].call_id = Uuid::from_u128(0x123);
    runtime
        .append(
            session,
            "model.response",
            json!({"purpose":"main","call_slots":slots,"message":message}),
        )
        .await
        .unwrap();
    runtime
        .append(
            session,
            "tool.started",
            json!({"call_id":slots[0].call_id.to_string().to_uppercase()}),
        )
        .await
        .unwrap();
    runtime
        .append(
            session,
            "tool.result",
            json!({"call_id":slots[1].call_id.to_string().to_uppercase()}),
        )
        .await
        .unwrap();
    runtime
        .append(session, "tool.started", json!({"call_id":slots[1].call_id}))
        .await
        .unwrap();
    runtime
        .append_id(
            session,
            slots[2].primary_result_event_id,
            "tool.result",
            json!({"call_id":slots[2].call_id,"status":"completed","effect":"read"}),
        )
        .await
        .unwrap();

    runtime.reconcile_calls(session).await.unwrap();
    let history = runtime.history(session).await.unwrap();
    let results: Vec<_> = history
        .iter()
        .filter(|event| {
            slots[..2]
                .iter()
                .any(|slot| slot.primary_result_event_id == event.event_id)
        })
        .collect();
    assert_eq!(results.len(), 2);
    assert_eq!(results[0].event_id, slots[0].primary_result_event_id);
    assert_eq!(results[0].payload["status"], "interrupted");
    assert_eq!(results[0].payload["effect"], "none");
    assert_eq!(results[1].event_id, slots[1].primary_result_event_id);
    assert_eq!(results[1].payload["status"], "unknown");
    assert_eq!(results[1].payload["effect"], "unknown");
    assert!(
        history
            .iter()
            .all(|event| event.kind != "tool.late_evidence")
    );
    assert!(
        runtime
            .db(move |store| store.controls(session))
            .await
            .unwrap()
            .needs_review
    );
}

#[tokio::test]
async fn closing_rejects_probe_without_entering_agent_loop() {
    let (_temp, runtime, session) = fixture(PromptSettings::default()).await;
    runtime.shutdown();
    assert_eq!(
        runtime
            .probe_model(selection("default"))
            .await
            .unwrap_err()
            .code,
        NOT_READY
    );
    assert!(
        runtime
            .db(move |s| s.list_runs(session))
            .await
            .unwrap()
            .is_empty()
    );
}

/// Anthropic sends the reasoning effort as a per-request `output_config.effort`
/// value and its prefix rules only compare system/tools/messages, so a frozen
/// step may hand the next step a different effort. Every other profile keeps
/// the effort bound, and the thinking mode always stays bound.
#[test]
fn frozen_configuration_binds_effort_only_where_the_protocol_requires_it() {
    use crate::providers::chat::AnthropicThinking;
    let anthropic = ProviderConfig {
        profile: Profile::AnthropicMessages,
        model: "explicit-model".into(),
        anthropic_thinking: Some(AnthropicThinking::Adaptive {}),
        reasoning_effort: Some("high".into()),
        ..ProviderConfig::default()
    };
    let lower = ProviderConfig {
        reasoning_effort: Some("low".into()),
        ..anthropic.clone()
    };
    assert_eq!(
        bound_config_digest(&anthropic).unwrap(),
        bound_config_digest(&lower).unwrap()
    );
    // Dropping the effort is still only an effort change.
    assert_eq!(
        bound_config_digest(&anthropic).unwrap(),
        bound_config_digest(&ProviderConfig {
            reasoning_effort: None,
            ..anthropic.clone()
        })
        .unwrap()
    );
    for changed in [
        ProviderConfig {
            anthropic_thinking: Some(AnthropicThinking::Enabled {
                budget_tokens: 1024,
            }),
            ..anthropic.clone()
        },
        ProviderConfig {
            model: "other-model".into(),
            ..anthropic.clone()
        },
        ProviderConfig {
            base_url: "https://other.invalid/v1".into(),
            ..anthropic.clone()
        },
    ] {
        assert_ne!(
            bound_config_digest(&anthropic).unwrap(),
            bound_config_digest(&changed).unwrap()
        );
    }
    // Responses still binds the effort it froze.
    let responses = ProviderConfig {
        profile: Profile::OpenAiResponses,
        reasoning_effort: Some("high".into()),
        ..ProviderConfig::default()
    };
    let responses_lower = ProviderConfig {
        reasoning_effort: Some("low".into()),
        ..responses.clone()
    };
    assert_ne!(
        bound_config_digest(&responses).unwrap(),
        bound_config_digest(&responses_lower).unwrap()
    );
}

/// The frozen-configuration gate must accept an Anthropic level change that only
/// moves the per-request effort, while still refusing a change of thinking mode
/// (adaptive ↔ explicit budget) that the signed history actually binds.
#[test]
fn anthropic_effort_only_level_change_passes_the_frozen_gate() {
    use crate::journal::ModelSelection;
    use crate::providers::catalog::ProviderCatalog;
    const CATALOG: &str = r#"
[default]
provider_id = "anth"
model_id = "claude"
[providers.anth]
name = "Anthropic"
profile = "anthropic_messages"
base_url = "https://example.invalid/v1"
api_key_env = "PA_TEST_ANTHROPIC_KEY_MUST_NOT_BE_READ"
[providers.anth.models.claude]
wire_model = "claude-wire"
context_window = 200000
max_output_tokens = 4096
thinking = true
thinking_levels = ["low", "high", "manual"]
default_thinking_level = "low"
[providers.anth.models.claude.thinking_level_map.low]
reasoning_effort = "low"
anthropic_thinking = { type = "adaptive" }
[providers.anth.models.claude.thinking_level_map.high]
reasoning_effort = "high"
anthropic_thinking = { type = "adaptive" }
[providers.anth.models.claude.thinking_level_map.manual]
anthropic_thinking = { type = "enabled", budget_tokens = 1024 }
"#;
    let catalog: ProviderCatalog = toml::from_str(CATALOG).unwrap();
    let selection = ModelSelection {
        provider_id: "anth".into(),
        model_id: "claude".into(),
    };
    let level = |name: &str| {
        catalog
            .resolve_with_thinking(&selection, Some(name))
            .unwrap_or_else(|error| panic!("resolve {name}: {error:?}"))
    };
    let (low, high, manual) = (level("low"), level("high"), level("manual"));
    assert_eq!(low.config.reasoning_effort.as_deref(), Some("low"));
    assert_eq!(high.config.reasoning_effort.as_deref(), Some("high"));
    assert!(low.config.anthropic_thinking == high.config.anthropic_thinking);
    // Effort-only: the next step may move the effort without dropping history.
    validate_frozen_model_change(Some(&low), &high).unwrap();
    validate_frozen_model_change(Some(&high), &low).unwrap();
    // A different thinking mode still binds the signed blocks.
    assert!(validate_frozen_model_change(Some(&low), &manual).is_err());
    assert!(validate_frozen_model_change(Some(&manual), &high).is_err());
}

#[tokio::test]
async fn idle_thinking_switch_rejects_incompatible_deepseek_and_responses_history() {
    // 1) Idle DeepSeek + tools with plain-text assistant history (missing reasoning_content)
    // must reject switching thinking from off -> high before persisting.
    {
        let (_temp, runtime, session) =
            fixture_with_profile(PromptSettings::default(), Profile::DeepSeek).await;
        let sel = selection("default");
        runtime
            .select_model(session, Uuid::new_v4(), sel)
            .await
            .unwrap();
        let rev = metadata(&runtime, session).await.revision;
        runtime
            .set_thinking_level(session, Uuid::new_v4(), rev, Some("none".into()))
            .await
            .unwrap();
        runtime
            .append(
                session,
                "user.message",
                json!({"message":{"role":"user","content":"hello"},"input_id":Uuid::new_v4()}),
            )
            .await
            .unwrap();
        runtime
            .append(
                session,
                "model.response",
                json!({"purpose":"main","call_slots":[],
                    "message":{"role":"assistant","content":"plain reply without reasoning"}}),
            )
            .await
            .unwrap();
        let before = metadata(&runtime, session).await;
        let err = runtime
            .set_thinking_level(
                session,
                Uuid::new_v4(),
                before.revision,
                Some("high".into()),
            )
            .await
            .unwrap_err();
        assert_eq!(
            err.data.unwrap()["code"],
            "incompatible_history_missing_reasoning"
        );
        assert_eq!(metadata(&runtime, session).await, before);
    }

    // 2) Idle OpenAI Responses started with reasoning off and plain-text assistant history
    // must reject switching reasoning off -> medium before persisting.
    {
        let (_temp, original, session) =
            fixture_with_profile(PromptSettings::default(), Profile::OpenAiResponses).await;
        let catalog: ProviderCatalog = toml::from_str(
            r#"
[default]
provider_id = "resp"
model_id = "gpt"
[providers.resp]
name = "Responses"
profile = "open_ai_responses"
base_url = "https://example.invalid/v1"
api_key_env = "PA_TEST_RESP_IDLE_SWITCH_UNUSED"
[providers.resp.models.gpt]
wire_model = "gpt-5-wire"
context_window = 128000
max_output_tokens = 4096
thinking = true
thinking_levels = ["none", "medium", "high"]
"#,
        )
        .unwrap();
        let runtime = RuntimeService::new_configured(
            original.store.clone(),
            original.tools.clone(),
            Arc::new(ProviderRegistry::new(catalog).unwrap()),
            PromptSettings::default(),
            RuntimeSettings::default(),
            original.events.clone(),
        );
        runtime.recover().await.unwrap();
        let sel = ModelSelection {
            provider_id: "resp".into(),
            model_id: "gpt".into(),
        };
        runtime
            .select_model(session, Uuid::new_v4(), sel)
            .await
            .unwrap();
        runtime
            .append(
                session,
                "user.message",
                json!({"message":{"role":"user","content":"hello"},"input_id":Uuid::new_v4()}),
            )
            .await
            .unwrap();
        runtime
            .append(
                session,
                "model.response",
                json!({"purpose":"main","call_slots":[],
                    "message":{"role":"assistant","content":"plain responses reply"}}),
            )
            .await
            .unwrap();
        let before = metadata(&runtime, session).await;
        let err = runtime
            .set_thinking_level(
                session,
                Uuid::new_v4(),
                before.revision,
                Some("medium".into()),
            )
            .await
            .unwrap_err();
        assert_eq!(err.data.unwrap()["code"], "continuation_missing");
        assert_eq!(metadata(&runtime, session).await, before);
    }
}

#[test]
fn live_responses_off_to_on_thinking_switch_is_blocked_by_frozen_gate() {
    const CATALOG: &str = r#"
[default]
provider_id = "resp"
model_id = "gpt"
[providers.resp]
name = "Responses"
profile = "open_ai_responses"
base_url = "https://example.invalid/v1"
api_key_env = "PA_TEST_RESP_LIVE_SWITCH_UNUSED"
[providers.resp.models.gpt]
wire_model = "gpt-5-wire"
context_window = 128000
max_output_tokens = 4096
thinking = true
thinking_levels = ["none", "medium", "high"]
"#;
    let catalog: ProviderCatalog = toml::from_str(CATALOG).unwrap();
    let sel = ModelSelection {
        provider_id: "resp".into(),
        model_id: "gpt".into(),
    };
    let off = catalog.resolve_with_thinking(&sel, Some("none")).unwrap();
    let medium = catalog.resolve_with_thinking(&sel, Some("medium")).unwrap();
    assert!(!crate::providers::continuation::enabled(&off.config));
    assert!(crate::providers::continuation::enabled(&medium.config));
    let err = validate_frozen_model_change(Some(&off), &medium).unwrap_err();
    assert_eq!(err.data.unwrap()["code"], "live_model_history");
}

#[tokio::test]
async fn idle_legal_effort_change_succeeds_for_responses_config_updates_with_real_turn() {
    use axum::{Json, Router, extract::State, response::IntoResponse, routing::post};
    use std::collections::VecDeque;

    #[derive(Clone)]
    struct RespMock {
        replies: Arc<Mutex<VecDeque<Vec<u8>>>>,
        requests: Arc<Mutex<Vec<Value>>>,
    }
    async fn handler(State(mock): State<RespMock>, Json(body): Json<Value>) -> impl IntoResponse {
        mock.requests.lock().unwrap().push(body);
        let frame = mock.replies.lock().unwrap().pop_front().unwrap();
        (
            [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
            frame,
        )
    }
    fn reply(id: &str, text: &str) -> Vec<u8> {
        let completed = json!({
            "type": "response.completed",
            "response": {
                "id": id,
                "status": "completed",
                "output": [
                    {
                        "type": "reasoning",
                        "id": format!("rs_{id}"),
                        "summary": [],
                        "encrypted_content": format!("ENC_{id}"),
                        "status": "completed"
                    },
                    {
                        "type": "message",
                        "id": format!("msg_{id}"),
                        "role": "assistant",
                        "status": "completed",
                        "phase": "final_answer",
                        "content": [{ "type": "output_text", "text": text, "annotations": [] }]
                    }
                ],
                "usage": { "input_tokens": 10, "output_tokens": 4, "total_tokens": 14 }
            }
        });
        format!("data: {completed}\n\n").into_bytes()
    }

    let mock = RespMock {
        replies: Arc::new(Mutex::new(VecDeque::from([
            reply("1", "first answer"),
            reply("2", "second answer at high effort"),
        ]))),
        requests: Arc::new(Mutex::new(Vec::new())),
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let mock_server = mock.clone();
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            Router::new()
                .route("/responses", post(handler))
                .with_state(mock_server),
        )
        .await
        .unwrap();
    });

    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    // Seed AGENTS.md so the frozen system prompt includes additive project instructions.
    std::fs::write(
        workspace.join("AGENTS.md"),
        "Project rule for effort probe.\n",
    )
    .unwrap();
    let mut store = Storage::open(&temp.path().join("data"), &workspace).unwrap();
    let session = store
        .create_session(Uuid::new_v4(), "responses config updates")
        .unwrap()
        .id;
    let tools = Arc::new(ToolHost::new(&workspace, ToolSettings::default()).unwrap());
    let catalog: ProviderCatalog = toml::from_str(&format!(
        r#"
[default]
provider_id = "resp"
model_id = "gpt"
[providers.resp]
name = "Responses"
profile = "open_ai_responses"
base_url = "http://{address}"
api_key_env = "PA_TEST_RESP_EFFORT_CHANGE"
[providers.resp.models.gpt]
wire_model = "gpt-5-wire"
context_window = 128000
max_output_tokens = 256
thinking = true
thinking_levels = ["medium", "high"]
default_thinking_level = "medium"
responses_configuration_updates = true
"#
    ))
    .unwrap();
    let registry = Arc::new(
        ProviderRegistry::with_test_lookup(
            catalog,
            Arc::new(|_| Some("loopback-responses-effort".into())),
        )
        .unwrap(),
    );
    let (events_tx, _) = broadcast::channel(128);
    let runtime = RuntimeService::new_configured(
        Arc::new(Mutex::new(store)),
        tools,
        registry,
        PromptSettings::default(),
        RuntimeSettings::default(),
        events_tx,
    );
    runtime.recover().await.unwrap();
    runtime.activate();
    runtime
        .submit(session, Uuid::new_v4(), "turn one".into())
        .await
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if runtime
            .history(session)
            .await
            .unwrap()
            .iter()
            .any(|e| e.kind == "run.finished")
            && runtime
                .lock()
                .sessions
                .get(&session)
                .is_none_or(|s| s.owner.is_none())
        {
            break;
        }
        assert!(Instant::now() < deadline, "turn 1 did not finish");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // Idle legal effort change medium -> high must pass preflight (not falsely fail for missing user boundary or additive prompt/tools).
    let before = metadata(&runtime, session).await;
    let saved = runtime
        .set_thinking_level(
            session,
            Uuid::new_v4(),
            before.revision,
            Some("high".into()),
        )
        .await
        .expect("legal responses_configuration_updates effort change must succeed when idle");
    assert_eq!(saved["metadata"]["thinking_level"], "high");

    // Turn 2 must actually send with configuration_update and complete cleanly.
    runtime
        .submit(session, Uuid::new_v4(), "turn two".into())
        .await
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if runtime
            .history(session)
            .await
            .unwrap()
            .iter()
            .filter(|e| e.kind == "run.finished")
            .count()
            >= 2
            && runtime
                .lock()
                .sessions
                .get(&session)
                .is_none_or(|s| s.owner.is_none())
        {
            break;
        }
        assert!(Instant::now() < deadline, "turn 2 did not finish");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    {
        let requests = mock.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert!(requests[1]["input"].as_array().unwrap().iter().any(|item| {
            item == &json!({"type":"configuration_update","reasoning":{"effort":"high"}})
        }));
    }
    assert_eq!(runtime.replay(session).await.unwrap()["replayable"], true);
    runtime.shutdown();
    server.abort();
}

#[tokio::test]
async fn live_effort_switch_probes_synthetic_user_boundary_after_completed_assistant_reply() {
    use axum::{Json, Router, extract::State, response::IntoResponse, routing::post};
    use std::collections::VecDeque;

    #[derive(Clone)]
    struct SseMock {
        replies: Arc<Mutex<VecDeque<Vec<u8>>>>,
    }
    async fn handler(State(mock): State<SseMock>, Json(_body): Json<Value>) -> impl IntoResponse {
        let frame = mock.replies.lock().unwrap().pop_front().unwrap();
        (
            [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
            frame,
        )
    }

    // 1) Live Anthropic adaptive effort switch (`low` -> `high`) while an active
    //    Owner holds a frozen `low` model and effective history ends with a
    //    completed signed Anthropic assistant reply must append synthetic "probe"
    //    user boundary instead of failing `noncanonical_request_body`.
    {
        let events = [
            (
                "message_start",
                json!({"type":"message_start","message":{"id":"msg_live_anth","type":"message","role":"assistant","model":"claude-wire","content":[],"stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":5,"output_tokens":0}}}),
            ),
            (
                "content_block_start",
                json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":"","signature":""}}),
            ),
            (
                "content_block_delta",
                json!({"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"step 1"}}),
            ),
            (
                "content_block_delta",
                json!({"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"sig-live-1"}}),
            ),
            (
                "content_block_stop",
                json!({"type":"content_block_stop","index":0}),
            ),
            (
                "content_block_start",
                json!({"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}}),
            ),
            (
                "content_block_delta",
                json!({"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"signed answer"}}),
            ),
            (
                "content_block_stop",
                json!({"type":"content_block_stop","index":1}),
            ),
            (
                "message_delta",
                json!({"type":"message_delta","delta":{"stop_reason":"end_turn","stop_sequence":null},"usage":{"output_tokens":4}}),
            ),
            ("message_stop", json!({"type":"message_stop"})),
        ];
        let frame: String = events
            .iter()
            .map(|(name, value)| format!("event: {name}\ndata: {value}\n\n"))
            .collect();
        let mock = SseMock {
            replies: Arc::new(Mutex::new(VecDeque::from([frame.into_bytes()]))),
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(
                listener,
                Router::new()
                    .route("/v1/messages", post(handler))
                    .with_state(mock),
            )
            .await
            .unwrap();
        });
        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let mut store = Storage::open(&temp.path().join("data"), &workspace).unwrap();
        let session = store
            .create_session(Uuid::new_v4(), "live anthropic effort")
            .unwrap()
            .id;
        let tools = Arc::new(ToolHost::new(&workspace, ToolSettings::default()).unwrap());
        let catalog: ProviderCatalog = toml::from_str(&format!(
            r#"
[default]
provider_id = "anth"
model_id = "claude"
[providers.anth]
name = "Anthropic"
profile = "anthropic_messages"
base_url = "http://{addr}/v1"
api_key_env = "PA_TEST_ANTH_LIVE_EFFORT_UNUSED"
[providers.anth.models.claude]
wire_model = "claude-wire"
context_window = 200000
max_output_tokens = 4096
thinking = true
thinking_levels = ["low", "high"]
default_thinking_level = "low"
[providers.anth.models.claude.thinking_level_map.low]
reasoning_effort = "low"
anthropic_thinking = {{ type = "adaptive" }}
[providers.anth.models.claude.thinking_level_map.high]
reasoning_effort = "high"
anthropic_thinking = {{ type = "adaptive" }}
"#
        ))
        .unwrap();
        let sel = ModelSelection {
            provider_id: "anth".into(),
            model_id: "claude".into(),
        };
        let frozen_low = catalog.resolve_with_thinking(&sel, Some("low")).unwrap();
        let registry = Arc::new(
            ProviderRegistry::with_test_lookup(
                catalog,
                Arc::new(|_| Some("loopback-anth-live".into())),
            )
            .unwrap(),
        );
        let (events_tx, _) = broadcast::channel(128);
        let runtime = RuntimeService::new_configured(
            Arc::new(Mutex::new(store)),
            tools,
            registry,
            PromptSettings::default(),
            RuntimeSettings::default(),
            events_tx,
        );
        runtime.recover().await.unwrap();
        runtime.activate();
        runtime
            .submit(session, Uuid::new_v4(), "turn one".into())
            .await
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if runtime
                .history(session)
                .await
                .unwrap()
                .iter()
                .any(|e| e.kind == "run.finished")
                && runtime
                    .lock()
                    .sessions
                    .get(&session)
                    .is_none_or(|s| s.owner.is_none())
            {
                break;
            }
            assert!(Instant::now() < deadline, "anthropic turn 1 did not finish");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let run = Uuid::new_v4();
        runtime
            .db(move |store| store.create_run(session, run))
            .await
            .unwrap();
        runtime.lock().sessions.get_mut(&session).unwrap().owner = Some(Owner {
            _workspace: runtime.workspace_gate.execute().unwrap(),
            run,
            generation: runtime.generation,
            step: None,
            frozen_model: Some(frozen_low),
            settings: runtime.live_settings(),
            cancel: CancellationToken::new(),
            steps: 0,
            requests: 0,
            tools: 0,
            active_since: Instant::now(),
            active_elapsed: Duration::ZERO,
            paused: false,
            permits: HashMap::new(),
            waiting: None,
            question_waiting: None,
            automatic_wake: false,
            human_goal_authority: false,
            goal_round: None,
            goal_admitted: false,
            goal_touched: false,
            wake: None,
            attempted_inputs: HashSet::new(),
        });

        let before = metadata(&runtime, session).await;
        let saved = runtime
            .set_thinking_level(
                session,
                Uuid::new_v4(),
                before.revision,
                Some("high".into()),
            )
            .await
            .expect("live Anthropic effort switch after completed assistant reply must succeed");
        assert_eq!(saved["metadata"]["thinking_level"], "high");
        release(&runtime, session);
        runtime.shutdown();
        server.abort();
    }

    // 2) Early-run OpenAI Responses effort switch (`medium` -> `high`,
    //    `responses_configuration_updates = true`) while an active Owner exists
    //    before freezing the next step (`frozen_model: None`) and before the
    //    next `user.message` is committed must also append the synthetic "probe"
    //    user boundary and succeed.
    {
        let completed = json!({
            "type": "response.completed",
            "response": {
                "id": "resp_live_1",
                "status": "completed",
                "output": [
                    {
                        "type": "reasoning",
                        "id": "rs_live_1",
                        "summary": [],
                        "encrypted_content": "ENC_LIVE_1",
                        "status": "completed"
                    },
                    {
                        "type": "message",
                        "id": "msg_live_1",
                        "role": "assistant",
                        "status": "completed",
                        "phase": "final_answer",
                        "content": [{ "type": "output_text", "text": "first responses answer", "annotations": [] }]
                    }
                ],
                "usage": { "input_tokens": 10, "output_tokens": 4, "total_tokens": 14 }
            }
        });
        let mock = SseMock {
            replies: Arc::new(Mutex::new(VecDeque::from([format!(
                "data: {completed}\n\n"
            )
            .into_bytes()]))),
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(
                listener,
                Router::new()
                    .route("/responses", post(handler))
                    .with_state(mock),
            )
            .await
            .unwrap();
        });
        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let mut store = Storage::open(&temp.path().join("data"), &workspace).unwrap();
        let session = store
            .create_session(Uuid::new_v4(), "early run responses effort")
            .unwrap()
            .id;
        let tools = Arc::new(ToolHost::new(&workspace, ToolSettings::default()).unwrap());
        let catalog: ProviderCatalog = toml::from_str(&format!(
            r#"
[default]
provider_id = "resp"
model_id = "gpt"
[providers.resp]
name = "Responses"
profile = "open_ai_responses"
base_url = "http://{addr}"
api_key_env = "PA_TEST_RESP_EARLY_RUN_SWITCH_UNUSED"
[providers.resp.models.gpt]
wire_model = "gpt-5-wire"
context_window = 128000
max_output_tokens = 256
thinking = true
thinking_levels = ["medium", "high"]
default_thinking_level = "medium"
responses_configuration_updates = true
"#
        ))
        .unwrap();
        let registry = Arc::new(
            ProviderRegistry::with_test_lookup(
                catalog,
                Arc::new(|_| Some("loopback-resp-live".into())),
            )
            .unwrap(),
        );
        let (events_tx, _) = broadcast::channel(128);
        let runtime = RuntimeService::new_configured(
            Arc::new(Mutex::new(store)),
            tools,
            registry,
            PromptSettings::default(),
            RuntimeSettings::default(),
            events_tx,
        );
        runtime.recover().await.unwrap();
        runtime.activate();
        runtime
            .submit(session, Uuid::new_v4(), "turn one".into())
            .await
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if runtime
                .history(session)
                .await
                .unwrap()
                .iter()
                .any(|e| e.kind == "run.finished")
                && runtime
                    .lock()
                    .sessions
                    .get(&session)
                    .is_none_or(|s| s.owner.is_none())
            {
                break;
            }
            assert!(Instant::now() < deadline, "responses turn 1 did not finish");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let run = Uuid::new_v4();
        runtime
            .db(move |store| store.create_run(session, run))
            .await
            .unwrap();
        runtime.lock().sessions.get_mut(&session).unwrap().owner = Some(Owner {
            _workspace: runtime.workspace_gate.execute().unwrap(),
            run,
            generation: runtime.generation,
            step: None,
            frozen_model: None,
            settings: runtime.live_settings(),
            cancel: CancellationToken::new(),
            steps: 0,
            requests: 0,
            tools: 0,
            active_since: Instant::now(),
            active_elapsed: Duration::ZERO,
            paused: false,
            permits: HashMap::new(),
            waiting: None,
            question_waiting: None,
            automatic_wake: false,
            human_goal_authority: false,
            goal_round: None,
            goal_admitted: false,
            goal_touched: false,
            wake: None,
            attempted_inputs: HashSet::new(),
        });

        let before = metadata(&runtime, session).await;
        let saved = runtime
            .set_thinking_level(
                session,
                Uuid::new_v4(),
                before.revision,
                Some("high".into()),
            )
            .await
            .expect(
                "early-run Responses effort switch after completed assistant reply must succeed",
            );
        assert_eq!(saved["metadata"]["thinking_level"], "high");
        release(&runtime, session);
        runtime.shutdown();
        server.abort();
    }
}
