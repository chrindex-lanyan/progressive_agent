use super::*;
use crate::journal::ModelSelection;
use crate::providers::catalog::{
    ContextWindowSource, MaxOutputSource, ModelDefinition, ProviderCatalog, ProviderDefinition,
};
use crate::providers::registry::ProviderRegistry;
use crate::wire::{CONFLICT, NOT_READY, STORAGE_ERROR};
use std::collections::BTreeMap;

const ENDPOINT: &str = "http://127.0.0.1:9/v1";
const KEY_ENV: &str = "PA_TEST_RUNTIME_SETTINGS_KEY_MUST_NOT_BE_READ";

fn provider(id: &str, name: &str, endpoint: &str) -> ProviderDefinition {
    serde_json::from_value(json!({
        "name": name,
        "enabled": true,
        "profile": "open_ai",
        "base_url": endpoint,
        "api_key_env": KEY_ENV,
        "connect_timeout_ms": 1000,
        "idle_timeout_ms": 2000,
        "total_timeout_ms": 3000,
        "headers": {"x-client": {"value_env": "PA_TEST_HEADER_MUST_NOT_BE_READ"}},
        "proxy": null,
        "models": {
            "m": {
                "wire_model": format!("wire-{id}"),
                "label": format!("Model {id}"),
                "enabled": true,
                "context_window": 8192,
                "max_output_tokens": 1024,
                "tools": true
            }
        }
    }))
    .expect("fixture provider parses")
}

fn catalog_for(id: &str, name: &str, endpoint: &str) -> ProviderCatalog {
    ProviderCatalog {
        default: Some(ModelSelection {
            provider_id: id.into(),
            model_id: "m".into(),
        }),
        providers: std::collections::BTreeMap::from([(id.into(), provider(id, name, endpoint))]),
    }
}

fn saved_managed_key(settings: &ProviderSettings, provider_id: &str) -> std::path::PathBuf {
    let catalog = settings.load().unwrap().unwrap();
    let path = std::path::PathBuf::from(&catalog.providers[provider_id].api_key_file);
    assert!(settings.owns_managed_key(provider_id, &path));
    path
}

struct Fixture {
    _temp: tempfile::TempDir,
    runtime: Arc<RuntimeService>,
    settings: Option<ProviderSettings>,
    base: ProviderCatalog,
}

fn fixture(with_settings: bool) -> Fixture {
    fixture_with_base(with_settings, catalog_for("alpha", "Alpha", ENDPOINT))
}

fn fixture_with_base(with_settings: bool, base: ProviderCatalog) -> Fixture {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    let data = temp.path().join("data");
    let store = Arc::new(Mutex::new(Storage::open(&data, &workspace).unwrap()));
    let tools = Arc::new(ToolHost::new(&workspace, crate::tools::ToolSettings::default()).unwrap());
    let registry = Arc::new(
        ProviderRegistry::with_test_lookup(base.clone(), Arc::new(|_: &str| Some("k".into())))
            .unwrap(),
    );
    let settings = with_settings.then(|| ProviderSettings::new(&data, base.clone()));
    let (events, _) = broadcast::channel(64);
    let runtime = RuntimeService::new_with_provider_settings(
        store,
        tools,
        registry,
        settings.clone(),
        CatalogSource::Config,
        PromptSettings::default(),
        RuntimeSettings::default(),
        events,
    );
    Fixture {
        _temp: temp,
        runtime,
        settings,
        base,
    }
}

fn json_value(value: &impl serde::Serialize) -> Value {
    serde_json::to_value(value).unwrap()
}

#[tokio::test(flavor = "current_thread")]
async fn adapter_matrix_is_read_only_and_separate_from_model_declarations() {
    let without = fixture(false);
    let fixture = fixture(true);
    let before = fixture.runtime.provider_settings_get().await.unwrap();
    let matrix = before["adapter_capabilities"].clone();
    assert_eq!(matrix["version"], 1);
    assert_eq!(matrix["scope"], "adapter_implementation");
    assert_eq!(matrix["profiles"].as_array().unwrap().len(), 4);
    assert!(!matrix.to_string().contains(ENDPOINT));
    assert!(!matrix.to_string().contains(KEY_ENV));
    assert!(fixture.settings.as_ref().unwrap().load().unwrap().is_none());
    let repeated = fixture.runtime.provider_settings_get().await.unwrap();
    assert_eq!(repeated["revision"], before["revision"]);
    assert_eq!(repeated["catalog"], before["catalog"]);
    let mut catalog = fixture.base.clone();
    let model = catalog
        .providers
        .get_mut("alpha")
        .unwrap()
        .models
        .get_mut("m")
        .unwrap();
    model.wire_model = "different-model-with-vision-in-name".into();
    model.vision = true;
    fixture
        .runtime
        .provider_settings_save(catalog, None)
        .await
        .unwrap();
    let after = fixture.runtime.provider_settings_get().await.unwrap();
    assert_eq!(after["adapter_capabilities"], matrix);
    assert_eq!(
        after["catalog"]["providers"]["alpha"]["models"]["m"]["vision"],
        true
    );
    assert_eq!(
        after["catalog"]["providers"]["alpha"]["models"]["m"]["vision_enabled"],
        false
    );
    let stored = json_value(&fixture.settings.as_ref().unwrap().load().unwrap().unwrap());
    assert!(stored.get("adapter_capabilities").is_none());
    assert_eq!(
        without.runtime.provider_settings_get().await.unwrap()["adapter_capabilities"],
        matrix
    );
}

#[tokio::test(flavor = "current_thread")]
async fn plugin_manifest_refresh_updates_settings_and_live_routes_without_rewriting_models() {
    use crate::plugin_registry::{PluginRegistry, RuntimeSnapshot};
    use crate::plugin_supervisor::PluginSupervisor;
    use crate::providers::catalog::ThinkingLevelMapping;

    let mut direct = catalog_for("alpha", "Alpha", ENDPOINT);
    let alpha = direct.providers.get_mut("alpha").unwrap();
    alpha.profile = crate::providers::chat::Profile::DeepSeek;
    let model = alpha.models.get_mut("m").unwrap();
    model.thinking = true;
    model.thinking_levels = vec!["careful".into(), "max".into()];
    model.default_thinking_level = Some("careful".into());
    model.thinking_level_map.insert(
        "careful".into(),
        ThinkingLevelMapping {
            thinking: Some(true),
            reasoning_effort: Some("high".into()),
            ..Default::default()
        },
    );
    let f = fixture_with_base(true, direct.clone());
    let runtime = &f.runtime;
    let save = |catalog| runtime.provider_settings_save(catalog, None);
    let selection = f.base.default.as_ref().unwrap();
    let accepts = |level| {
        runtime
            .validate_selection_with_thinking(selection, Some(level))
            .is_ok()
    };
    let registry = Arc::new(PluginRegistry::new(f._temp.path().join("data")));
    runtime.configure_plugin_supervisor(PluginSupervisor::new(registry.clone()));
    runtime.refresh_provider_plugins();
    let bundle = f._temp.path().join("plugins");
    let dir = bundle.join("deepseek");
    std::fs::create_dir_all(&dir).unwrap();
    let install = |declaration: Value| {
        let mut manifest: Value =
            serde_json::from_str(include_str!("../../../plugins/deepseek/plugin.json")).unwrap();
        manifest["provides"]["providers"][0] = declaration;
        std::fs::write(dir.join("plugin.json"), manifest.to_string()).unwrap();
        let _ = registry.ensure_preset_plugins(Some(&bundle));
        runtime.refresh_provider_plugins();
    };

    let mut catalog = direct.clone();
    catalog.providers.get_mut("alpha").unwrap().plugin = Some("deepseek".into());
    save(catalog.clone()).await.unwrap_err();
    assert!(f.settings.as_ref().unwrap().load().unwrap().is_none());

    // Legacy manifests had search, but no explicit thinking or vision fields.
    install(json!({"id":"deepseek", "protocol":"deep_seek", "supports_web_search":true}));
    catalog.providers.get_mut("alpha").unwrap().web_search = true;
    save(catalog.clone()).await.unwrap();
    assert!(accepts("max"));
    assert_eq!(runtime.registry().search_provider(), Some("alpha"));

    let captured = runtime.registry();
    let snapshot = RuntimeSnapshot::default();
    let toggle = |method| {
        registry
            .dispatch_rpc(method, json!({"id":"deepseek"}), &snapshot)
            .unwrap();
        runtime.refresh_provider_plugins();
    };
    toggle("plugin.disable");
    let disabled = runtime.provider_settings_get().await.unwrap();
    assert_eq!(disabled["defaults"]["preset_plugins"], json!([]));
    assert_eq!(disabled["adapter_capabilities"]["plugins"], json!([]));
    assert_eq!(runtime.registry().search_provider(), None);
    assert!(!accepts("max"));
    catalog.providers.get_mut("alpha").unwrap().name = "Renamed".into();
    let mut changed = catalog.clone();
    changed
        .providers
        .get_mut("alpha")
        .unwrap()
        .models
        .get_mut("m")
        .unwrap()
        .default_thinking_level = Some("max".into());
    save(changed).await.unwrap_err();
    let receipt = save(catalog.clone()).await.unwrap();
    assert_eq!(receipt["catalog"]["providers"]["alpha"]["enabled"], false);
    assert!(receipt["catalog"]["default"].is_null());
    assert_eq!(runtime.registry().search_provider(), None);
    toggle("plugin.enable");
    assert!(accepts("max"));
    assert_eq!(runtime.registry().search_provider(), Some("alpha"));

    let model = catalog
        .providers
        .get_mut("alpha")
        .unwrap()
        .models
        .get_mut("m")
        .unwrap();
    model.default_thinking_level = Some("max".into());
    model.vision = true;
    save(catalog).await.unwrap();
    let previous = runtime.provider_settings_get().await.unwrap();
    install(json!({
        "id":"deepseek", "protocol":"deep_seek", "thinking_levels":["high"], "supports_web_search":false
    }));
    let view = runtime.provider_settings_get().await.unwrap();
    assert_eq!(view["revision"], previous["revision"]);
    assert_eq!(view["catalog"], previous["catalog"]);
    assert_eq!(view["defaults"]["preset_plugins"], json!(["deepseek"]));
    let caps = &view["adapter_capabilities"]["plugins"][0];
    assert_eq!(caps["thinking"]["efforts"], json!(["high"]));
    assert_eq!(caps["web_search"], false);
    assert_eq!(runtime.registry().search_provider(), None);
    assert!(accepts("careful"));
    assert!(!accepts("max"));
    assert_eq!(captured.search_provider(), None);
    let available = runtime.catalog_info();
    let model = &available["providers"]["alpha"]["models"]["m"];
    assert_eq!(model["enabled"], false);
    assert_eq!(model["capabilities"]["thinking_levels"], json!(["careful"]));
    assert!(model["capabilities"]["default_thinking_level"].is_null());
    assert!(available["default"].is_null());
    assert!(runtime.available_team_models().is_empty());
    let explicit = runtime
        .registry()
        .resolve_config(selection, Some("careful"))
        .unwrap();
    assert!(!explicit.capabilities.vision);
    assert_eq!(explicit.capabilities.thinking_levels, ["careful"]);
    assert!(runtime.validate_selection(selection).is_err());

    // Direct inference keeps the full adapter. Search still uses the plugin.
    save(direct.clone()).await.unwrap();
    assert!(accepts("max"));
    let before = runtime.provider_settings_get().await.unwrap();
    let mut search = direct.clone();
    search.providers.get_mut("alpha").unwrap().web_search = true;
    save(search).await.unwrap_err();
    let mapped = |effort: &str| {
        let mut plugin = direct.clone();
        let alpha = plugin.providers.get_mut("alpha").unwrap();
        alpha.plugin = Some("deepseek".into());
        let model = alpha.models.get_mut("m").unwrap();
        model.thinking_levels = vec!["careful".into()];
        let mapping = model.thinking_level_map.get_mut("careful").unwrap();
        mapping.reasoning_effort = Some(effort.into());
        plugin
    };
    save(mapped("max")).await.unwrap_err();
    assert_eq!(
        runtime.provider_settings_get().await.unwrap()["revision"],
        before["revision"]
    );
    assert!(accepts("max"));
    save(mapped("high")).await.unwrap();
    assert!(accepts("careful"));
}

