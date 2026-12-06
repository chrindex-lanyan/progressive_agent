use super::*;
use crate::harness_settings::HarnessSettings;
use crate::prompts::PromptSettings;
use crate::tools::ToolSettings;
use std::os::unix::fs::PermissionsExt;

fn base_editable() -> EditableSettings {
    EditableSettings {
        runtime: RuntimeSettings::default(),
        prompts: PromptSettings::default(),
        tools: ToolSettings::default(),
    }
}

fn read_only() -> HarnessReadOnly {
    HarnessReadOnly {
        data_dir: "/tmp/test-data".into(),
        workspace_dir: "/tmp/test-workspace".into(),
        max_clients: 4,
        ingress_name: "webui".into(),
    }
}

async fn setup_with(
    live_tools: ToolSettings,
    effective_tools: ToolSettings,
    source: HarnessSource,
    revision: u64,
    warning: Option<String>,
) -> (
    tempfile::TempDir,
    Arc<Core>,
    EditableSettings,
    HarnessSettings,
) {
    let base = base_editable();
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let store = Storage::open(&data, &workspace).unwrap();
    let owner = HarnessSettings::new(data.clone(), base.clone());
    let tools = Arc::new(ToolHost::new(&workspace, live_tools.clone()).unwrap());
    let core = Core::new(store, 4);
    core.configure_harness(HarnessStartup {
        owner: owner.clone(),
        base: base.clone(),
        live_tools,
        effective_tools,
        source,
        revision,
        warning,
        read_only: read_only(),
    })
    .unwrap();
    core.configure_catalog_runtime(
        tools,
        ProviderCatalog::default(),
        base.prompts.clone(),
        base.runtime.clone(),
    )
    .await
    .unwrap();
    (dir, core, base, owner)
}

async fn setup() -> (
    tempfile::TempDir,
    Arc<Core>,
    EditableSettings,
    HarnessSettings,
) {
    setup_with(
        ToolSettings::default(),
        ToolSettings::default(),
        HarnessSource::Config,
        0,
        None,
    )
    .await
}

#[tokio::test]
async fn trusted_creation_default_only_initializes_new_operator_sessions() {
    async fn create(core: &Core, operation_id: Uuid, operator: bool, default: bool) -> Uuid {
        let result = core
            .business_request(
                "session.create",
                json!({"operation_id":operation_id}),
                "test",
                operator,
                default,
                None,
            )
            .await
            .unwrap();
        serde_json::from_value(result["id"].clone()).unwrap()
    }
    async fn mode(core: &Core, id: Uuid) -> bool {
        core.business("team.get", json!({"session_id":id}))
            .await
            .unwrap()["enabled"]
            .as_bool()
            .unwrap()
    }
    let (_dir, core, _, _) = setup().await;
    let old_op = Uuid::new_v4();
    let old = create(&core, old_op, true, false).await;
    assert_eq!(create(&core, old_op, true, true).await, old);
    assert!(!mode(&core, old).await);
    assert!(!mode(&core, create(&core, Uuid::new_v4(), false, true).await).await);

    let op = Uuid::new_v4();
    let enabled = create(&core, op, true, true).await;
    let view = core
        .business("team.get", json!({"session_id":enabled}))
        .await
        .unwrap();
    assert_eq!(view["enabled"], true);
    assert!(view["team"].is_null());
    assert_eq!(create(&core, op, true, false).await, enabled);
    assert!(mode(&core, enabled).await);
    assert!(!mode(&core, create(&core, Uuid::new_v4(), true, false).await).await);
}

#[tokio::test]
async fn legacy_harness_team_default_is_accepted_but_not_published_or_applied() {
    let (_dir, core, settings, owner) = setup().await;
    let mut legacy = serde_json::to_value(&settings).unwrap();
    assert!(legacy["runtime"].get("team_enabled_by_default").is_none());
    legacy["runtime"]["team_enabled_by_default"] = json!(true);
    legacy["runtime"]["max_steps"] = json!(31);
    let mut file = legacy.clone();
    file["version"] = json!(SETTINGS_VERSION);
    file["revision"] = json!(1);
    std::fs::write(owner.path(), serde_json::to_vec(&file).unwrap()).unwrap();
    std::fs::set_permissions(owner.path(), std::fs::Permissions::from_mode(0o600)).unwrap();
    let stored = owner.load().unwrap().unwrap().editable();
    assert!(!stored.runtime.team_enabled_by_default);
    assert_eq!(stored.runtime.max_steps, 31);

    for (revision, operator) in [(0, true), (1, false)] {
        let saved = core
            .business_with_access(
                "harness.settings.save",
                json!({"settings":legacy,"expected_revision":revision}),
                "legacy",
                operator,
            )
            .await
            .unwrap();
        assert!(
            saved["effective"]["runtime"]
                .get("team_enabled_by_default")
                .is_none()
        );
        assert!(
            saved["schema"]["fields"]
                .get("runtime.team_enabled_by_default")
                .is_none()
        );
    }
    let disk: Value = serde_json::from_slice(&std::fs::read(owner.path()).unwrap()).unwrap();
    assert!(disk["runtime"].get("team_enabled_by_default").is_none());
    let session = core
        .business("session.create", json!({"operation_id":Uuid::new_v4()}))
        .await
        .unwrap();
    let mode = core
        .business("team.get", json!({"session_id":session["id"]}))
        .await
        .unwrap();
    assert_eq!(mode["enabled"], false);
}

#[tokio::test]
async fn get_without_overlay_is_stable_and_read_only_about_host_scope() {
    let (_dir, core, base, _owner) = setup().await;
    let get = core.harness_settings_get().await.unwrap();
    assert_eq!(get["source"], "config");
    assert_eq!(get["file"], "harness-settings.json");
    assert_eq!(get["revision"], 0);
    assert_eq!(get["version"], 1);
    assert_eq!(get["restart_required"], json!([]));
    assert_eq!(get["warnings"], json!([]));
    assert_eq!(get["editable"], json!(["runtime", "prompts", "tools"]));
    assert_eq!(
        get["apply"],
        json!({"runtime":"next_step","prompts":"next_step","tools":"restart_required"})
    );
    assert_eq!(
        get["effective"]["runtime"],
        serde_json::to_value(&base.runtime).unwrap()
    );
    assert_eq!(
        get["effective"]["prompts"],
        serde_json::to_value(&base.prompts).unwrap()
    );
    assert_eq!(
        get["effective"]["tools"],
        serde_json::to_value(&base.tools).unwrap()
    );
    assert_eq!(
        get["defaults"]["runtime"],
        serde_json::to_value(RuntimeSettings::default()).unwrap()
    );
    assert_eq!(
        get["defaults"]["prompts"],
        serde_json::to_value(PromptSettings::default()).unwrap()
    );
    assert_eq!(
        get["defaults"]["tools"],
        serde_json::to_value(ToolSettings::default()).unwrap()
    );
    assert_eq!(get["defaults"]["tools"]["executors"], json!({}));
    assert_eq!(get["builtin_prompt"], crate::prompts::DEFAULT_SYSTEM_PROMPT);
    assert_eq!(
        get["prompt_capabilities"],
        json!(["system_context_v1", "tool_schemas", "current_visible_tools"])
    );
    assert_eq!(get["read_only"]["data_dir"], "/tmp/test-data");
    assert_eq!(get["read_only"]["workspace_dir"], "/tmp/test-workspace");
    assert_eq!(get["read_only"]["max_clients"], 4);
    assert_eq!(get["read_only"]["ingress"]["name"], "webui");
    assert!(!core.harness_state().unwrap().owner.path().exists());
}