#[tokio::test(flavor = "current_thread")]
async fn save_persists_then_hot_swaps_the_live_catalog() {
    let fixture = fixture(true);
    let initial = fixture.runtime.catalog_info();
    let get = fixture.runtime.provider_settings_get().await.unwrap();
    assert_eq!(get["source"], "config");
    assert_eq!(get["settings_file"], "provider-catalog.json");
    assert_eq!(get["catalog"]["providers"]["alpha"]["base_url"], ENDPOINT);

    let mut next = fixture.base.clone();
    let alpha = next.providers.get_mut("alpha").unwrap();
    alpha.name = "Edited provider".into();
    alpha.base_url = "http://127.0.0.1:10/v1".into();
    next.providers
        .insert("beta".into(), provider("beta", "Beta", ENDPOINT));
    let saved = fixture
        .runtime
        .provider_settings_save(next.clone(), None)
        .await
        .unwrap();
    assert_eq!(saved["source"], "settings");
    // The save response is the sanitized provider.catalog projection.
    assert_eq!(
        saved["catalog"]["providers"]["alpha"]["base_url"],
        "[redacted; use configured endpoint]"
    );

    // Durable publication is the editable structure, byte-identical after load.
    let settings = fixture.settings.as_ref().unwrap();
    let loaded = settings.load().unwrap().expect("saved catalog");
    assert_eq!(json_value(&loaded), json_value(&next));
    // Live registry hot-swapped.
    assert_ne!(fixture.runtime.catalog_info(), initial);
    assert_eq!(
        &fixture.runtime.catalog_info()["providers"]["beta"]["name"],
        "Beta"
    );
    let get = fixture.runtime.provider_settings_get().await.unwrap();
    assert_eq!(get["source"], "settings");
    assert_eq!(
        get["catalog"]["providers"]["alpha"]["base_url"],
        "http://127.0.0.1:10/v1"
    );
    // Editing never leaks a credential: only the variable name is present.
    let text = get.to_string();
    assert!(text.contains(KEY_ENV));
    assert!(!text.contains("\"api_key\""));
    assert!(!text.contains("\"token\""));
}

#[tokio::test(flavor = "current_thread")]
async fn ui_shaped_save_preserves_unchanged_fallbacks_and_declares_changed_numbers() {
    let base: ProviderCatalog = toml::from_str(&format!(
        r#"
[default]
provider_id = "alpha"
model_id = "m"
[providers.alpha]
name = "Alpha"
profile = "open_ai"
base_url = "{ENDPOINT}"
api_key_env = "{KEY_ENV}"
connect_timeout_ms = 1000
idle_timeout_ms = 2000
total_timeout_ms = 3000
[providers.alpha.models.m]
wire_model = "wire-alpha"
label = "Model alpha"
"#
    ))
    .unwrap();
    let fixture = fixture_with_base(true, base);
    let initial = fixture
        .base
        .resolve(fixture.base.default.as_ref().unwrap())
        .unwrap()
        .capabilities;
    assert_eq!(
        initial.context_window_source,
        ContextWindowSource::DefaultFallback
    );
    assert_eq!(initial.max_output_source, MaxOutputSource::DefaultFallback);

    // provider.settings.get and the UI both carry full numeric values, but no
    // internal provenance fields. An unrelated edit must not promote them.
    let get = fixture.runtime.provider_settings_get().await.unwrap();
    assert_eq!(
        get["defaults"]["automatic_output_models"]["alpha"],
        json!(["m"])
    );
    let mut ui_payload = get["catalog"].clone();
    let model = &mut ui_payload["providers"]["alpha"]["models"]["m"];
    assert_eq!(model["context_window"], 1_000_000);
    assert_eq!(model["max_output_tokens"], 128_000);
    assert!(model.get("context_window_source").is_none());
    assert!(model.get("max_output_source").is_none());
    ui_payload["providers"]["alpha"]["name"] = json!("Unrelated edit");
    let replacement: ProviderCatalog = serde_json::from_value(ui_payload.clone()).unwrap();
    fixture
        .runtime
        .provider_settings_save(replacement, None)
        .await
        .unwrap();

    let settings = fixture.settings.as_ref().unwrap();
    let raw_overlay: Value =
        serde_json::from_str(&std::fs::read_to_string(settings.path()).unwrap()).unwrap();
    let stored_model = &raw_overlay["providers"]["alpha"]["models"]["m"];
    assert!(stored_model.get("context_window").is_none());
    assert!(stored_model.get("max_output_tokens").is_none());
    let reloaded = settings.load().unwrap().unwrap();
    let capabilities = reloaded
        .resolve(reloaded.default.as_ref().unwrap())
        .unwrap()
        .capabilities;
    assert_eq!(capabilities.context_window, 1_000_000);
    assert_eq!(capabilities.max_output_tokens, 128_000);
    assert_eq!(
        capabilities.context_window_source,
        ContextWindowSource::DefaultFallback
    );
    assert_eq!(
        capabilities.max_output_source,
        MaxOutputSource::DefaultFallback
    );

    // The same UI shape with actual numeric edits is a declaration and remains
    // so after overlay reload.
    let changed_model = &mut ui_payload["providers"]["alpha"]["models"]["m"];
    changed_model["context_window"] = json!(1_000_001);
    changed_model["max_output_tokens"] = json!(128_001);
    let changed: ProviderCatalog = serde_json::from_value(ui_payload).unwrap();
    fixture
        .runtime
        .provider_settings_save(changed, None)
        .await
        .unwrap();
    let reloaded = settings.load().unwrap().unwrap();
    let capabilities = reloaded
        .resolve(reloaded.default.as_ref().unwrap())
        .unwrap()
        .capabilities;
    assert_eq!(capabilities.context_window, 1_000_001);
    assert_eq!(capabilities.max_output_tokens, 128_001);
    assert_eq!(
        capabilities.context_window_source,
        ContextWindowSource::Declared
    );
    assert_eq!(capabilities.max_output_source, MaxOutputSource::Declared);
}

#[tokio::test(flavor = "current_thread")]
async fn editor_preserves_automatic_output_and_checks_only_new_or_changed_budgets() {
    let mut catalog = json_value(&catalog_for("alpha", "Alpha", ENDPOINT));
    let model = &mut catalog["providers"]["alpha"]["models"]["m"];
    model["context_window"] = json!(65_536);
    // An old, explicitly declared ceiling matching the default must stay explicit.
    model["max_output_tokens"] = json!(128_000);
    let fixture = fixture_with_base(true, serde_json::from_value(catalog.clone()).unwrap());
    let runtime = &fixture.runtime;
    let settings = fixture.settings.as_ref().unwrap();
    catalog["providers"]["alpha"]["name"] = json!("Renamed");
    catalog["providers"]["alpha"]["models"]["small"] = json!({
        "wire_model": "small", "context_window": 65_536, "output_tokens": null,
    });
    runtime
        .provider_settings_save(serde_json::from_value(catalog.clone()).unwrap(), None)
        .await
        .unwrap();
    let get = runtime.provider_settings_get().await.unwrap();
    assert_eq!(
        get["defaults"]["automatic_output_models"]["alpha"],
        json!(["small"])
    );
    let reloaded = settings.load().unwrap().unwrap();
    let models = &reloaded.providers["alpha"].models;
    assert_eq!(models["m"].max_output_source, MaxOutputSource::Declared);
    assert_eq!(models["m"].output_reserve(), 128_000);
    assert_eq!(
        models["small"].max_output_source,
        MaxOutputSource::DefaultFallback
    );
    assert_eq!(models["small"].output_reserve(), 16_384);

    let request = |catalog: &Value| {
        serde_json::from_value(json!({"catalog": catalog, "explicit_output_limits":true})).unwrap()
    };
    // The full 256-token margin must still leave input space.
    let small = &mut catalog["providers"]["alpha"]["models"]["small"];
    small["max_output_tokens"] = json!(128_000);
    small["output_tokens"] = json!(65_280);
    let error = runtime
        .provider_settings_save_request(request(&catalog))
        .await
        .unwrap_err();
    assert_eq!(error.data.unwrap()["code"], "model_input_budget_exhausted");
    assert_eq!(
        settings.revision().unwrap(),
        get["revision"].as_str().unwrap()
    );
    catalog["providers"]["alpha"]["models"]["small"]["output_tokens"] = json!(8192);
    runtime
        .provider_settings_save_request(request(&catalog))
        .await
        .unwrap();
    let reloaded = settings.load().unwrap().unwrap();
    let small = &reloaded.providers["alpha"].models["small"];
    assert_eq!(small.output_reserve(), 8192);
    // This explicit value equals the previous fallback, but must stay declared.
    assert_eq!(small.max_output_tokens, 128_000);
    assert_eq!(small.max_output_source, MaxOutputSource::Declared);
    let get = runtime.provider_settings_get().await.unwrap();
    assert_eq!(get["defaults"]["automatic_output_models"], json!({}));
}