#[tokio::test]
async fn invalid_save_and_revision_conflict_never_touch_file_or_live_settings() {
    let (_dir, core, base, owner) = setup().await;
    let mut invalid = base.clone();
    invalid.runtime.max_steps = 10_001;
    let error = core
        .harness_settings_save(invalid, Some(0))
        .await
        .unwrap_err();
    assert_eq!(error.code, -32602);
    assert!(!owner.path().exists());
    assert_eq!(
        core.runtime().unwrap().runtime_settings().max_steps,
        base.runtime.max_steps
    );

    let error = core
        .harness_settings_save(base.clone(), Some(9))
        .await
        .unwrap_err();
    assert_eq!(error.code, wire::CONFLICT);
    assert_eq!(
        error.data.as_ref().unwrap()["code"],
        "settings_revision_mismatch"
    );
    assert_eq!(error.data.as_ref().unwrap()["current_revision"], 0);
    assert!(!owner.path().exists());

    let saved = core
        .harness_settings_save(base.clone(), Some(0))
        .await
        .unwrap();
    assert_eq!(saved["saved"], true);
    assert_eq!(saved["revision"], 1);
    assert_eq!(saved["source"], "settings");
    assert!(owner.path().exists());
    assert_eq!(
        std::fs::metadata(owner.path())
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );

    let error = core
        .harness_settings_save(base.clone(), Some(0))
        .await
        .unwrap_err();
    assert_eq!(error.code, wire::CONFLICT);
    assert_eq!(error.data.as_ref().unwrap()["current_revision"], 1);
    let file: Value = serde_json::from_slice(&std::fs::read(owner.path()).unwrap()).unwrap();
    assert_eq!(file["revision"], 1);
}

#[tokio::test]
async fn save_and_reset_hot_apply_runtime_and_prompts_but_tools_need_restart() {
    let (_dir, core, base, owner) = setup().await;
    let mut next = base.clone();
    next.runtime.max_steps = 7;
    next.runtime.context_budget_tokens = Some(12_345);
    next.runtime.compaction.enabled = true;
    next.prompts.global = Some("harness hot prompt".into());
    next.tools.timeout_ms = base.tools.timeout_ms + 111;
    let saved = core
        .harness_settings_save(next.clone(), Some(0))
        .await
        .unwrap();
    assert_eq!(saved["saved"], true);
    assert_eq!(saved["revision"], 1);
    assert_eq!(saved["effective"]["runtime"]["max_steps"], 7);
    assert_eq!(
        saved["effective"]["runtime"]["context_budget_tokens"],
        12_345
    );
    assert_eq!(saved["effective"]["runtime"]["compaction"]["enabled"], true);
    assert_eq!(
        saved["effective"]["prompts"]["global"],
        "harness hot prompt"
    );
    assert_eq!(
        saved["effective"]["tools"]["timeout_ms"],
        next.tools.timeout_ms
    );
    assert_eq!(saved["restart_required"], json!(["tools"]));
    assert_eq!(saved["warnings"], json!(["tools_restart_pending"]));
    assert_eq!(
        saved["active"]["tools"]["timeout_ms"],
        base.tools.timeout_ms
    );
    assert_eq!(
        saved["effective"]["tools"]["timeout_ms"],
        next.tools.timeout_ms
    );

    let runtime = core.runtime().unwrap();
    assert_eq!(runtime.runtime_settings().max_steps, 7);
    assert_eq!(
        runtime.prompt_settings().global.as_deref(),
        Some("harness hot prompt")
    );
    let get = core.harness_settings_get().await.unwrap();
    assert_eq!(get["effective"], saved["effective"]);
    assert_eq!(get["revision"], 1);

    let bytes = std::fs::read(owner.path()).unwrap();
    let file: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(file["version"], 1);
    assert_eq!(file["revision"], 1);
    for forbidden in [
        "provider",
        "catalog",
        "data_dir",
        "workspace_dir",
        "ingress",
        "api_key",
        "secret",
    ] {
        assert!(
            !bytes
                .windows(forbidden.len())
                .any(|w| w == forbidden.as_bytes())
        );
    }

    let reset = core.harness_settings_reset(None).await.unwrap();
    assert_eq!(reset["source"], "config");
    assert_eq!(reset["revision"], 0);
    assert_eq!(
        reset["effective"]["runtime"],
        serde_json::to_value(&base.runtime).unwrap()
    );
    assert_eq!(
        reset["effective"]["prompts"],
        serde_json::to_value(&base.prompts).unwrap()
    );
    assert_eq!(
        reset["effective"]["tools"],
        serde_json::to_value(&base.tools).unwrap()
    );
    // The live ToolHost was built from the TOML baseline in this process, so
    // resetting tools back to that baseline needs no restart.
    assert_eq!(reset["restart_required"], json!([]));
    assert_eq!(reset["warnings"], json!([]));
    assert!(!owner.path().exists());
    assert_eq!(runtime.runtime_settings().max_steps, base.runtime.max_steps);
    assert!(runtime.prompt_settings().global.is_none());
}

#[tokio::test]
async fn restart_required_tracks_the_live_toolhost_not_the_toml_baseline() {
    let live = ToolSettings {
        timeout_ms: 1_234,
        ..ToolSettings::default()
    };
    let (_dir, core, base, _owner) =
        setup_with(live.clone(), live.clone(), HarnessSource::Settings, 3, None).await;
    // Overlay-started process: effective tools equal the live ToolHost even
    // though they differ from the TOML baseline.
    let get = core.harness_settings_get().await.unwrap();
    assert_eq!(get["source"], "settings");
    assert_eq!(get["revision"], 3);
    assert_eq!(get["restart_required"], json!([]));
    assert_eq!(get["effective"]["tools"]["timeout_ms"], 1_234);

    let reset = core.harness_settings_reset(None).await.unwrap();
    assert_eq!(reset["revision"], 0);
    assert_eq!(
        reset["effective"]["tools"]["timeout_ms"],
        base.tools.timeout_ms
    );
    // Resetting an overlay-started process changes the saved value away from
    // the live ToolHost, so a restart is still required.
    assert_eq!(reset["restart_required"], json!(["tools"]));
    assert_eq!(reset["warnings"], json!(["tools_restart_pending"]));

    let saved = core
        .harness_settings_save(base.clone(), Some(0))
        .await
        .unwrap();
    assert_eq!(saved["restart_required"], json!(["tools"]));
    let mut restored = base.clone();
    restored.tools = live;
    let saved = core.harness_settings_save(restored, Some(1)).await.unwrap();
    assert_eq!(saved["restart_required"], json!([]));
    assert_eq!(saved["warnings"], json!([]));
}

#[tokio::test]
async fn only_files_accept_and_discard_retired_approval_fields() {
    let (_dir, core, base, owner) = setup().await;
    core.harness_settings_save(base, Some(0)).await.unwrap();
    assert!(owner.load().unwrap().is_some());
    let valid: Value = serde_json::from_slice(&std::fs::read(owner.path()).unwrap()).unwrap();

    for (field, value) in [
        ("ai_approval", json!(true)),
        ("auto_approve", json!(true)),
        (
            "approval_model",
            json!({"provider_id":"former-provider","model_id":"former-model"}),
        ),
    ] {
        let mut stored = valid.clone();
        stored["runtime"][field] = value;
        let bytes = serde_json::to_vec(&stored).unwrap();
        std::fs::write(owner.path(), &bytes).unwrap();
        if field == "ai_approval" {
            assert_eq!(owner.load().err().unwrap().kind(), "invalid");
        } else {
            let loaded = owner.load().unwrap().unwrap();
            assert_eq!(serde_json::to_value(loaded).unwrap(), valid);
        }
        assert_eq!(std::fs::read(owner.path()).unwrap(), bytes);

        let error = harness_save_args(json!({"settings": {
            "runtime": stored["runtime"], "prompts": stored["prompts"], "tools": stored["tools"]
        }}))
        .err()
        .expect("save RPC must reject all three approval fields");
        assert_eq!(error.data.unwrap()["code"], "unknown_field", "{field}");
    }
}

#[tokio::test]
async fn startup_file_warning_is_static_and_cleared_by_a_valid_save() {
    let (_dir, core, base, _owner) = setup_with(
        ToolSettings::default(),
        ToolSettings::default(),
        HarnessSource::Config,
        0,
        Some("settings_file_invalid".into()),
    )
    .await;
    let get = core.harness_settings_get().await.unwrap();
    assert_eq!(get["source"], "config");
    assert_eq!(get["warnings"], json!(["settings_file_invalid"]));
    let saved = core.harness_settings_save(base, Some(0)).await.unwrap();
    assert_eq!(saved["warnings"], json!([]));
}