#[tokio::test(flavor = "current_thread")]
async fn rejected_catalog_never_reaches_file_or_live_registry() {
    let fixture = fixture(true);
    let settings = fixture.settings.as_ref().unwrap();
    let initial = fixture.runtime.catalog_info();

    let mut invalid_url = fixture.base.clone();
    invalid_url.providers.get_mut("alpha").unwrap().base_url = "file:///etc/passwd".into();
    let error = fixture
        .runtime
        .provider_settings_save(invalid_url, None)
        .await
        .unwrap_err();
    assert_eq!(error.code, CONFLICT);
    assert!(!settings.path().exists());

    let mut invalid_id = fixture.base.clone();
    invalid_id
        .providers
        .insert("bad id".into(), provider("bad", "Bad", ENDPOINT));
    assert_eq!(
        fixture
            .runtime
            .provider_settings_save(invalid_id, None)
            .await
            .unwrap_err()
            .code,
        CONFLICT
    );
    assert!(!settings.path().exists());
    assert_eq!(fixture.runtime.catalog_info(), initial);
    assert_eq!(
        fixture.runtime.provider_settings_get().await.unwrap()["source"],
        "config"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn reset_removes_the_overlay_and_restores_the_base_catalog() {
    let fixture = fixture(true);
    let base = fixture.runtime.catalog_info();
    let next = catalog_for("gamma", "Gamma", ENDPOINT);
    fixture
        .runtime
        .provider_settings_save(next, None)
        .await
        .unwrap();
    assert!(fixture.settings.as_ref().unwrap().path().is_file());

    let reset = fixture.runtime.provider_settings_reset(None).await.unwrap();
    assert_eq!(reset["source"], "config");
    assert_eq!(reset["catalog"], base);
    assert!(!fixture.settings.as_ref().unwrap().path().exists());
    assert_eq!(fixture.runtime.catalog_info(), base);
    // Idempotent second reset.
    assert_eq!(
        fixture.runtime.provider_settings_reset(None).await.unwrap()["source"],
        "config"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn frozen_model_binding_is_not_rewritten_by_a_swap() {
    let fixture = fixture(true);
    let selection = ModelSelection {
        provider_id: "alpha".into(),
        model_id: "m".into(),
    };
    let session = {
        let mut store = fixture.runtime.store.lock().unwrap();
        store
            .create_session_with_selection(
                Uuid::new_v4(),
                "frozen binding",
                Some(selection.clone()),
            )
            .unwrap()
            .id
    };
    let bound = fixture.runtime.bind_session_model(session).await.unwrap();
    assert_eq!(bound.selection, selection);
    assert_eq!(bound.config.model, "wire-alpha");

    // Remove the provider while the already-bound model remains usable.
    fixture
        .runtime
        .provider_settings_save(catalog_for("gamma", "Gamma", ENDPOINT), None)
        .await
        .unwrap();
    assert_eq!(bound.config.model, "wire-alpha");
    assert_eq!(bound.capabilities.context_window, 8192);
    // New resolutions of the removed selection fail closed; the durable
    // selection is untouched.
    assert!(fixture.runtime.validate_selection(&selection).is_err());
    assert!(fixture.runtime.bind_session_model(session).await.is_err());
    assert_eq!(
        fixture.runtime.default_selection().unwrap().provider_id,
        "gamma"
    );
    let metadata = fixture
        .runtime
        .db(move |store| store.session_metadata(session))
        .await
        .unwrap();
    assert_eq!(metadata.selection, Some(selection));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_saves_leave_file_and_registry_consistent() {
    let fixture = fixture(true);
    let mut handles = Vec::new();
    for index in 0..8u16 {
        let runtime = fixture.runtime.clone();
        handles.push(tokio::spawn(async move {
            let catalog = catalog_for(
                "alpha",
                &format!("Edited {index}"),
                &format!("http://127.0.0.1:{}/v1", 100 + index),
            );
            runtime.provider_settings_save(catalog, None).await.unwrap();
        }));
    }
    for handle in handles {
        handle.await.unwrap();
    }
    let file = fixture.settings.as_ref().unwrap().load().unwrap().unwrap();
    let live = fixture.runtime.registry();
    assert_eq!(json_value(&file), json_value(live.catalog()));
    assert_eq!(
        fixture.runtime.provider_settings_get().await.unwrap()["source"],
        "settings"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn settings_surface_without_an_overlay_refuses_mutation() {
    let fixture = fixture(false);
    let get = fixture.runtime.provider_settings_get().await.unwrap();
    assert_eq!(get["source"], "config");
    assert_eq!(get["catalog"]["providers"]["alpha"]["name"], "Alpha");
    let error = fixture
        .runtime
        .provider_settings_save(catalog_for("beta", "Beta", ENDPOINT), None)
        .await
        .unwrap_err();
    assert_eq!(error.code, NOT_READY);
    assert_eq!(
        fixture
            .runtime
            .provider_settings_reset(None)
            .await
            .unwrap_err()
            .code,
        NOT_READY
    );
}

// Keep the fixture model type exercised so a future catalog change breaks the
// test at compile time instead of silently serializing defaults.
#[test]
fn fixture_models_are_explicit() {
    let catalog = catalog_for("alpha", "Alpha", ENDPOINT);
    let model: &ModelDefinition = &catalog.providers["alpha"].models["m"];
    assert_eq!(model.wire_model, "wire-alpha");
    assert!(model.tools && model.enabled);
}

#[tokio::test(flavor = "current_thread")]
async fn provider_revision_is_content_addressed_and_cas_guarded() {
    let fixture = fixture(true);
    let initial = fixture.runtime.provider_settings_get().await.unwrap();
    let initial_revision = initial["revision"].as_str().unwrap().to_owned();
    assert!(initial_revision.starts_with("config:"));
    assert_eq!(initial_revision.len(), "config:".len() + 64);
    assert_eq!(
        fixture.runtime.provider_settings_get().await.unwrap()["revision"]
            .as_str()
            .unwrap(),
        initial_revision
    );
    let owner = fixture.settings.as_ref().unwrap();
    assert_eq!(owner.config_revision().unwrap(), initial_revision);

    let mut next = fixture.base.clone();
    next.providers.get_mut("alpha").unwrap().name = "Edited provider".into();
    let stale = fixture
        .runtime
        .provider_settings_save(next.clone(), Some("config:stale".into()))
        .await
        .unwrap_err();
    assert_eq!(stale.code, CONFLICT);
    assert_eq!(
        stale.data.as_ref().unwrap()["code"],
        "provider_settings_revision_mismatch"
    );
    assert_eq!(
        stale.data.as_ref().unwrap()["current_revision"],
        json!(initial_revision)
    );
    assert!(!owner.path().exists());
    assert_eq!(
        fixture.runtime.catalog_info()["providers"]["alpha"]["name"],
        "Alpha"
    );

    let saved = fixture
        .runtime
        .provider_settings_save(next.clone(), Some(initial_revision.clone()))
        .await
        .unwrap();
    let saved_revision = saved["revision"].as_str().unwrap().to_owned();
    assert_eq!(saved_revision.len(), 64);
    assert!(!saved_revision.starts_with("config:"));
    assert_eq!(
        fixture.runtime.provider_settings_get().await.unwrap()["revision"]
            .as_str()
            .unwrap(),
        saved_revision
    );
    // The revision is the digest of the exact persisted bytes and survives a
    // fresh reader process pointing at the same data directory.
    assert_eq!(owner.revision().unwrap(), saved_revision);
    let reopened = ProviderSettings::new(
        owner.path().parent().unwrap().to_path_buf(),
        fixture.base.clone(),
    );
    assert_eq!(reopened.revision().unwrap(), saved_revision);

    // A stale save cannot replace the newly installed catalog.
    let stale = fixture
        .runtime
        .provider_settings_save(fixture.base.clone(), Some(initial_revision.clone()))
        .await
        .unwrap_err();
    assert_eq!(stale.code, CONFLICT);
    assert_eq!(
        stale.data.as_ref().unwrap()["current_revision"],
        json!(saved_revision)
    );
    assert_eq!(
        fixture.runtime.provider_settings_get().await.unwrap()["catalog"]["providers"]["alpha"]["name"],
        "Edited provider"
    );

    // Omitting expected_revision keeps the historical last-write-wins behavior.
    let latest = fixture
        .runtime
        .provider_settings_save(fixture.base.clone(), None)
        .await
        .unwrap();
    assert_eq!(latest["source"], "settings");
    assert_ne!(latest["revision"].as_str().unwrap(), saved_revision);

    // Reset is CAS-guarded with the same comparison and data shape.
    let reset_conflict = fixture
        .runtime
        .provider_settings_reset(Some(initial_revision.clone()))
        .await
        .unwrap_err();
    assert_eq!(reset_conflict.code, CONFLICT);
    assert_eq!(
        reset_conflict.data.as_ref().unwrap()["current_revision"],
        latest["revision"]
    );
    assert!(owner.path().exists());
    let latest_revision = latest["revision"].as_str().unwrap().to_owned();
    let reset = fixture
        .runtime
        .provider_settings_reset(Some(latest_revision))
        .await
        .unwrap();
    assert_eq!(reset["source"], "config");
    assert_eq!(reset["revision"], json!(initial_revision.clone()));
    assert!(!owner.path().exists());
    assert_eq!(
        fixture.runtime.catalog_info()["providers"]["alpha"]["name"],
        "Alpha"
    );
    // Idempotent second reset at the baseline revision.
    let again = fixture
        .runtime
        .provider_settings_reset(Some(initial_revision))
        .await
        .unwrap();
    assert_eq!(again["source"], "config");
    assert_eq!(again["revision"], reset["revision"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sixteen_concurrent_cas_saves_have_exactly_one_winner() {
    let fixture = fixture(true);
    let runtime = fixture.runtime.clone();
    let initial_revision = runtime.provider_settings_get().await.unwrap()["revision"]
        .as_str()
        .unwrap()
        .to_owned();
    let mut set = tokio::task::JoinSet::new();
    for index in 0..16u32 {
        let runtime = runtime.clone();
        let expected = initial_revision.clone();
        set.spawn(async move {
            runtime
                .provider_settings_save(
                    catalog_for(&format!("p{index}"), &format!("Provider {index}"), ENDPOINT),
                    Some(expected),
                )
                .await
        });
    }
    let mut winners = Vec::new();
    let mut conflicts = Vec::new();
    while let Some(result) = set.join_next().await {
        match result.unwrap() {
            Ok(value) => winners.push(value),
            Err(error) => conflicts.push(error),
        }
    }
    assert_eq!(winners.len(), 1);
    assert_eq!(conflicts.len(), 15);
    for conflict in &conflicts {
        assert_eq!(conflict.code, CONFLICT);
        assert_eq!(
            conflict.data.as_ref().unwrap()["code"],
            "provider_settings_revision_mismatch"
        );
        assert_eq!(
            conflict.data.as_ref().unwrap()["current_revision"],
            winners[0]["revision"]
        );
    }
    let live = runtime.provider_settings_get().await.unwrap();
    assert_eq!(live["revision"], winners[0]["revision"]);
    assert_eq!(live["source"], "settings");
    let providers = live["catalog"]["providers"].as_object().unwrap();
    let expected_provider = winners[0]["catalog"]["providers"]
        .as_object()
        .unwrap()
        .keys()
        .next()
        .unwrap()
        .clone();
    assert_eq!(providers.len(), 1);
    assert!(providers.contains_key(&expected_provider));
    assert_eq!(
        fixture.settings.as_ref().unwrap().revision().unwrap(),
        winners[0]["revision"]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn interleaved_save_and_reset_never_split_file_and_registry() {
    let fixture = fixture(true);
    let runtime = fixture.runtime.clone();
    let owner = fixture.settings.as_ref().unwrap().clone();
    let mut set = tokio::task::JoinSet::new();
    for index in 0..8u32 {
        let runtime = runtime.clone();
        set.spawn(async move {
            if index % 2 == 0 {
                runtime
                    .provider_settings_save(
                        catalog_for(&format!("s{index}"), &format!("Provider {index}"), ENDPOINT),
                        None,
                    )
                    .await
                    .map(|_| "save")
            } else {
                runtime.provider_settings_reset(None).await.map(|_| "reset")
            }
        });
    }
    while let Some(result) = set.join_next().await {
        assert!(result.unwrap().is_ok());
    }
    let live = runtime.provider_settings_get().await.unwrap();
    let file_exists = owner.path().exists();
    assert_eq!(live["source"] == "settings", file_exists);
    if file_exists {
        assert_eq!(
            live["revision"].as_str().unwrap(),
            owner.revision().unwrap()
        );
        assert_eq!(live["catalog"]["providers"].as_object().unwrap().len(), 1);
    } else {
        assert_eq!(
            live["revision"].as_str().unwrap(),
            owner.config_revision().unwrap()
        );
        assert_eq!(live["catalog"]["providers"]["alpha"]["name"], "Alpha");
    }
}

#[tokio::test(flavor = "current_thread")]
async fn provider_get_reports_static_file_warnings_and_credential_state() {
    use std::os::unix::fs::PermissionsExt;
    let fixture = fixture(true);
    let owner = fixture.settings.as_ref().unwrap();
    let initial = fixture.runtime.provider_settings_get().await.unwrap();
    assert_eq!(initial["warnings"], json!([]));
    assert_eq!(initial["credential_state"]["alpha"], "missing");
    assert_eq!(
        initial["revision"].as_str().unwrap(),
        owner.revision().unwrap()
    );

    let temp = tempfile::tempdir().unwrap();
    let configured_key = temp.path().join("configured.key");
    std::fs::write(&configured_key, b"not-a-real-secret").unwrap();
    std::fs::set_permissions(&configured_key, std::fs::Permissions::from_mode(0o600)).unwrap();
    let missing_key = temp.path().join("missing.key");
    let insecure_key = temp.path().join("insecure.key");
    std::fs::write(&insecure_key, b"not-a-real-secret").unwrap();
    std::fs::set_permissions(&insecure_key, std::fs::Permissions::from_mode(0o644)).unwrap();
    let readonly_key = temp.path().join("readonly.key");
    std::fs::write(&readonly_key, b"not-a-real-secret").unwrap();
    std::fs::set_permissions(&readonly_key, std::fs::Permissions::from_mode(0o400)).unwrap();
    let oversized_key = temp.path().join("oversized.key");
    std::fs::write(&oversized_key, vec![b'x'; 8193]).unwrap();
    std::fs::set_permissions(&oversized_key, std::fs::Permissions::from_mode(0o600)).unwrap();

    let mut catalog = fixture.base.clone();
    let alpha = catalog.providers.get_mut("alpha").unwrap();
    alpha.api_key_env = "PA_TEST_TASK19_DEFINITELY_UNSET_KEY".into();
    let mut configured = provider("configured_file", "Configured file", ENDPOINT);
    configured.api_key_env.clear();
    configured.api_key_file = configured_key.to_str().unwrap().into();
    catalog
        .providers
        .insert("configured_file".into(), configured);
    let mut missing = provider("missing_file", "Missing file", ENDPOINT);
    missing.api_key_env.clear();
    missing.api_key_file = missing_key.to_str().unwrap().into();
    catalog.providers.insert("missing_file".into(), missing);
    let mut insecure = provider("insecure_file", "Insecure file", ENDPOINT);
    insecure.api_key_env.clear();
    insecure.api_key_file = insecure_key.to_str().unwrap().into();
    catalog.providers.insert("insecure_file".into(), insecure);
    let mut readonly = provider("readonly_file", "Read-only file", ENDPOINT);
    readonly.api_key_env.clear();
    readonly.api_key_file = readonly_key.to_str().unwrap().into();
    catalog.providers.insert("readonly_file".into(), readonly);
    let mut oversized = provider("oversized_file", "Oversized file", ENDPOINT);
    oversized.api_key_env.clear();
    oversized.api_key_file = oversized_key.to_str().unwrap().into();
    catalog.providers.insert("oversized_file".into(), oversized);
    let mut unreferenced = provider("no_reference", "No reference", ENDPOINT);
    unreferenced.api_key_env.clear();
    unreferenced.api_key_file.clear();
    catalog
        .providers
        .insert("no_reference".into(), unreferenced);
    fixture
        .runtime
        .provider_settings_save(catalog.clone(), None)
        .await
        .unwrap();

    let get = fixture.runtime.provider_settings_get().await.unwrap();
    assert_eq!(get["warnings"], json!([]));
    assert_eq!(get["credential_state"]["alpha"], "missing");
    assert_eq!(get["credential_state"]["configured_file"], "configured");
    assert_eq!(get["credential_state"]["missing_file"], "missing");
    assert_eq!(get["credential_state"]["insecure_file"], "unreadable");
    assert_eq!(get["credential_state"]["readonly_file"], "unreadable");
    assert_eq!(get["credential_state"]["oversized_file"], "unreadable");
    assert_eq!(get["credential_state"]["no_reference"], "not_referenced");
    let serialized = get.to_string();
    assert!(!serialized.contains("not-a-real-secret"));

    std::fs::write(owner.path(), b"{ not json").unwrap();
    std::fs::set_permissions(owner.path(), std::fs::Permissions::from_mode(0o600)).unwrap();
    let invalid = fixture.runtime.provider_settings_get().await.unwrap();
    assert_eq!(
        invalid["warnings"],
        json!(["provider_settings_file_invalid"])
    );

    std::fs::write(owner.path(), serde_json::to_vec(&catalog).unwrap()).unwrap();
    std::fs::set_permissions(owner.path(), std::fs::Permissions::from_mode(0o644)).unwrap();
    let insecure = fixture.runtime.provider_settings_get().await.unwrap();
    assert_eq!(
        insecure["warnings"],
        json!(["provider_settings_file_insecure"])
    );

    let oversized = std::fs::OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(owner.path())
        .unwrap();
    oversized.set_len(4 * 1024 * 1024 + 1).unwrap();
    drop(oversized);
    std::fs::set_permissions(owner.path(), std::fs::Permissions::from_mode(0o600)).unwrap();
    let oversized = fixture.runtime.provider_settings_get().await.unwrap();
    assert_eq!(
        oversized["warnings"],
        json!(["provider_settings_file_oversized"])
    );

    fixture
        .runtime
        .provider_settings_save(catalog, None)
        .await
        .unwrap();
    assert_eq!(
        fixture.runtime.provider_settings_get().await.unwrap()["warnings"],
        json!([])
    );
}

#[tokio::test(flavor = "current_thread")]
async fn provider_save_rejects_an_unrunnable_default_but_accepts_empty_or_disabled() {
    let fixture = fixture(true);
    let owner = fixture.settings.as_ref().unwrap();

    let mut unknown = fixture.base.clone();
    unknown.default = Some(ModelSelection {
        provider_id: "absent".into(),
        model_id: "m".into(),
    });
    let error = fixture
        .runtime
        .provider_settings_save(unknown, None)
        .await
        .unwrap_err();
    assert_eq!(error.code, CONFLICT);
    assert_eq!(error.data.as_ref().unwrap()["code"], "unknown_provider");
    assert!(!owner.path().exists());

    let mut disabled_provider = fixture.base.clone();
    disabled_provider
        .providers
        .get_mut("alpha")
        .unwrap()
        .enabled = false;
    let error = fixture
        .runtime
        .provider_settings_save(disabled_provider, None)
        .await
        .unwrap_err();
    assert_eq!(error.code, CONFLICT);
    assert_eq!(error.data.as_ref().unwrap()["code"], "selection_disabled");
    assert!(!owner.path().exists());

    let mut disabled_model = fixture.base.clone();
    disabled_model
        .providers
        .get_mut("alpha")
        .unwrap()
        .models
        .get_mut("m")
        .unwrap()
        .enabled = false;
    let error = fixture
        .runtime
        .provider_settings_save(disabled_model, None)
        .await
        .unwrap_err();
    assert_eq!(error.code, CONFLICT);
    assert_eq!(error.data.as_ref().unwrap()["code"], "selection_disabled");
    assert!(!owner.path().exists());

    // An empty catalog is allowed only when it declares no default.
    let empty = ProviderCatalog {
        default: None,
        providers: Default::default(),
    };
    let saved = fixture
        .runtime
        .provider_settings_save(empty, None)
        .await
        .unwrap();
    assert_eq!(saved["source"], "settings");
    let get = fixture.runtime.provider_settings_get().await.unwrap();
    assert!(get["catalog"]["providers"].as_object().unwrap().is_empty());
    assert!(get["credential_state"].as_object().unwrap().is_empty());

    // Fully disabled catalogs are saveable as long as default is absent.
    fixture.runtime.provider_settings_reset(None).await.unwrap();
    let mut all_disabled = fixture.base.clone();
    all_disabled.default = None;
    all_disabled.providers.get_mut("alpha").unwrap().enabled = false;
    let saved = fixture
        .runtime
        .provider_settings_save(all_disabled, None)
        .await
        .unwrap();
    assert_eq!(saved["source"], "settings");
    assert!(fixture.runtime.provider_settings_get().await.unwrap()["catalog"]["default"].is_null());
}

#[tokio::test(flavor = "current_thread")]
async fn direct_credentials_are_private_write_only_and_clearable() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let fixture = fixture(true);
    let settings = fixture.settings.as_ref().unwrap();
    let key = "  sk-direct-credential-value  ";
    let catalog = fixture.base.clone();
    assert!(!catalog.providers["alpha"].api_key_env.is_empty());
    let saved = fixture
        .runtime
        .provider_settings_save_credentials(
            catalog.clone(),
            None,
            std::collections::BTreeMap::from([("alpha".into(), key.to_owned())]),
            Vec::new(),
        )
        .await
        .unwrap();
    let managed = saved_managed_key(settings, "alpha");
    assert_eq!(saved["credentials_supported"], true);
    assert_eq!(
        managed.file_name().unwrap().to_str().unwrap().len(),
        64 + 1 + 36 + ".key".len()
    );
    let metadata = std::fs::symlink_metadata(&managed).unwrap();
    assert_eq!(metadata.permissions().mode() & 0o777, 0o600);
    assert_eq!(metadata.nlink(), 1);
    let directory = managed.parent().unwrap();
    assert_eq!(
        std::fs::metadata(directory).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(std::fs::read_to_string(&managed).unwrap(), key.trim());

    // Neither the save response nor the catalog JSON carries the value or the
    // managed path; only the persistent catalog references the path.
    let saved_text = saved.to_string();
    assert!(!saved_text.contains(key.trim()));
    assert!(!saved_text.contains(managed.to_str().unwrap()));
    let loaded = settings.load().unwrap().expect("catalog");
    assert_eq!(
        loaded.providers["alpha"].api_key_file,
        managed.to_str().unwrap()
    );
    assert!(
        loaded.providers["alpha"].api_key_env.is_empty(),
        "direct key must not be shadowed by an ENV reference"
    );
    let catalog_text = std::fs::read_to_string(settings.path()).unwrap();
    assert!(!catalog_text.contains(key.trim()));
    assert!(catalog_text.contains(managed.to_str().unwrap()));
    let get = fixture.runtime.provider_settings_get().await.unwrap();
    assert_eq!(get["credentials_supported"], true);
    assert_eq!(get["credential_state"]["alpha"], "configured");
    assert!(!get.to_string().contains(key.trim()));

    // Clearing removes only the managed file and clears the reference.
    let revision = get["revision"].as_str().unwrap().to_owned();
    let mut cleared = loaded.clone();
    fixture
        .runtime
        .provider_settings_save_credentials(
            std::mem::take(&mut cleared),
            Some(revision.clone()),
            std::collections::BTreeMap::new(),
            vec!["alpha".into()],
        )
        .await
        .unwrap();
    assert!(!managed.exists());
    let loaded = settings.load().unwrap().unwrap();
    assert!(loaded.providers["alpha"].api_key_file.is_empty());

    // An external file is never deleted; clear only removes its reference.
    let external = fixture._temp.path().join("external.key");
    std::fs::write(&external, "external-secret").unwrap();
    std::fs::set_permissions(&external, std::fs::Permissions::from_mode(0o600)).unwrap();
    let mut external_catalog = fixture.base.clone();
    let alpha = external_catalog.providers.get_mut("alpha").unwrap();
    alpha.api_key_env.clear();
    alpha.api_key_file = external.to_str().unwrap().into();
    fixture
        .runtime
        .provider_settings_save(external_catalog.clone(), None)
        .await
        .unwrap();
    let get = fixture.runtime.provider_settings_get().await.unwrap();
    let revision = get["revision"].as_str().unwrap().to_owned();
    fixture
        .runtime
        .provider_settings_save_credentials(
            external_catalog,
            Some(revision),
            std::collections::BTreeMap::new(),
            vec!["alpha".into()],
        )
        .await
        .unwrap();
    assert!(external.exists());
    assert!(
        settings.load().unwrap().unwrap().providers["alpha"]
            .api_key_file
            .is_empty()
    );
}

#[tokio::test(flavor = "current_thread")]
async fn credential_protection_rejects_hot_settings_overlap_before_durable_write() {
    let f = fixture(true);
    let original = f.runtime.provider_settings_get().await.unwrap();
    let mut candidate = f.base.clone();
    let unsafe_path = f._temp.path().join("workspace/ordinary-fixture");
    candidate.providers.get_mut("alpha").unwrap().api_key_file =
        unsafe_path.to_str().unwrap().into();
    let error = f
        .runtime
        .provider_settings_save_credentials(
            candidate,
            Some(original["revision"].as_str().unwrap().into()),
            BTreeMap::new(),
            Vec::new(),
        )
        .await
        .unwrap_err();
    assert_eq!(
        error.data.unwrap()["code"],
        "credential_reference_overlaps_exposed_path"
    );
    assert!(f.settings.as_ref().unwrap().load().unwrap().is_none());
    assert_eq!(f.runtime.provider_settings_get().await.unwrap(), original);
}

#[tokio::test(flavor = "current_thread")]
async fn credential_protection_rejects_reset_to_a_retargeted_base_reference() {
    let external = tempfile::tempdir().unwrap();
    let original = external.path().join("ordinary-fixture");
    let alias = external.path().join("alias");
    std::fs::write(&original, "ordinary fixture").unwrap();
    std::os::unix::fs::symlink(&original, &alias).unwrap();
    let mut base = catalog_for("alpha", "Alpha", ENDPOINT);
    base.providers.get_mut("alpha").unwrap().api_key_file = alias.to_str().unwrap().into();
    let f = fixture_with_base(true, base);
    let mut candidate = f.base.clone();
    candidate
        .providers
        .get_mut("alpha")
        .unwrap()
        .api_key_file
        .clear();
    let saved = f
        .runtime
        .provider_settings_save(candidate, None)
        .await
        .unwrap();
    let target = f._temp.path().join("workspace/ordinary-fixture");
    std::fs::write(&target, "ordinary fixture").unwrap();
    std::fs::remove_file(&alias).unwrap();
    std::os::unix::fs::symlink(&target, &alias).unwrap();
    let error = f
        .runtime
        .provider_settings_reset(Some(saved["revision"].as_str().unwrap().into()))
        .await
        .unwrap_err();
    assert_eq!(
        error.data.unwrap()["code"],
        "credential_reference_overlaps_exposed_path"
    );
    assert!(f.settings.as_ref().unwrap().load().unwrap().is_some());
    assert_eq!(
        f.runtime.provider_settings_get().await.unwrap()["revision"],
        saved["revision"]
    );
}

#[tokio::test(flavor = "current_thread")]
async fn invalid_credentials_never_write_or_replace_the_catalog() {
    let fixture = fixture(true);
    let settings = fixture.settings.as_ref().unwrap();
    let keys_directory = settings
        .managed_key_path("alpha")
        .parent()
        .unwrap()
        .to_path_buf();
    let mut catalog = fixture.base.clone();
    catalog
        .providers
        .get_mut("alpha")
        .unwrap()
        .api_key_env
        .clear();
    let overlay_before = settings.path().exists();

    let stale = fixture
        .runtime
        .provider_settings_save_credentials(
            catalog.clone(),
            Some("config:stale".into()),
            std::collections::BTreeMap::from([("alpha".into(), "stale-key".into())]),
            Vec::new(),
        )
        .await
        .unwrap_err();
    assert_eq!(stale.code, CONFLICT);
    assert!(!keys_directory.exists());

    for key in [
        String::new(),
        "   ".into(),
        "a".repeat(crate::provider_settings::MAX_API_KEY_BYTES + 1),
        "nul\0key".into(),
        "line\nkey".into(),
        "control\u{1}key".into(),
    ] {
        let error = fixture
            .runtime
            .provider_settings_save_credentials(
                catalog.clone(),
                None,
                std::collections::BTreeMap::from([("alpha".into(), key.clone())]),
                Vec::new(),
            )
            .await
            .unwrap_err();
        assert_eq!(error.code, -32602);
        if !key.is_empty() {
            assert!(!format!("{error:?}").contains(&key));
        }
        assert!(!keys_directory.exists());
        assert_eq!(settings.path().exists(), overlay_before);
    }

    for credentials in [
        std::collections::BTreeMap::from([("missing".into(), "key".into())]),
        std::collections::BTreeMap::from([("alpha".into(), "key".into())]),
    ] {
        let clear = if credentials.contains_key("alpha") {
            vec!["alpha".into()]
        } else {
            vec!["missing".into()]
        };
        let error = fixture
            .runtime
            .provider_settings_save_credentials(catalog.clone(), None, credentials, clear)
            .await
            .unwrap_err();
        assert_eq!(error.code, -32602);
        assert!(!keys_directory.exists());
        assert_eq!(settings.path().exists(), overlay_before);
    }

    let mut invalid = catalog.clone();
    invalid.providers.get_mut("alpha").unwrap().base_url.clear();
    let error = fixture
        .runtime
        .provider_settings_save_credentials(
            invalid,
            None,
            std::collections::BTreeMap::from([("alpha".into(), "invalid-catalog-key".into())]),
            Vec::new(),
        )
        .await
        .unwrap_err();
    assert_eq!(error.code, CONFLICT);
    assert!(!keys_directory.exists());
    assert_eq!(settings.path().exists(), overlay_before);
}

#[tokio::test(flavor = "current_thread")]
async fn credentials_support_signal_matches_provider_settings_wiring() {
    let without = fixture(false);
    let get = without.runtime.provider_settings_get().await.unwrap();
    assert_eq!(get["credentials_supported"], false);
    assert!(!without.runtime.supports_managed_credentials());

    let with = fixture(true);
    let get = with.runtime.provider_settings_get().await.unwrap();
    assert_eq!(get["credentials_supported"], true);
    assert!(with.runtime.supports_managed_credentials());
}

#[tokio::test(flavor = "current_thread")]
async fn stale_catalog_save_preserves_live_managed_key_authority() {
    let fixture = fixture(true);
    let settings = fixture.settings.as_ref().unwrap();
    let runtime = &fixture.runtime;
    let first_key = "sk-managed-authority-first";
    let second_key = "sk-managed-authority-second";

    let direct = runtime
        .provider_settings_save_credentials(
            fixture.base.clone(),
            None,
            std::collections::BTreeMap::from([("alpha".into(), first_key.into())]),
            Vec::new(),
        )
        .await
        .unwrap();
    let managed = saved_managed_key(settings, "alpha");
    assert_eq!(direct["credential_state"]["alpha"], "configured");
    assert!(!direct.to_string().contains(first_key));
    let revision = direct["revision"].as_str().unwrap().to_owned();
    assert!(managed.exists());

    // A stale catalog carrying the old ENV/file must not be able to overwrite
    // the live managed reference while no explicit credential/clear is sent.
    let mut stale = fixture.base.clone();
    {
        let alpha = stale.providers.get_mut("alpha").unwrap();
        alpha.api_key_env = KEY_ENV.into();
        alpha.api_key_file = "/tmp/definitely-not-a-key".into();
    }
    let conflict = runtime
        .provider_settings_save(stale.clone(), Some("stale-revision".into()))
        .await
        .unwrap_err();
    assert_eq!(conflict.code, CONFLICT);
    let loaded = settings.load().unwrap().unwrap();
    assert_eq!(
        loaded.providers["alpha"].api_key_file,
        managed.to_str().unwrap()
    );

    // Explicit new credentials still win over the guard.
    let saved = runtime
        .provider_settings_save_credentials(
            stale.clone(),
            Some(revision.clone()),
            std::collections::BTreeMap::from([("alpha".into(), second_key.into())]),
            Vec::new(),
        )
        .await
        .unwrap();
    assert_eq!(saved["credential_state"]["alpha"], "configured");
    assert!(!saved.to_string().contains(second_key));
    assert!(
        !managed.exists(),
        "old generation is pruned only after commit"
    );
    let managed = saved_managed_key(settings, "alpha");
    assert_eq!(
        std::fs::read_to_string(&managed).unwrap(),
        second_key,
        "explicit credentials must replace the managed key"
    );
    let loaded = settings.load().unwrap().unwrap();
    assert_eq!(
        loaded.providers["alpha"].api_key_file,
        managed.to_str().unwrap()
    );
    assert!(loaded.providers["alpha"].api_key_env.is_empty());
    assert_eq!(
        runtime.provider_settings_get().await.unwrap()["credential_state"]["alpha"],
        "configured"
    );

    // Re-saving the same stale draft (no credentials) must again preserve.
    let get = runtime.provider_settings_get().await.unwrap();
    let revision = get["revision"].as_str().unwrap().to_owned();
    let saved = runtime
        .provider_settings_save(stale.clone(), Some(revision))
        .await
        .unwrap();
    assert!(!saved.to_string().contains(second_key));
    assert_eq!(saved["credential_state"]["alpha"], "configured");
    let loaded = settings.load().unwrap().unwrap();
    assert_eq!(
        loaded.providers["alpha"].api_key_file,
        managed.to_str().unwrap()
    );
    assert!(loaded.providers["alpha"].api_key_env.is_empty());
    assert_eq!(std::fs::read_to_string(&managed).unwrap(), second_key);

    // Explicit clear deletes the key and clears the reference. A later stale
    // save may persist its old references but must not revive the managed path.
    let get = runtime.provider_settings_get().await.unwrap();
    let revision = get["revision"].as_str().unwrap().to_owned();
    let mut cleared = stale.clone();
    cleared
        .providers
        .get_mut("alpha")
        .unwrap()
        .api_key_env
        .clear();
    runtime
        .provider_settings_save_credentials(
            cleared,
            Some(revision),
            std::collections::BTreeMap::new(),
            vec!["alpha".into()],
        )
        .await
        .unwrap();
    assert!(!managed.exists());
    let loaded = settings.load().unwrap().unwrap();
    assert!(loaded.providers["alpha"].api_key_file.is_empty());

    // A stale direct catalog that still names the deleted managed path must be
    // normalized away, not persisted as a configured missing credential.
    let get = runtime.provider_settings_get().await.unwrap();
    let revision = get["revision"].as_str().unwrap().to_owned();
    let mut stale_managed = fixture.base.clone();
    {
        let alpha = stale_managed.providers.get_mut("alpha").unwrap();
        alpha.api_key_env.clear();
        alpha.api_key_file = managed.to_str().unwrap().into();
    }
    runtime
        .provider_settings_save(stale_managed, Some(revision))
        .await
        .unwrap();
    let loaded = settings.load().unwrap().unwrap();
    assert!(loaded.providers["alpha"].api_key_file.is_empty());

    let get = runtime.provider_settings_get().await.unwrap();
    let revision = get["revision"].as_str().unwrap().to_owned();
    runtime
        .provider_settings_save(stale, Some(revision))
        .await
        .unwrap();
    let loaded = settings.load().unwrap().unwrap();
    assert_ne!(
        loaded.providers["alpha"].api_key_file,
        managed.to_str().unwrap()
    );
    assert!(!managed.exists());
    let state = runtime.provider_settings_get().await.unwrap();
    assert_ne!(state["credential_state"]["alpha"], "configured");
}

#[tokio::test(flavor = "current_thread")]
async fn managed_keys_are_pruned_when_a_provider_is_removed_or_reset() {
    let fixture = fixture(true);
    let settings = fixture.settings.as_ref().unwrap();
    let key = "sk-prune-managed-key";
    fixture
        .runtime
        .provider_settings_save_credentials(
            fixture.base.clone(),
            None,
            std::collections::BTreeMap::from([("alpha".into(), key.into())]),
            Vec::new(),
        )
        .await
        .unwrap();
    let managed = saved_managed_key(settings, "alpha");
    assert!(managed.exists());
    let mut without_provider = fixture.base.clone();
    without_provider.providers.clear();
    without_provider.default = None;
    fixture
        .runtime
        .provider_settings_save(without_provider, None)
        .await
        .unwrap();
    assert!(
        !managed.exists(),
        "removing the provider must prune its managed key"
    );

    fixture
        .runtime
        .provider_settings_save_credentials(
            fixture.base.clone(),
            None,
            std::collections::BTreeMap::from([("alpha".into(), "sk-prune-reset-key".into())]),
            Vec::new(),
        )
        .await
        .unwrap();
    let managed = saved_managed_key(settings, "alpha");
    assert!(managed.exists());
    fixture.runtime.provider_settings_reset(None).await.unwrap();
    assert!(
        !managed.exists(),
        "reset must prune all unreferenced managed keys"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn queued_settings_writers_recheck_recovery_fence_after_acquiring_lock() {
    for reset in [false, true] {
        let fixture = fixture(true);
        let runtime = &fixture.runtime;
        let settings = fixture.settings.as_ref().unwrap();
        runtime
            .provider_settings_save_credentials(
                fixture.base.clone(),
                None,
                BTreeMap::from([("alpha".into(), "fake-current-key".into())]),
                Vec::new(),
            )
            .await
            .unwrap();
        let key = saved_managed_key(settings, "alpha");
        let catalog_before = std::fs::read(settings.path()).unwrap();
        let revision_before = settings.revision().unwrap();
        let guard = runtime.catalog_write.lock().await;
        let mut pending = Box::pin(async {
            if reset {
                runtime.provider_settings_reset(None).await
            } else {
                runtime
                    .provider_settings_save_credentials(
                        fixture.base.clone(),
                        None,
                        BTreeMap::from([("alpha".into(), "fake-queued-key".into())]),
                        Vec::new(),
                    )
                    .await
            }
        });
        assert!(futures_util::poll!(&mut pending).is_pending());
        // A previous lock owner can reach this state after catalog rename when
        // directory durability is unknown. The queued writer must stop here.
        runtime.poison();
        drop(guard);
        assert_eq!(pending.await.unwrap_err().code, NOT_READY);
        assert_eq!(std::fs::read(settings.path()).unwrap(), catalog_before);
        assert_eq!(settings.revision().unwrap(), revision_before);
        assert_eq!(std::fs::read_to_string(key).unwrap(), "fake-current-key");
    }
}

#[tokio::test(flavor = "current_thread")]
async fn provider_get_rejects_unreconciled_publication() {
    let f = fixture(true);
    let settings = f.settings.as_ref().unwrap();
    let before = f.runtime.provider_settings_get().await.unwrap();
    let guard = f.runtime.catalog_write.lock().await;
    let mut queued = Box::pin(f.runtime.provider_settings_get());
    assert!(futures_util::poll!(&mut queued).is_pending());

    // Model a rename that succeeded without a confirmed directory sync. Disk
    // contains new bytes, but the active registry is still the old catalog.
    let published = catalog_for("beta", "Beta", ENDPOINT);
    let revision = settings.save_revision(&published).unwrap();
    assert_ne!(before["revision"], revision);
    f.runtime.poison();
    drop(guard);
    let error = queued.await.unwrap_err();
    assert_eq!(error.code, NOT_READY);
    assert_eq!(error.message, "runtime is closing or requires recovery");
    assert!(error.data.is_none());
    assert_eq!(settings.revision().unwrap(), revision);

    // A new runtime can publish the durable state through the normal load path.
    let recovered = fixture_with_base(false, settings.load().unwrap().unwrap());
    let effective = recovered.runtime.provider_settings_get().await.unwrap();
    assert_eq!(effective["catalog"], json_value(&published));
}

#[tokio::test(flavor = "current_thread")]
async fn failed_catalog_publication_keeps_all_live_credentials_intact() {
    use std::os::unix::fs::PermissionsExt;
    for action in ["rotate", "clear", "mixed"] {
        let fixture = fixture(true);
        let settings = fixture.settings.as_ref().unwrap();
        let mut catalog = fixture.base.clone();
        catalog
            .providers
            .insert("beta".into(), provider("beta", "Beta", ENDPOINT));
        // This fixture exercises file-backed credential publication, not ENV transport.
        for provider in catalog.providers.values_mut() {
            provider.headers.clear();
        }
        fixture
            .runtime
            .provider_settings_save_credentials(
                catalog,
                None,
                BTreeMap::from([
                    ("alpha".into(), "fake-alpha-old".into()),
                    ("beta".into(), "fake-beta-old".into()),
                ]),
                Vec::new(),
            )
            .await
            .unwrap();
        let alpha = saved_managed_key(settings, "alpha");
        let beta = saved_managed_key(settings, "beta");
        let before = std::fs::read(settings.path()).unwrap();
        let get = fixture.runtime.provider_settings_get().await.unwrap();
        let old_catalog: ProviderCatalog = serde_json::from_value(get["catalog"].clone()).unwrap();
        let registry = fixture.runtime.registry();
        let selection = ModelSelection {
            provider_id: "alpha".into(),
            model_id: "m".into(),
        };
        let old = registry.resolve(&selection).unwrap();
        let data = settings.path().parent().unwrap().to_path_buf();
        std::fs::set_permissions(&data, std::fs::Permissions::from_mode(0o500)).unwrap();
        let writes = if action == "clear" {
            BTreeMap::new()
        } else {
            BTreeMap::from([("alpha".into(), "fake-alpha-new".into())])
        };
        let clears = match action {
            "rotate" => Vec::new(),
            "clear" => vec!["alpha".into(), "beta".into()],
            _ => vec!["beta".into()],
        };
        let result = fixture
            .runtime
            .provider_settings_save_credentials(
                old_catalog,
                Some(get["revision"].as_str().unwrap().into()),
                writes,
                clears,
            )
            .await;
        std::fs::set_permissions(&data, std::fs::Permissions::from_mode(0o700)).unwrap();
        let error = result.unwrap_err();
        assert_eq!(error.code, STORAGE_ERROR, "{action}");
        assert!(!format!("{error:?}").contains("fake-alpha"));
        assert_eq!(std::fs::read(settings.path()).unwrap(), before);
        assert_eq!(std::fs::read_to_string(alpha).unwrap(), "fake-alpha-old");
        assert_eq!(std::fs::read_to_string(beta).unwrap(), "fake-beta-old");
        assert_eq!(
            fixture.runtime.provider_settings_get().await.unwrap()["revision"],
            get["revision"]
        );
        assert!(Arc::ptr_eq(
            &old.client,
            &registry.resolve(&selection).unwrap().client
        ));
        // A restarted registry reads the complete old catalog, never staged keys.
        let restarted = ProviderRegistry::new(settings.load().unwrap().unwrap()).unwrap();
        assert!(restarted.resolve(&selection).is_ok());
    }
}

#[tokio::test(flavor = "current_thread")]
async fn legacy_managed_key_can_rotate_to_an_immutable_generation() {
    use std::os::unix::fs::PermissionsExt;
    let fixture = fixture(true);
    let settings = fixture.settings.as_ref().unwrap();
    let legacy = settings.managed_key_path("alpha");
    std::fs::create_dir(legacy.parent().unwrap()).unwrap();
    std::fs::set_permissions(
        legacy.parent().unwrap(),
        std::fs::Permissions::from_mode(0o700),
    )
    .unwrap();
    std::fs::write(&legacy, b"fake-legacy-key").unwrap();
    std::fs::set_permissions(&legacy, std::fs::Permissions::from_mode(0o600)).unwrap();
    let mut catalog = fixture.base.clone();
    let provider = catalog.providers.get_mut("alpha").unwrap();
    provider.api_key_env.clear();
    provider.api_key_file = legacy.to_str().unwrap().into();
    settings.save(&catalog).unwrap();
    fixture.runtime.install_catalog(
        Arc::new(ProviderRegistry::new(catalog.clone()).unwrap()),
        CatalogSource::Settings,
    );
    fixture
        .runtime
        .provider_settings_save(catalog.clone(), None)
        .await
        .unwrap();
    assert_eq!(saved_managed_key(settings, "alpha"), legacy);
    fixture
        .runtime
        .provider_settings_save_credentials(
            catalog,
            None,
            BTreeMap::from([("alpha".into(), "fake-new-generation".into())]),
            Vec::new(),
        )
        .await
        .unwrap();
    let generated = saved_managed_key(settings, "alpha");
    assert_ne!(generated, legacy);
    assert!(!legacy.exists());
    assert_eq!(
        std::fs::read_to_string(generated).unwrap(),
        "fake-new-generation"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn clear_commits_before_cleanup_and_reports_retryable_cleanup_failure() {
    use std::os::unix::fs::PermissionsExt;
    let fixture = fixture(true);
    let settings = fixture.settings.as_ref().unwrap();
    fixture
        .runtime
        .provider_settings_save_credentials(
            fixture.base.clone(),
            None,
            std::collections::BTreeMap::from([("alpha".into(), "fake-old-key".into())]),
            Vec::new(),
        )
        .await
        .unwrap();
    let managed = saved_managed_key(settings, "alpha");
    let get = fixture.runtime.provider_settings_get().await.unwrap();
    let old_catalog: ProviderCatalog = serde_json::from_value(get["catalog"].clone()).unwrap();
    let directory = managed.parent().unwrap();
    std::fs::set_permissions(directory, std::fs::Permissions::from_mode(0o500)).unwrap();
    let result = fixture
        .runtime
        .provider_settings_save_credentials(
            old_catalog.clone(),
            Some(get["revision"].as_str().unwrap().into()),
            std::collections::BTreeMap::new(),
            vec!["alpha".into()],
        )
        .await;
    std::fs::set_permissions(directory, std::fs::Permissions::from_mode(0o700)).unwrap();
    let saved = result.unwrap();
    assert_eq!(saved["warnings"], json!(["provider_key_cleanup_pending"]));
    assert!(managed.exists());
    assert!(
        settings.load().unwrap().unwrap().providers["alpha"]
            .api_key_file
            .is_empty()
    );
    let get = fixture.runtime.provider_settings_get().await.unwrap();
    assert_eq!(get["credential_state"]["alpha"], "not_referenced");
    assert_eq!(get["warnings"], json!(["provider_key_cleanup_pending"]));
    // Even a stale draft cannot re-adopt an orphan left by physical cleanup failure.
    let retried = fixture
        .runtime
        .provider_settings_save(old_catalog, None)
        .await
        .unwrap();
    assert_eq!(retried["warnings"], json!([]));
    assert!(!managed.exists());
    assert!(
        settings.load().unwrap().unwrap().providers["alpha"]
            .api_key_file
            .is_empty()
    );
}

#[tokio::test(flavor = "current_thread")]
async fn missing_or_insecure_managed_key_is_not_fabricated_as_authority() {
    use std::os::unix::fs::PermissionsExt;
    let fixture = fixture(true);
    let settings = fixture.settings.as_ref().unwrap();
    let key = "sk-managed-missing-authority";
    fixture
        .runtime
        .provider_settings_save_credentials(
            fixture.base.clone(),
            None,
            std::collections::BTreeMap::from([("alpha".into(), key.into())]),
            Vec::new(),
        )
        .await
        .unwrap();
    let managed = saved_managed_key(settings, "alpha");
    let mut stale = fixture.base.clone();
    {
        let alpha = stale.providers.get_mut("alpha").unwrap();
        alpha.api_key_env.clear();
        alpha.api_key_file = "/tmp/missing-stale-key".into();
    }

    std::fs::remove_file(&managed).unwrap();
    fixture
        .runtime
        .provider_settings_save(stale.clone(), None)
        .await
        .unwrap();
    let loaded = settings.load().unwrap().unwrap();
    assert_ne!(
        loaded.providers["alpha"].api_key_file,
        managed.to_str().unwrap()
    );
    assert_eq!(
        loaded.providers["alpha"].api_key_file,
        "/tmp/missing-stale-key"
    );
    assert!(!managed.exists());
    assert_eq!(
        fixture.runtime.provider_settings_get().await.unwrap()["credential_state"]["alpha"],
        "missing"
    );

    // Recreate a secure managed reference, then make it insecure. The guard
    // must not preserve an insecure file either.
    fixture
        .runtime
        .provider_settings_save_credentials(
            fixture.base.clone(),
            None,
            std::collections::BTreeMap::from([("alpha".into(), key.into())]),
            Vec::new(),
        )
        .await
        .unwrap();
    let managed = saved_managed_key(settings, "alpha");
    std::fs::set_permissions(&managed, std::fs::Permissions::from_mode(0o644)).unwrap();
    fixture
        .runtime
        .provider_settings_save(stale, None)
        .await
        .unwrap();
    let loaded = settings.load().unwrap().unwrap();
    assert_ne!(
        loaded.providers["alpha"].api_key_file,
        managed.to_str().unwrap()
    );
    assert_eq!(
        loaded.providers["alpha"].api_key_file,
        "/tmp/missing-stale-key"
    );
    assert_eq!(
        fixture.runtime.provider_settings_get().await.unwrap()["credential_state"]["alpha"],
        "missing"
    );
}

#[test]
fn provider_settings_load_preserves_file_without_anthropic_empty_signature_flag() {
    let fixture = fixture(true);
    let settings = fixture.settings.as_ref().unwrap();
    let mut catalog = serde_json::to_value(&fixture.base).unwrap();
    catalog["providers"]["alpha"]["profile"] = json!("anthropic_messages");
    catalog["providers"]["alpha"]["models"]["m"]
        .as_object_mut()
        .unwrap()
        .remove("anthropic_allow_empty_signature");
    let old_bytes = serde_json::to_vec_pretty(&catalog).unwrap();
    let path = settings.path();
    std::fs::write(&path, &old_bytes).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }

    let loaded = settings.load().unwrap().unwrap();
    assert!(!loaded.providers["alpha"].models["m"].anthropic_allow_empty_signature);
    assert_eq!(std::fs::read(&path).unwrap(), old_bytes);
}

#[tokio::test(flavor = "current_thread")]
async fn provider_get_exposes_core_defaults_and_validation_limits() {
    let fixture = fixture(true);
    let get = fixture.runtime.provider_settings_get().await.unwrap();
    assert_eq!(
        get["defaults"]["provider"],
        serde_json::to_value(ProviderDefinition::default()).unwrap()
    );
    assert_eq!(
        get["defaults"]["model"],
        serde_json::to_value(ModelDefinition::default()).unwrap()
    );
    assert_eq!(get["defaults"]["provider"]["api_key_file"], "");
    assert_eq!(
        get["defaults"]["model"]["anthropic_allow_empty_signature"],
        false
    );
    assert_eq!(
        get["limits"],
        json!({
            "max_providers": 128,
            "max_models": 1024,
            "max_id_bytes": 128,
            "max_label_bytes": 512,
            "max_base_url_bytes": 4096,
            "max_api_key_file_bytes": 4096,
            "max_timeout_ms": 86400000,
            "max_tokens": 16777216,
            "default_output_tokens": 131072,
            "max_levels": 32,
        })
    );
    // Existing response keys remain for old clients.
    for key in [
        "catalog",
        "source",
        "settings_file",
        "revision",
        "warnings",
        "credential_state",
        "credentials_supported",
    ] {
        assert!(get.get(key).is_some(), "missing old response key {key}");
    }
    assert!(!get["defaults"].to_string().contains("sk-"));
    assert!(!get["limits"].to_string().contains('/'));
}

#[tokio::test(flavor = "current_thread")]
async fn stale_direct_catalog_after_reset_does_not_revive_a_managed_reference() {
    let fixture = fixture(true);
    let settings = fixture.settings.as_ref().unwrap();
    let first_key = "sk-reset-authority-first";
    fixture
        .runtime
        .provider_settings_save_credentials(
            fixture.base.clone(),
            None,
            std::collections::BTreeMap::from([("alpha".into(), first_key.into())]),
            Vec::new(),
        )
        .await
        .unwrap();
    let managed = saved_managed_key(settings, "alpha");
    let stale_value = fixture.runtime.provider_settings_get().await.unwrap()["catalog"].clone();
    assert_eq!(
        stale_value["providers"]["alpha"]["api_key_file"],
        json!(managed.to_str().unwrap())
    );
    let stale: ProviderCatalog = serde_json::from_value(stale_value).unwrap();
    assert!(managed.exists());

    // Reset prunes the now-unreferenced managed key file. A stale direct
    // catalog must not recreate ownership of the path either.
    fixture.runtime.provider_settings_reset(None).await.unwrap();
    assert!(!managed.exists());
    fixture
        .runtime
        .provider_settings_save(stale.clone(), None)
        .await
        .unwrap();
    let loaded = settings.load().unwrap().unwrap();
    assert!(loaded.providers["alpha"].api_key_file.is_empty());
    assert!(
        fixture.runtime.provider_settings_get().await.unwrap()["credential_state"]["alpha"]
            != "configured"
    );
    assert!(!managed.exists());

    // Explicit credentials remain an allowed way to re-adopt the managed path.
    let second_key = "sk-reset-authority-second";
    fixture
        .runtime
        .provider_settings_save_credentials(
            stale.clone(),
            None,
            std::collections::BTreeMap::from([("alpha".into(), second_key.into())]),
            Vec::new(),
        )
        .await
        .unwrap();
    let managed = saved_managed_key(settings, "alpha");
    let loaded = settings.load().unwrap().unwrap();
    assert_eq!(
        loaded.providers["alpha"].api_key_file,
        managed.to_str().unwrap()
    );
    assert_eq!(
        fixture.runtime.provider_settings_get().await.unwrap()["credential_state"]["alpha"],
        "configured"
    );
    assert_eq!(std::fs::read_to_string(&managed).unwrap(), second_key);

    // Missing managed file: reset already pruned it; the stale direct path is
    // cleared and never faked.
    fixture.runtime.provider_settings_reset(None).await.unwrap();
    assert!(!managed.exists());
    fixture
        .runtime
        .provider_settings_save(stale, None)
        .await
        .unwrap();
    let loaded = settings.load().unwrap().unwrap();
    assert!(loaded.providers["alpha"].api_key_file.is_empty());
    assert!(!managed.exists());
    assert_ne!(
        fixture.runtime.provider_settings_get().await.unwrap()["credential_state"]["alpha"],
        "configured"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn search_allow_requires_cas_and_an_old_client_can_return_to_ask() {
    use crate::providers::catalog::SearchPolicy;

    let f = fixture(true);
    let mut catalog = f.base.clone();
    catalog.providers.insert(
        "search".into(),
        ProviderDefinition {
            profile: crate::providers::chat::Profile::DeepSeek,
            base_url: "https://search.example/v1".into(),
            web_search: true,
            ..ProviderDefinition::default()
        },
    );
    // A legacy request can save an Ask target without a revision.
    let ask = f
        .runtime
        .provider_settings_save(catalog.clone(), None)
        .await
        .unwrap();
    let review = f.runtime.provider_settings_get().await.unwrap();
    assert_eq!(review["revision"], ask["revision"]);
    assert_eq!(
        review["search_policy_review"]["endpoint"],
        "https://search.example/v1/tools/search"
    );
    let binding_sha256 = review["search_policy_review"]["binding_sha256"]
        .as_str()
        .unwrap()
        .to_owned();
    catalog
        .providers
        .get_mut("search")
        .unwrap()
        .web_search_policy = Some(SearchPolicy::Allow { binding_sha256 });
    let missing = f
        .runtime
        .provider_settings_save(catalog.clone(), None)
        .await
        .unwrap_err();
    assert!(missing.message.contains("expected_revision"));
    let stale = f
        .runtime
        .provider_settings_save(catalog.clone(), Some("stale".into()))
        .await
        .unwrap_err();
    assert_eq!(stale.code, CONFLICT);
    let revision = ask["revision"].as_str().unwrap().to_owned();
    let allowed = f
        .runtime
        .provider_settings_save(catalog.clone(), Some(revision))
        .await
        .unwrap();
    assert_eq!(
        review["search_policy_review"]["transport"],
        json!({"headers":{},"proxy":null})
    );
    for (field, value) in [
        (
            "headers",
            json!({"X-Scope":{"value_env":"PA_UNRESOLVED_SCOPE"}}),
        ),
        ("proxy", json!({"url_env":"PA_UNRESOLVED_PROXY"})),
        ("web_search_policy", {
            use sha2::{Digest, Sha256};
            json!({"mode":"allow", "binding_sha256":format!("{:x}", Sha256::digest(serde_json::to_vec(&(
                "pa-search-trust-v1", "search", crate::providers::chat::Profile::DeepSeek, "https://search.example/v1/tools/search"
            )).unwrap()))})
        }),
    ] {
        let mut changed = serde_json::to_value(&catalog).unwrap();
        changed["providers"]["search"][field] = value;
        let changed = serde_json::from_value(changed).unwrap();
        assert!(
            f.runtime
                .provider_settings_save(changed, Some(allowed["revision"].as_str().unwrap().into()))
                .await
                .is_err()
        );
        assert_eq!(
            f.runtime.provider_settings_get().await.unwrap()["revision"],
            allowed["revision"]
        );
    }
    let mut changed = catalog.clone();
    changed.providers.get_mut("search").unwrap().base_url = "https://new.example/v1".into();
    assert!(
        f.runtime
            .provider_settings_save(changed, Some(allowed["revision"].as_str().unwrap().into()))
            .await
            .is_err()
    );
    assert_eq!(
        f.runtime.provider_settings_get().await.unwrap()["revision"],
        allowed["revision"]
    );
    catalog
        .providers
        .get_mut("search")
        .unwrap()
        .web_search_policy = None;
    f.runtime
        .provider_settings_save(catalog, None)
        .await
        .unwrap();
    assert!(
        f.runtime.provider_settings_get().await.unwrap()["catalog"]["providers"]["search"]
            .get("web_search_policy")
            .is_none()
    );
}