#[tokio::test]
async fn restart_with_a_valid_overlay_clears_restart_required_and_keeps_revision() {
    let (dir, core, base, _owner) = setup().await;
    let mut next = base.clone();
    next.tools.timeout_ms = 4_321;
    next.runtime.max_requests = 44;
    let saved = core
        .harness_settings_save(next.clone(), Some(0))
        .await
        .unwrap();
    assert_eq!(saved["restart_required"], json!(["tools"]));
    assert_eq!(saved["revision"], 1);
    drop(core);

    // A new process opens the same data directory and builds ToolHost from the
    // now-valid overlay: tools are live, so restart_required must be empty.
    let data = dir.path().join("data");
    let workspace = dir.path().join("workspace");
    let owner = HarnessSettings::new(data.clone(), base.clone());
    let loaded = owner.load().unwrap().unwrap();
    assert_eq!(loaded.revision, 1);
    let effective = loaded.editable();
    let store = Storage::open(&data, &workspace).unwrap();
    let tools = Arc::new(ToolHost::new(&workspace, effective.tools.clone()).unwrap());
    let core = Core::new(store, 4);
    core.configure_harness(HarnessStartup {
        owner: owner.clone(),
        base: base.clone(),
        live_tools: effective.tools.clone(),
        effective_tools: effective.tools.clone(),
        source: HarnessSource::Settings,
        revision: loaded.revision,
        warning: None,
        read_only: read_only(),
    })
    .unwrap();
    core.configure_catalog_runtime(
        tools,
        ProviderCatalog::default(),
        effective.prompts.clone(),
        effective.runtime.clone(),
    )
    .await
    .unwrap();
    let get = core.harness_settings_get().await.unwrap();
    assert_eq!(get["source"], "settings");
    assert_eq!(get["revision"], 1);
    assert_eq!(get["restart_required"], json!([]));
    assert_eq!(get["warnings"], json!([]));
    assert_eq!(get["effective"]["tools"]["timeout_ms"], 4_321);
    assert_eq!(get["effective"]["runtime"]["max_requests"], 44);
}

#[tokio::test]
async fn harness_capabilities_are_advertised_only_when_wired() {
    let (_dir, core, _base, _owner) = setup().await;
    let info = core.business("system.info", json!({})).await.unwrap();
    let capabilities: Vec<_> = info["capabilities"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    for capability in [
        "harness.settings.get",
        "harness.settings.save",
        "harness.settings.reset",
    ] {
        assert!(capabilities.contains(&capability));
    }
    assert!(
        !capabilities.contains(&"provider.settings.credentials"),
        "credentials need the durable provider settings owner"
    );

    // A Core that never wired a harness overlay (or runtime) must not advertise
    // the settings capability, so the UI can hide the settings centre.
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let store = Storage::open(&dir.path().join("data"), &workspace).unwrap();
    let tools = Arc::new(ToolHost::new(&workspace, ToolSettings::default()).unwrap());
    let bare = Core::new(store, 1);
    let none = bare.business("system.info", json!({})).await.unwrap();
    let capabilities: Vec<_> = none["capabilities"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(
        !capabilities
            .iter()
            .any(|c| c.starts_with("harness.settings"))
    );

    bare.configure_runtime(tools, None, None, RuntimeSettings::default())
        .await
        .unwrap();
    let runtime_only = bare.business("system.info", json!({})).await.unwrap();
    let capabilities: Vec<_> = runtime_only["capabilities"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(
        !capabilities
            .iter()
            .any(|c| c.starts_with("harness.settings"))
    );
    assert!(!capabilities.contains(&"provider.settings.credentials"));
}

#[tokio::test]
async fn unsafe_executor_environment_is_rejected_before_persisting() {
    let (_dir, core, base, owner) = setup().await;
    for name in ["PYTHONPATH", "PA_PROVIDER_API_KEY", "JAVA_TOOL_OPTIONS"] {
        let mut next = base.clone();
        next.tools.executors.insert(
            "sh".into(),
            crate::tools::ExecutorSpec {
                program: "/bin/sh".into(),
                env_allowlist: vec![name.into()],
            },
        );
        let error = core.harness_settings_save(next, Some(0)).await.unwrap_err();
        assert_eq!(error.code, -32602);
        assert!(!error.message.contains(name));
        assert!(!owner.path().exists(), "rejected save must not persist");
        assert!(core.runtime().unwrap().runtime_settings().max_steps == base.runtime.max_steps);
    }
    // A rejected save never overwrites an existing valid overlay either.
    let saved = core
        .harness_settings_save(base.clone(), Some(0))
        .await
        .unwrap();
    assert_eq!(saved["revision"], 1);
    let file_before = std::fs::read(owner.path()).unwrap();
    let mut unsafe_after_save = base.clone();
    unsafe_after_save.tools.executors.insert(
        "sh".into(),
        crate::tools::ExecutorSpec {
            program: "/bin/sh".into(),
            env_allowlist: vec!["PYTHONPATH".into()],
        },
    );
    let error = core
        .harness_settings_save(unsafe_after_save, Some(1))
        .await
        .unwrap_err();
    assert_eq!(error.code, -32602);
    assert_eq!(std::fs::read(owner.path()).unwrap(), file_before);
    assert_eq!(core.harness_settings_get().await.unwrap()["revision"], 1);

    // The same shared validator rejects the ToolHost startup equivalent.
    let mut unsafe_tools = base.tools.clone();
    unsafe_tools.executors.insert(
        "sh".into(),
        crate::tools::ExecutorSpec {
            program: "/bin/sh".into(),
            env_allowlist: vec!["PYTHONPATH".into()],
        },
    );
    assert!(unsafe_tools.validate().is_err());
    assert!(ToolHost::new(&_dir.path().join("workspace"), unsafe_tools).is_err());
}

#[tokio::test]
async fn reset_also_honours_expected_revision() {
    let (_dir, core, base, owner) = setup().await;
    let mut next = base.clone();
    next.runtime.max_steps = 9;
    core.harness_settings_save(next, Some(0)).await.unwrap();
    let conflict = core.harness_settings_reset(Some(0)).await.unwrap_err();
    assert_eq!(conflict.code, wire::CONFLICT);
    assert_eq!(conflict.data.as_ref().unwrap()["current_revision"], 1);
    assert!(owner.path().exists());
    assert_eq!(core.runtime().unwrap().runtime_settings().max_steps, 9);
    let reset = core.harness_settings_reset(Some(1)).await.unwrap();
    assert_eq!(reset["revision"], 0);
    assert!(!owner.path().exists());
}

#[tokio::test]
async fn harness_get_exposes_baseline_schema_and_override_state() {
    let (_dir, core, base, _owner) = setup().await;
    let get = core.harness_settings_get().await.unwrap();
    assert_eq!(
        get["baseline"]["runtime"],
        serde_json::to_value(&base.runtime).unwrap()
    );
    assert_eq!(
        get["baseline"]["prompts"],
        serde_json::to_value(&base.prompts).unwrap()
    );
    assert_eq!(
        get["baseline"]["tools"],
        serde_json::to_value(&base.tools).unwrap()
    );
    assert_eq!(get["overridden"], json!([]));
    assert_eq!(
        get["semantics"],
        json!({
            "save": "full_replace",
            "reset": "restore_startup_baseline",
            "prompts_null": "builtin_default",
        })
    );
    let schema = &get["schema"];
    assert_eq!(schema["version"], 1);
    for field in [
        "runtime.max_steps",
        "runtime.compaction.enabled",
        "runtime.compaction.l1_preview_bytes",
        "prompts.global",
        "prompts.workspace",
        "tools.timeout_ms",
        "tools.preview_bytes",
        "tools.executors",
        "tools.executors.*.program",
        "tools.executors.*.env_allowlist",
    ] {
        assert!(schema["fields"].get(field).is_some(), "missing {field}");
    }
    for field in ["ai_approval", "auto_approve", "approval_model"] {
        assert!(get["effective"]["runtime"].get(field).is_none(), "{field}");
        assert!(
            schema["fields"].get(format!("runtime.{field}")).is_none(),
            "{field}"
        );
    }
    assert_eq!(schema["fields"]["runtime.max_steps"]["type"], "integer");
    assert_eq!(schema["fields"]["runtime.max_steps"]["min"], 0);
    assert_eq!(schema["fields"]["runtime.max_steps"]["max"], 10_000);
    assert_eq!(schema["fields"]["runtime.max_steps"]["unit"], "steps");
    assert_eq!(
        schema["fields"]["runtime.compaction.enabled"]["type"],
        "boolean"
    );
    assert_eq!(
        schema["fields"]["runtime.compaction.l2_enabled"]["type"],
        "boolean"
    );
    assert_eq!(
        schema["fields"]["prompts.global"]["null_means"],
        "builtin_default"
    );
    assert_eq!(
        schema["fields"]["prompts.workspace"]["null_means"],
        "inherit_global"
    );
    assert!(schema["cross_field"].as_array().unwrap().len() >= 2);

    let mut next = base.clone();
    next.runtime.max_steps = 7;
    let saved = core.harness_settings_save(next, Some(0)).await.unwrap();
    assert_eq!(saved["overridden"], json!(["runtime"]));
    assert_eq!(
        saved["baseline"]["runtime"],
        serde_json::to_value(&base.runtime).unwrap()
    );
    assert_eq!(saved["effective"]["runtime"]["max_steps"], 7);

    let mut next = base.clone();
    next.prompts.global = Some("explicit workspace prompt".into());
    next.tools.timeout_ms = base.tools.timeout_ms + 1;
    let saved = core.harness_settings_save(next, Some(1)).await.unwrap();
    assert_eq!(saved["overridden"], json!(["prompts", "tools"]));

    let reset = core.harness_settings_reset(Some(2)).await.unwrap();
    assert_eq!(reset["overridden"], json!([]));
    assert_eq!(reset["effective"], reset["baseline"]);

    let mut next = base.clone();
    next.runtime.compaction.l2_enabled = false;
    let revision = reset["revision"].as_u64().unwrap();
    let saved = core
        .harness_settings_save(next, Some(revision))
        .await
        .unwrap();
    assert_eq!(
        saved["effective"]["runtime"]["compaction"]["l2_enabled"],
        false
    );
    assert_eq!(saved["overridden"], json!(["runtime"]));
}

#[tokio::test]
async fn harness_reminder_thresholds_validate_persist_and_reset_to_defaults() {
    let (_dir, core, base, owner) = setup().await;
    let get = core.harness_settings_get().await.unwrap();
    let mut old = serde_json::to_value(&base).unwrap();
    let mut changed = old.clone();
    for field in ["clock_notice_enabled", "progress_reminder_enabled"] {
        assert_eq!(get["effective"]["runtime"][field], true);
        assert_eq!(
            get["schema"]["fields"][format!("runtime.{field}")]["type"],
            "boolean"
        );
        old["runtime"].as_object_mut().unwrap().remove(field);
        changed["runtime"][field] = json!(false);
    }
    for (field, default, min, max, value) in [
        ("clock_notice_interval_minutes", 30, 10, 120, 120),
        ("progress_reminder_rounds", 10, 1, 10_000, 1),
        ("progress_reminder_steps", 100, 1, 100_000, 61),
        ("progress_reminder_minutes", 30, 10, 120, 10),
    ] {
        assert_eq!(get["effective"]["runtime"][field], default);
        let schema = &get["schema"]["fields"][format!("runtime.{field}")];
        assert_eq!(schema["min"], min);
        assert_eq!(schema["max"], max);
        for bad in [min - 1, max + 1] {
            let mut invalid = serde_json::to_value(&base).unwrap();
            invalid["runtime"][field] = json!(bad);
            let invalid: EditableSettings = serde_json::from_value(invalid).unwrap();
            assert!(invalid.runtime.validate().is_err());
            let error = core
                .harness_settings_save(invalid, Some(0))
                .await
                .unwrap_err();
            assert_eq!(error.code, -32602);
            assert_eq!(
                error.data.unwrap(),
                json!({"section":"runtime","field":field,"code":"out_of_range"})
            );
        }
        old["runtime"].as_object_mut().unwrap().remove(field);
        changed["runtime"][field] = json!(value);
    }
    let old: EditableSettings = serde_json::from_value(old).unwrap();
    assert_eq!(
        serde_json::to_value(&old.runtime).unwrap(),
        get["baseline"]["runtime"]
    );
    assert!(!owner.path().exists(), "invalid settings are not persisted");
    let next = serde_json::from_value(changed.clone()).unwrap();
    let saved = core.harness_settings_save(next, Some(0)).await.unwrap();
    assert_eq!(saved["effective"]["runtime"], changed["runtime"]);
    assert_eq!(
        serde_json::to_value(core.runtime().unwrap().runtime_settings()).unwrap(),
        changed["runtime"]
    );
    assert!(owner.path().exists());
    let reset = core.harness_settings_reset(Some(1)).await.unwrap();
    assert_eq!(reset["effective"]["runtime"], get["baseline"]["runtime"]);
}

#[tokio::test]
async fn harness_save_errors_are_field_level_and_never_persist() {
    let (_dir, core, base, owner) = setup().await;

    let mut invalid = base.clone();
    invalid.runtime.max_steps = 10_001;
    let error = core
        .harness_settings_save(invalid, Some(0))
        .await
        .unwrap_err();
    assert_eq!(error.code, -32602);
    assert_eq!(
        error.data.as_ref().unwrap(),
        &json!({"section": "runtime", "field": "max_steps", "code": "out_of_range"})
    );

    let mut invalid = base.clone();
    invalid.runtime.compaction.l1_preview_bytes =
        invalid.runtime.compaction.l1_min_result_bytes + 1;
    let error = core
        .harness_settings_save(invalid, Some(0))
        .await
        .unwrap_err();
    assert_eq!(error.code, -32602);
    assert_eq!(error.data.as_ref().unwrap()["section"], "runtime");
    assert_eq!(
        error.data.as_ref().unwrap()["field"],
        "compaction.l1_preview_bytes"
    );
    assert_eq!(error.data.as_ref().unwrap()["code"], "cross_field");

    let mut invalid = base.clone();
    invalid.prompts.global = Some("x".repeat(128 * 1024 + 1));
    let error = core
        .harness_settings_save(invalid, Some(0))
        .await
        .unwrap_err();
    assert_eq!(error.code, -32602);
    assert_eq!(
        error.data.as_ref().unwrap(),
        &json!({"section": "prompts", "field": "global", "code": "too_large"})
    );

    let mut invalid = base.clone();
    invalid.tools.timeout_ms = 300_001;
    let error = core
        .harness_settings_save(invalid, Some(0))
        .await
        .unwrap_err();
    assert_eq!(error.code, -32602);
    assert_eq!(
        error.data.as_ref().unwrap(),
        &json!({"section": "tools", "field": "timeout_ms", "code": "out_of_range"})
    );

    let mut invalid = base.clone();
    invalid.tools.executors.insert(
        "sh".into(),
        crate::tools::ExecutorSpec {
            program: "/bin/sh".into(),
            env_allowlist: vec!["PYTHONPATH".into()],
        },
    );
    let error = core
        .harness_settings_save(invalid, Some(0))
        .await
        .unwrap_err();
    assert_eq!(error.code, -32602);
    assert_eq!(
        error.data.as_ref().unwrap(),
        &json!({
            "section": "tools",
            "field": "executors.*.env_allowlist",
            "code": "unsafe_environment",
        })
    );

    // Envelope errors keep only a fixed code and never echo a submitted value.
    let settings = serde_json::to_value(&base).unwrap();
    let error = harness_save_args(json!({"settings": settings, "unexpected_key": "do-not-echo"}))
        .err()
        .unwrap();
    assert_eq!(error.code, -32602);
    assert_eq!(
        error.data.as_ref().unwrap(),
        &json!({"section": "settings", "code": "unknown_field"})
    );
    assert!(!error.to_string().contains("do-not-echo"));
    let error = harness_save_args(json!({})).err().unwrap();
    assert_eq!(error.data.as_ref().unwrap()["code"], "missing_field");
    let error = harness_save_args(json!({"settings": 5})).err().unwrap();
    assert_eq!(error.data.as_ref().unwrap()["code"], "invalid_structure");

    assert!(!owner.path().exists());
}

#[tokio::test]
async fn oversized_harness_document_is_invalid_params_not_storage_error() {
    let (_dir, core, base, owner) = setup().await;
    let mut huge = base.clone();
    huge.tools.executors.insert(
        "sh".into(),
        crate::tools::ExecutorSpec {
            program: format!("/{}", "a".repeat(1_100_000)).into(),
            env_allowlist: vec![],
        },
    );
    // Field validation passes; the serialized envelope is over 1 MiB.
    assert!(huge.validate().is_ok());
    let error = core.harness_settings_save(huge, Some(0)).await.unwrap_err();
    assert_eq!(error.code, -32602);
    assert_eq!(
        error.data.as_ref().unwrap(),
        &json!({"section": "settings", "code": "oversized"})
    );
    assert!(!owner.path().exists());
}
