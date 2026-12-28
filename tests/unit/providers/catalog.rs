use super::super::chat::build_request;
use super::*;

#[test]
fn small_model_window_only_scales_an_omitted_ceiling() {
    let provider = ProviderDefinition::default();
    for (ceiling, requested, expected) in [
        (None, None, 16_384),
        (Some(128_000), None, 128_000),
        (Some(128_000), Some(8_192), 8_192),
        (None, Some(32_768), 32_768),
    ] {
        let mut json = json!({"context_window":65_536,"output_tokens":requested});
        if let Some(cap) = ceiling {
            json["max_output_tokens"] = json!(cap);
        }
        let model: ModelDefinition = serde_json::from_value(json).unwrap();
        let config = provider.config(&model);
        assert_eq!(config.max_output_tokens, expected);
        assert_eq!(config.max_output_tokens_declared, ceiling.is_some());
    }
}

#[test]
fn catalog_output_budget_uses_declared_cap_and_preserves_overrides() {
    let provider = ProviderDefinition::default();
    for (ceiling, requested, expected) in [
        (256_000, None, 131_072),
        (8_192, None, 8_192),
        (256_000, Some(4_096), 4_096),
        (256_000, Some(160_000), 160_000),
    ] {
        let model = ModelDefinition {
            context_window: 1_000_000,
            max_output_tokens: ceiling,
            output_tokens: requested,
            ..ModelDefinition::default()
        };
        let config = provider.config(&model);
        assert_eq!(config.max_output_tokens, expected);
        assert_eq!(
            build_request(&config, &[json!({"role":"user","content":"hello"})], &[]).unwrap()["max_tokens"],
            expected
        );
    }
}

#[test]
fn responses_dynamic_tools_are_explicit_frozen_and_legacy_compatible() {
    let original = ProviderConfig {
        profile: Profile::OpenAiResponses,
        reasoning_effort: Some("medium".into()),
        ..ProviderConfig::default()
    };
    assert!(!original.responses_dynamic_tools);
    assert!(
        serde_json::to_value(&original)
            .unwrap()
            .get("responses_dynamic_tools")
            .is_none()
    );
    let selected = ProviderConfig {
        responses_dynamic_tools: true,
        ..original
    };
    let mut catalog = ProviderCatalog::from_legacy(Some(selected));
    let selection = catalog.default.clone().unwrap();
    let resolved = catalog.resolve(&selection).unwrap();
    assert!(resolved.config.responses_dynamic_tools);
    assert!(resolved.capabilities.responses_dynamic_tools);
    assert_eq!(
        serde_json::to_value(&resolved.config).unwrap()["responses_dynamic_tools"],
        true
    );
    let old_capabilities = serde_json::to_value(&resolved.capabilities).unwrap();
    let mut old = old_capabilities;
    old.as_object_mut()
        .unwrap()
        .remove("responses_dynamic_tools");
    assert!(
        !serde_json::from_value::<ModelCapabilities>(old)
            .unwrap()
            .responses_dynamic_tools
    );
    assert!(
        catalog
            .sanitized()
            .to_string()
            .contains("responses_dynamic_tools")
    );
    catalog
        .providers
        .get_mut("legacy")
        .unwrap()
        .models
        .get_mut("default")
        .unwrap()
        .default_thinking_level = None;
    assert_eq!(
        catalog.resolve(&selection).unwrap_err().code(),
        "responses_dynamic_tools_requires_effort"
    );
    catalog.providers.get_mut("legacy").unwrap().profile = Profile::DeepSeek;
    assert!(catalog.validate().is_err());
    assert!(!ModelDefinition::default().responses_dynamic_tools);
}

#[test]
fn responses_unencrypted_reasoning_replay_is_explicit_in_catalog_and_legacy() {
    let strict = ProviderConfig {
        profile: Profile::OpenAiResponses,
        reasoning_effort: Some("high".into()),
        ..Default::default()
    };
    assert!(!ModelDefinition::default().responses_unencrypted_reasoning_replay);
    assert!(
        serde_json::to_value(&strict)
            .unwrap()
            .get("responses_unencrypted_reasoning_replay")
            .is_none()
    );
    let compat = ProviderConfig {
        responses_unencrypted_reasoning_replay: true,
        ..strict
    };
    let wire = serde_json::to_value(&compat).unwrap();
    assert_eq!(wire["responses_unencrypted_reasoning_replay"], true);
    let restored: ProviderConfig = serde_json::from_value(wire).unwrap();
    assert!(restored.responses_unencrypted_reasoning_replay);
    let mut catalog = ProviderCatalog::from_legacy(Some(restored));
    let selection = catalog.default.clone().unwrap();
    let data = serde_json::to_value(&catalog).unwrap();
    assert_eq!(
        data["providers"]["legacy"]["models"][&selection.model_id]["responses_unencrypted_reasoning_replay"],
        true
    );
    catalog = serde_json::from_value(data).unwrap();
    let resolved = catalog.resolve(&selection).unwrap();
    assert!(resolved.config.responses_unencrypted_reasoning_replay);
    catalog.providers.get_mut("legacy").unwrap().profile = Profile::OpenAi;
    assert_eq!(
        catalog.validate().unwrap_err().code(),
        "responses_unencrypted_reasoning_replay_configuration"
    );
}

#[test]
fn anthropic_empty_signature_opt_in_survives_legacy_catalog_and_frozen_config() {
    const FLAG: &str = "anthropic_allow_empty_signature";
    let config = ProviderConfig {
        profile: Profile::AnthropicMessages,
        base_url: "https://example.invalid".into(),
        anthropic_thinking: Some(super::super::chat::AnthropicThinking::Adaptive {}),
        ..ProviderConfig::default()
    };
    let old_config = serde_json::to_value(&config).unwrap();
    assert!(old_config.get(FLAG).is_none());
    let restored: ProviderConfig = serde_json::from_value(old_config.clone()).unwrap();
    assert!(!restored.anthropic_allow_empty_signature);
    let old_catalog = ProviderCatalog::from_legacy(Some(restored));
    let selection = old_catalog.default.clone().unwrap();
    let old_capabilities =
        serde_json::to_value(&old_catalog.resolve(&selection).unwrap().capabilities).unwrap();
    assert!(old_capabilities.get(FLAG).is_none());
    let restored: ModelCapabilities = serde_json::from_value(old_capabilities).unwrap();
    assert!(!restored.anthropic_allow_empty_signature);

    let mut wire = old_config;
    wire[FLAG] = json!(true);
    let restored: ProviderConfig = serde_json::from_value(wire).unwrap();
    let mut catalog = serde_json::to_value(ProviderCatalog::from_legacy(Some(restored))).unwrap();
    assert_eq!(
        catalog["providers"]["legacy"]["models"][&selection.model_id][FLAG],
        true
    );
    let parsed: ProviderCatalog = serde_json::from_value(catalog.clone()).unwrap();
    let resolved = parsed.resolve(&selection).unwrap();
    assert!(resolved.config.anthropic_thinking.is_some());
    assert!(resolved.capabilities.anthropic_allow_empty_signature);
    let frozen = serde_json::to_value(&resolved.config).unwrap();
    assert_eq!(frozen[FLAG], true);
    assert!(
        serde_json::from_value::<ProviderConfig>(frozen)
            .unwrap()
            .anthropic_allow_empty_signature
    );

    let model = catalog["providers"]["legacy"]["models"][&selection.model_id]
        .as_object_mut()
        .unwrap();
    // Settings can store the opt-in even when an available thinking level is
    // not selected or when the model has no thinking capability at all.
    model.remove("default_thinking_level");
    let parsed: ProviderCatalog = serde_json::from_value(catalog.clone()).unwrap();
    let resolved = parsed.resolve(&selection).unwrap();
    assert!(resolved.config.anthropic_allow_empty_signature);
    assert!(resolved.config.anthropic_thinking.is_none());

    let model = &mut catalog["providers"]["legacy"]["models"][&selection.model_id];
    model["thinking"] = json!(false);
    model["thinking_levels"] = json!([]);
    model["thinking_level_map"] = json!({});
    let parsed: ProviderCatalog = serde_json::from_value(catalog.clone()).unwrap();
    let resolved = parsed.resolve(&selection).unwrap();
    assert!(resolved.config.anthropic_allow_empty_signature);
    assert!(resolved.config.anthropic_thinking.is_none());

    catalog["providers"]["legacy"]["models"][&selection.model_id]
        .as_object_mut()
        .unwrap()
        .remove(FLAG);
    let old_settings: ProviderCatalog = serde_json::from_value(catalog).unwrap();
    assert!(
        !old_settings
            .resolve(&selection)
            .unwrap()
            .config
            .anthropic_allow_empty_signature
    );
}

#[test]
fn anthropic_empty_signature_opt_in_rejects_other_profiles() {
    for profile in [Profile::DeepSeek, Profile::OpenAi, Profile::OpenAiResponses] {
        let config = ProviderConfig {
            profile,
            base_url: "https://example.invalid".into(),
            anthropic_allow_empty_signature: true,
            ..ProviderConfig::default()
        };
        assert_eq!(
            config.validate().unwrap_err().code(),
            "anthropic_allow_empty_signature_configuration"
        );
        assert_eq!(
            ProviderCatalog::from_legacy(Some(config))
                .validate()
                .unwrap_err()
                .code(),
            "anthropic_allow_empty_signature_configuration"
        );
    }
}

#[test]
fn responses_configuration_updates_are_explicit_and_independent_from_dynamic_tools() {
    let original = ProviderConfig {
        profile: Profile::OpenAiResponses,
        reasoning_effort: Some("low".into()),
        ..Default::default()
    };
    assert!(
        serde_json::to_value(&original)
            .unwrap()
            .get("responses_configuration_updates")
            .is_none()
    );
    let configured = ProviderConfig {
        responses_configuration_updates: true,
        ..original
    };
    let mut catalog = ProviderCatalog::from_legacy(Some(configured));
    let selection = catalog.default.clone().unwrap();
    let resolved = catalog.resolve(&selection).unwrap();
    assert!(resolved.config.responses_configuration_updates);
    assert!(resolved.capabilities.responses_configuration_updates);
    assert!(!resolved.config.responses_dynamic_tools);
    assert!(!resolved.capabilities.responses_dynamic_tools);
    let mut old = serde_json::to_value(&resolved.capabilities).unwrap();
    old.as_object_mut()
        .unwrap()
        .remove("responses_configuration_updates");
    assert!(
        !serde_json::from_value::<ModelCapabilities>(old)
            .unwrap()
            .responses_configuration_updates
    );
    assert!(
        catalog
            .sanitized()
            .to_string()
            .contains("responses_configuration_updates")
    );
    assert!(!ModelDefinition::default().responses_configuration_updates);
    catalog
        .providers
        .get_mut("legacy")
        .unwrap()
        .models
        .get_mut("default")
        .unwrap()
        .default_thinking_level = None;
    assert_eq!(
        catalog.resolve(&selection).unwrap_err().code(),
        "responses_configuration_updates_requires_effort"
    );
    catalog.providers.get_mut("legacy").unwrap().profile = Profile::OpenAi;
    assert!(catalog.validate().is_err());
}

const CATALOG: &str = r#"
[default]
provider_id = "first"
model_id = "small"
[providers.first]
name = "First provider"
profile = "deep_seek"
api_key_env = "PA_TEST_CATALOG_KEY_MUST_NOT_BE_READ"
[providers.first.headers.x-api-key]
value_env = "PA_TEST_CATALOG_HEADER_MUST_NOT_BE_READ"
[providers.first.proxy]
url_env = "PA_TEST_CATALOG_PROXY_MUST_NOT_BE_READ"
[providers.first.models.small]
wire_model = "deepseek-flash"
context_window = 32768
max_output_tokens = 8192
output_tokens = 2048
thinking = true
thinking_levels = ["off", "careful", "future"]
default_thinking_level = "careful"
[providers.first.models.small.thinking_level_map.off]
thinking = false
reasoning_effort = "none"
[providers.first.models.small.thinking_level_map.careful]
thinking = true
reasoning_effort = "high"
[providers.first.models.small.thinking_level_map.future]
reasoning_effort = "not_supported_yet"
[providers.first.models.large]
wire_model = "vendor/large:version"
context_window = 131072
max_output_tokens = 16384
[providers.second]
name = "Second provider"
profile = "open_ai"
base_url = "https://example.invalid/v1/chat/completions"
[providers.second.models.normal]
wire_model = "ordinary-chat"
vision = true
thinking = true
thinking_levels = ["future"]
"#;

fn selection(provider: &str, model: &str) -> ModelSelection {
    ModelSelection {
        provider_id: provider.into(),
        model_id: model.into(),
    }
}

fn catalog() -> ProviderCatalog {
    toml::from_str(CATALOG).unwrap()
}

#[test]
fn two_providers_models_resolve_and_switch_without_reading_environment() {
    let catalog = catalog();
    catalog.validate().unwrap();
    let small = catalog.resolve(catalog.default.as_ref().unwrap()).unwrap();
    assert_eq!(small.config.model, "deepseek-flash");
    assert_eq!(small.config.thinking, Some(true));
    assert_eq!(small.config.reasoning_effort.as_deref(), Some("high"));
    assert_eq!(small.config.max_output_tokens, 2048);
    assert_eq!(small.capabilities.context_window, 32768);
    assert!(small.capabilities.tools);
    assert_eq!(
        small.transport.headers["x-api-key"].value_env.as_deref(),
        Some("PA_TEST_CATALOG_HEADER_MUST_NOT_BE_READ")
    );
    let large = catalog.resolve(&selection("first", "large")).unwrap();
    assert_eq!(large.config.model, "vendor/large:version");
    assert_eq!(large.config.max_output_tokens, 16_384);
    assert_eq!(large.config.thinking, None);
    let other = catalog.resolve(&selection("second", "normal")).unwrap();
    assert_eq!(other.config.profile, Profile::OpenAi);
    assert!(other.capabilities.vision && other.capabilities.thinking);
    assert_eq!(other.config.reasoning_effort, None);
    assert_eq!(other.config.thinking, None);
    // No env mutation or lookup is needed for any of the above operations.
    let body = build_request(&other.config, &[json!({"role":"user","content":"hi"})], &[]).unwrap();
    assert_eq!(body["model"], "ordinary-chat");
    assert!(body.get("thinking").is_none());
    assert!(body.get("headers").is_none());
}

#[test]
fn capability_sources_track_presence_instead_of_numeric_defaults() {
    let catalog = catalog();
    let declared = catalog
        .resolve(&selection("first", "small"))
        .unwrap()
        .capabilities;
    assert_eq!(
        declared.context_window_source,
        ContextWindowSource::Declared
    );
    assert_eq!(declared.max_output_source, MaxOutputSource::Declared);

    let fallback = catalog
        .resolve(&selection("second", "normal"))
        .unwrap()
        .capabilities;
    assert_eq!(fallback.context_window, 1_000_000);
    assert_eq!(fallback.max_output_tokens, 128_000);
    assert_eq!(
        fallback.context_window_source,
        ContextWindowSource::DefaultFallback
    );
    assert_eq!(fallback.max_output_source, MaxOutputSource::DefaultFallback);
    let wire = serde_json::to_value(&fallback).unwrap();
    assert_eq!(wire["context_window_source"], "default_fallback");
    assert_eq!(wire["max_output_source"], "default_fallback");

    let explicit_defaults: ProviderCatalog = toml::from_str(
        r#"
[default]
provider_id = "local"
model_id = "explicit"
[providers.local]
profile = "deep_seek"
base_url = "http://127.0.0.1:9/v1"
[providers.local.models.explicit]
wire_model = "deepseek-flash"
context_window = 1000000
max_output_tokens = 128000
"#,
    )
    .unwrap();
    let explicit = explicit_defaults
        .resolve(&selection("local", "explicit"))
        .unwrap()
        .capabilities;
    assert_eq!(
        explicit.context_window_source,
        ContextWindowSource::Declared
    );
    assert_eq!(explicit.max_output_source, MaxOutputSource::Declared);
}

#[test]
fn legacy_input_source_requires_a_real_budget_and_output_tracks_declaration() {
    let config: ProviderConfig = toml::from_str("max_output_tokens = 4096").unwrap();
    let without_budget = ProviderCatalog::from_legacy(Some(config.clone()));
    let selection = without_budget.default.clone().unwrap();
    let fallback = without_budget.resolve(&selection).unwrap().capabilities;
    assert_eq!(fallback.context_window, 1_000_000);
    assert_eq!(
        fallback.context_window_source,
        ContextWindowSource::DefaultFallback
    );
    assert_eq!(fallback.max_output_tokens, 4_096);
    assert_eq!(fallback.max_output_source, MaxOutputSource::Declared);

    let with_budget = ProviderCatalog::from_legacy(Some(config)).with_legacy_budget(32_768);
    let legacy = with_budget.resolve(&selection).unwrap().capabilities;
    assert_eq!(legacy.context_window, 32_768);
    assert_eq!(
        legacy.context_window_source,
        ContextWindowSource::LegacyHarnessBudget
    );
    assert_eq!(legacy.max_output_source, MaxOutputSource::Declared);
}

#[test]
fn legacy_omitted_output_uses_default_fallback() {
    let config: ProviderConfig = toml::from_str("").unwrap();
    let catalog = ProviderCatalog::from_legacy(Some(config));
    let capabilities = catalog
        .resolve(catalog.default.as_ref().unwrap())
        .unwrap()
        .capabilities;
    assert_eq!(capabilities.max_output_tokens, 128_000);
    assert_eq!(
        capabilities.max_output_source,
        MaxOutputSource::DefaultFallback
    );
    // An undeclared 128K fallback is scaled down for smaller legacy windows so
    // the wire limit does not starve the input budget, while declared limits
    // stay exact.
    for (window, expected_output) in [
        (1_000_000usize, 128_000u32),
        (500_000, 125_000),
        (262_144, 65_536),
        (256_000, 64_000),
        (131_072, 32_768),
    ] {
        let sized = catalog.clone().with_legacy_budget(window);
        let resolved = sized.resolve(sized.default.as_ref().unwrap()).unwrap();
        assert_eq!(resolved.capabilities.max_output_tokens, 128_000);
        assert_eq!(
            resolved.config.max_output_tokens, expected_output,
            "window {window}"
        );
    }

    let declared_cfg: ProviderConfig = toml::from_str("max_output_tokens = 64000").unwrap();
    let declared_small =
        ProviderCatalog::from_legacy(Some(declared_cfg)).with_legacy_budget(131_072);
    let declared_resolved = declared_small
        .resolve(declared_small.default.as_ref().unwrap())
        .unwrap();
    assert_eq!(declared_resolved.config.max_output_tokens, 64_000);
}

#[test]
fn legacy_explicit_default_output_is_declared() {
    let config: ProviderConfig = toml::from_str("max_output_tokens = 128000").unwrap();
    let catalog = ProviderCatalog::from_legacy(Some(config));
    let capabilities = catalog
        .resolve(catalog.default.as_ref().unwrap())
        .unwrap()
        .capabilities;
    assert_eq!(capabilities.max_output_tokens, 128_000);
    assert_eq!(capabilities.max_output_source, MaxOutputSource::Declared);
}

#[test]
fn model_definition_defaults_unknown_fields_and_nulls_keep_their_old_validation() {
    let omitted: ModelDefinition = serde_json::from_value(json!({})).unwrap();
    assert_eq!(omitted.context_window, 1_000_000);
    assert_eq!(omitted.max_output_tokens, 128_000);
    assert!(omitted.enabled && omitted.tools);
    assert_eq!(
        omitted.context_window_source,
        ContextWindowSource::DefaultFallback
    );
    assert_eq!(omitted.max_output_source, MaxOutputSource::DefaultFallback);

    let explicit: ModelDefinition = serde_json::from_value(json!({
        "context_window": 1_000_000,
        "max_output_tokens": 128_000,
    }))
    .unwrap();
    assert_eq!(
        explicit.context_window_source,
        ContextWindowSource::Declared
    );
    assert_eq!(explicit.max_output_source, MaxOutputSource::Declared);
    for invalid in [
        json!({"context_window": null}),
        json!({"max_output_tokens": null}),
        json!({"unknown_model_field": true}),
        json!({"context_window_source": "default_fallback"}),
        json!({"max_output_source": "declared"}),
    ] {
        assert!(serde_json::from_value::<ModelDefinition>(invalid).is_err());
    }
}

#[test]
fn old_persisted_capabilities_default_missing_sources_to_declared() {
    let old = json!({
        "context_window": 1_000_000,
        "max_output_tokens": 128_000,
        "vision": false,
        "thinking": false,
        "thinking_levels": [],
        "default_thinking_level": null,
    });
    let capabilities: ModelCapabilities = serde_json::from_value(old).unwrap();
    assert_eq!(
        capabilities.context_window_source,
        ContextWindowSource::Declared
    );
    assert_eq!(capabilities.max_output_source, MaxOutputSource::Declared);
    assert!(capabilities.tools);
}

#[test]
fn unknown_disabled_selection_and_invalid_ids_fail_closed() {
    let mut catalog = catalog();
    assert_eq!(
        catalog
            .resolve(&selection("missing", "normal"))
            .unwrap_err()
            .code(),
        "unknown_provider"
    );
    assert_eq!(
        catalog
            .resolve(&selection("first", "missing"))
            .unwrap_err()
            .code(),
        "unknown_model"
    );
    assert!(catalog.resolve(&selection("bad id", "normal")).is_err());
    catalog.providers.get_mut("first").unwrap().enabled = false;
    catalog.validate().unwrap(); // May be saved; not runnable as default.
    assert_eq!(
        catalog
            .resolve(catalog.default.as_ref().unwrap())
            .unwrap_err()
            .code(),
        "selection_disabled"
    );
    catalog.providers.get_mut("first").unwrap().enabled = true;
    catalog
        .providers
        .get_mut("first")
        .unwrap()
        .models
        .get_mut("small")
        .unwrap()
        .enabled = false;
    assert!(catalog.resolve(catalog.default.as_ref().unwrap()).is_err());
    catalog.default = Some(selection("first", "missing"));
    assert!(catalog.validate().is_err());
    assert!(valid_id("a_B.c-d_0"));
    assert!(!valid_id("provider/model"));
    for id in ["", "汉字", "a:b", "a b", &"a".repeat(129)] {
        assert!(!valid_id(id));
    }
}

#[test]
fn capabilities_are_bounded_and_only_selected_extensions_need_adapter_support() {
    for (input, output, request) in [
        (0, 4096, None),
        (MAX_TOKENS + 1, 4096, None),
        (32768, 0, None),
        (32768, MAX_TOKENS + 1, None),
        (32768, 4096, Some(0)),
        (32768, 4096, Some(4097)),
    ] {
        let mut catalog = catalog();
        let m = catalog
            .providers
            .get_mut("first")
            .unwrap()
            .models
            .get_mut("small")
            .unwrap();
        m.context_window = input;
        m.max_output_tokens = output;
        m.output_tokens = request;
        assert!(catalog.validate().is_err());
    }
    let mut catalog = catalog();
    catalog
        .providers
        .get_mut("first")
        .unwrap()
        .models
        .get_mut("small")
        .unwrap()
        .default_thinking_level = Some("future".into());
    catalog.validate().unwrap();
    assert_eq!(
        catalog
            .resolve(&selection("first", "small"))
            .unwrap_err()
            .code(),
        "deepseek_thinking_mapping"
    );
    let m = catalog
        .providers
        .get_mut("second")
        .unwrap()
        .models
        .get_mut("normal")
        .unwrap();
    m.default_thinking_level = Some("future".into());
    catalog.validate().unwrap();
    assert_eq!(
        catalog
            .resolve(&selection("second", "normal"))
            .unwrap_err()
            .code(),
        "unmapped_thinking_level"
    );
    let m = catalog
        .providers
        .get_mut("second")
        .unwrap()
        .models
        .get_mut("normal")
        .unwrap();
    m.default_thinking_level = None;
    m.vision_enabled = true;
    assert!(
        catalog
            .resolve(&selection("second", "normal"))
            .unwrap()
            .config
            .vision_enabled
    );
}

#[test]
fn thinking_references_and_default_deepseek_levels_are_checked() {
    for level in ["none", "low", "high", "max"] {
        let mut catalog = ProviderCatalog::from_legacy(Some(ProviderConfig::default()));
        let m = catalog
            .providers
            .get_mut("legacy")
            .unwrap()
            .models
            .get_mut("default")
            .unwrap();
        m.thinking = true;
        m.thinking_levels = vec![level.into()];
        m.default_thinking_level = Some(level.into());
        let resolved = catalog.resolve(catalog.default.as_ref().unwrap()).unwrap();
        assert_eq!(resolved.config.thinking, Some(level != "none"));
        assert_eq!(resolved.config.reasoning_effort.as_deref(), Some(level));
    }
    let mut c = catalog();
    let m = c
        .providers
        .get_mut("first")
        .unwrap()
        .models
        .get_mut("small")
        .unwrap();
    m.default_thinking_level = Some("missing".into());
    assert!(c.validate().is_err());
    let m = c
        .providers
        .get_mut("first")
        .unwrap()
        .models
        .get_mut("small")
        .unwrap();
    m.default_thinking_level = None;
    m.thinking_levels.push("careful".into());
    assert!(c.validate().is_err());
}

#[test]
fn legacy_snapshot_and_default_projection_are_exact() {
    assert!(ProviderCatalog::from_legacy(None).providers.is_empty());
    assert!(ProviderCatalog::from_legacy(None).default.is_none());
    let old: ProviderConfig = serde_json::from_value(json!({})).unwrap();
    for config in [
        old,
        ProviderConfig {
            thinking: Some(false),
            reasoning_effort: Some("none".into()),
            max_output_tokens: 1234,
            ..ProviderConfig::default()
        },
        ProviderConfig {
            profile: Profile::OpenAi,
            ..ProviderConfig::default()
        },
    ] {
        let expected = serde_json::to_value(&config).unwrap();
        let c = ProviderCatalog::from_legacy(Some(config.clone()));
        let s = c.default.as_ref().unwrap();
        assert_eq!((&*s.provider_id, &*s.model_id), ("legacy", "default"));
        let resolved = c.resolve(s).unwrap();
        assert_eq!(serde_json::to_value(&resolved.config).unwrap(), expected);
        let messages = [json!({"role":"user","content":"hello"})];
        assert_eq!(
            build_request(&resolved.config, &messages, &[]).unwrap(),
            build_request(&config, &messages, &[]).unwrap()
        );
        assert!(resolved.transport.headers.is_empty() && resolved.transport.proxy.is_none());
    }
}

#[test]
fn strict_toml_rejects_duplicates_unknown_fields_and_catalog_bounds() {
    for text in [
        "oops = true",
        "[providers.p]\noops = true",
        "[providers.p.models.m]\noops = true",
        "[providers.p]\n[providers.p]",
        "[providers.p.models.m]\nwire_model='one'\nwire_model='two'",
    ] {
        assert!(toml::from_str::<ProviderCatalog>(text).is_err(), "{text}");
    }
    let mut c = ProviderCatalog::default();
    for index in 0..=MAX_PROVIDERS {
        c.providers
            .insert(index.to_string(), ProviderDefinition::default());
    }
    assert!(c.validate().is_err());
    let mut c = ProviderCatalog::from_legacy(Some(ProviderConfig::default()));
    for index in 0..MAX_MODELS {
        c.providers
            .get_mut("legacy")
            .unwrap()
            .models
            .insert(index.to_string(), ModelDefinition::default());
    }
    assert!(c.validate().is_err());
}

#[test]
fn sanitized_catalog_and_all_debug_surfaces_hide_transport_secrets() {
    let mut c = catalog();
    let p = c.providers.get_mut("first").unwrap();
    p.headers.insert(
        "x-client".into(),
        HeaderValueSource {
            value_env: Some("PRIVATE_HEADER_REFERENCE".into()),
        },
    );
    p.proxy = Some(ProxyConfig {
        url: Some("http://private-user:private-pass@localhost".into()),
        url_env: None,
    });
    p.base_url = "https://private-user:private-pass@example.invalid/?private-query".into();
    let debug = format!(
        "{c:?} {:?} {:?}",
        c.providers["first"], c.providers["first"].proxy
    );
    let safe = c.sanitized().to_string();
    for secret in [
        "PRIVATE_HEADER_REFERENCE",
        "private-user",
        "private-pass",
        "private-query",
    ] {
        assert!(!debug.contains(secret));
        assert!(!safe.contains(secret));
    }
}

// ---------------------------------------------------------------------------
// Credential file references are catalog configuration, never secrets: they
// round trip through TOML/JSON, are never read during validation, and the
// sanitized projection only reports whether one is configured.
// ---------------------------------------------------------------------------

#[cfg(windows)]
const KEY_FILE_PATH: &str = r"C:\run\pa-test\provider.key";
#[cfg(not(windows))]
const KEY_FILE_PATH: &str = "/run/pa-test/provider.key";

#[cfg(windows)]
const KEY_FILE_CATALOG: &str = r#"
[default]
provider_id = "file"
model_id = "m"
[providers.file]
name = "File provider"
profile = "open_ai"
base_url = "http://127.0.0.1:9/v1"
api_key_env = ""
api_key_file = 'C:\run\pa-test\provider.key'
[providers.file.models.m]
wire_model = "wire-file"
context_window = 32768
max_output_tokens = 1024
"#;

#[cfg(not(windows))]
const KEY_FILE_CATALOG: &str = r#"
[default]
provider_id = "file"
model_id = "m"
[providers.file]
name = "File provider"
profile = "open_ai"
base_url = "http://127.0.0.1:9/v1"
api_key_env = ""
api_key_file = "/run/pa-test/provider.key"
[providers.file.models.m]
wire_model = "wire-file"
context_window = 32768
max_output_tokens = 1024
"#;

#[test]
fn credential_file_reference_round_trips_and_validation_never_reads_it() {
    let mut catalog: ProviderCatalog = toml::from_str(KEY_FILE_CATALOG).unwrap();
    // The path deliberately does not exist: validation is structural only.
    catalog.validate().unwrap();
    let selection = catalog.default.clone().unwrap();
    let resolved = catalog.resolve(&selection).unwrap();
    assert_eq!(resolved.api_key_file, KEY_FILE_PATH);
    assert_eq!(resolved.config.api_key_env, "");

    // Editable JSON keeps the path so settings can round trip it.
    let json = serde_json::to_value(&catalog).unwrap();
    assert_eq!(json["providers"]["file"]["api_key_file"], KEY_FILE_PATH);
    let roundtrip: ProviderCatalog = serde_json::from_value(json).unwrap();
    assert_eq!(roundtrip.providers["file"].api_key_file, KEY_FILE_PATH);
    let sanitized = catalog.sanitized().to_string();
    assert!(sanitized.contains("\"api_key_file_configured\":true"));
    assert!(!sanitized.contains(KEY_FILE_PATH));

    // Empty path means not configured, for both serialize directions.
    catalog.providers.get_mut("file").unwrap().api_key_file = String::new();
    catalog.validate().unwrap();
    let json = serde_json::to_value(&catalog).unwrap();
    assert_eq!(json["providers"]["file"]["api_key_file"], "");
    let sanitized = catalog.sanitized().to_string();
    assert!(sanitized.contains("\"api_key_file_configured\":false"));
    assert!(!sanitized.contains("\"api_key_file\""));
}

#[test]
fn credential_file_reference_requires_an_absolute_bounded_path() {
    let mut catalog: ProviderCatalog = toml::from_str(KEY_FILE_CATALOG).unwrap();
    #[cfg(windows)]
    let (prefix, over_len, max_len) = (r"C:\", 4094, 4093);
    #[cfg(not(windows))]
    let (prefix, over_len, max_len) = ("/", 4096, 4095);
    for invalid in [
        "relative/provider.key".to_string(),
        "provider.key".to_string(),
        format!("{prefix}tmp/pa\0key"),
        format!("{prefix}{}", "a".repeat(over_len)),
    ] {
        catalog.providers.get_mut("file").unwrap().api_key_file = invalid;
        let error = catalog.validate().unwrap_err();
        assert_eq!(error.kind(), "configuration");
        assert_eq!(error.code(), "invalid_credential_file");
        assert!(!format!("{error} {error:?}").contains("provider.key"));
    }
    // The environment reference does not excuse an invalid file path.
    let provider = catalog.providers.get_mut("file").unwrap();
    provider.api_key_env = "PA_TEST_UNUSED_CREDENTIAL_ENV".into();
    provider.api_key_file = "relative.key".into();
    assert!(catalog.validate().is_err());

    let provider = catalog.providers.get_mut("file").unwrap();
    provider.api_key_file = format!("{prefix}{}", "b".repeat(max_len));
    provider.api_key_env = String::new();
    catalog.validate().unwrap();
}

#[test]
fn responses_profile_roundtrips_and_requires_deterministic_projection() {
    let text = r#"
[default]
provider_id = "responses"
model_id = "text"

[providers.responses]
name = "Responses provider"
profile = "open_ai_responses"
base_url = "https://api.openai.com/v1"
api_key_env = "PA_TEST_RESPONSES_KEY_MUST_NOT_BE_READ"

[providers.responses.models.text]
wire_model = "gpt-5"
context_window = 32768
max_output_tokens = 8192
"#;
    let catalog: ProviderCatalog = toml::from_str(text).unwrap();
    catalog.validate().unwrap();
    let resolved = catalog.resolve(catalog.default.as_ref().unwrap()).unwrap();
    assert_eq!(resolved.config.profile, Profile::OpenAiResponses);
    assert_eq!(resolved.config.model, "gpt-5");
    assert_eq!(resolved.config.endpoint().unwrap().path(), "/v1/responses");
    let body = build_request(
        &resolved.config,
        &[
            serde_json::json!({ "role": "system", "content": "system text" }),
            serde_json::json!({ "role": "user", "content": "user text" }),
        ],
        &[],
    )
    .unwrap();
    assert_eq!(body["instructions"], "system text");
    assert_eq!(body["input"][0]["role"], "user");
    assert!(body.get("messages").is_none());

    // Settings/catalog JSON roundtrip keeps the new profile and does not fall
    // back to a Chat profile.
    let encoded = serde_json::to_value(&catalog).unwrap();
    assert_eq!(
        encoded["providers"]["responses"]["profile"],
        "open_ai_responses"
    );
    let restored: ProviderCatalog = serde_json::from_value(encoded).unwrap();
    restored.validate().unwrap();
    assert_eq!(
        restored
            .resolve(restored.default.as_ref().unwrap())
            .unwrap()
            .config
            .profile,
        Profile::OpenAiResponses
    );
    // An unmapped custom default fails closed instead of dropping the
    // configured reasoning level.
    let thinking: ProviderCatalog = toml::from_str(
        r#"
[default]
provider_id = "responses"
model_id = "text"

[providers.responses]
name = "Responses provider"
profile = "open_ai_responses"
base_url = "https://api.openai.com/v1"

[providers.responses.models.text]
wire_model = "gpt-5"
thinking = true
thinking_levels = ["careful"]
default_thinking_level = "careful"
"#,
    )
    .unwrap();
    thinking.validate().unwrap();
    let error = thinking
        .resolve(thinking.default.as_ref().unwrap())
        .unwrap_err();
    assert_eq!(error.kind(), "unsupported");
    assert_eq!(error.code(), "unmapped_thinking_level");
}

#[test]
fn responses_reasoning_off_uses_only_the_declared_capability_when_no_level_is_selected() {
    let catalog: ProviderCatalog = serde_json::from_value(serde_json::json!({
        "default":{"provider_id":"test", "model_id":"off"},
        "providers":{"test":{"profile":"open_ai_responses","base_url":"http://127.0.0.1:9/v1","models":{
            "text":{"wire_model":"text-only"},
            "off":{"wire_model":"adaptive", "thinking":true},
            "on":{"wire_model":"adaptive", "thinking":true, "thinking_levels":["high"],
                  "default_thinking_level":"high", "thinking_level_map":{"high":{"reasoning_effort":"high"}}}
        }}}
    })).unwrap();
    catalog.validate().unwrap();
    for (model, thinking, effort, wire_effort) in [
        ("text", None, None, None),
        ("off", Some(false), None, Some("none")),
        ("on", None, Some("high"), Some("high")),
    ] {
        let selection = ModelSelection {
            provider_id: "test".into(),
            model_id: model.into(),
        };
        let resolved = catalog.resolve(&selection).unwrap();
        assert_eq!(resolved.config.thinking, thinking);
        assert_eq!(resolved.config.reasoning_effort.as_deref(), effort);
        let frozen = serde_json::to_value(&resolved.config).unwrap();
        let rebuilder: ProviderConfig = serde_json::from_value(frozen).unwrap();
        let body = build_request(
            &rebuilder,
            &[
                serde_json::json!({"role":"system","content":"system"}),
                serde_json::json!({"role":"user","content":"hello"}),
            ],
            &[],
        )
        .unwrap();
        assert_eq!(
            body.pointer("/reasoning/effort")
                .and_then(serde_json::Value::as_str),
            wire_effort
        );
        assert_eq!(body.get("include").is_some(), effort.is_some());
        if thinking == Some(false) {
            let restored = ProviderCatalog::from_legacy(Some(rebuilder));
            let resolved = restored
                .resolve(restored.default.as_ref().unwrap())
                .unwrap();
            assert!(resolved.capabilities.thinking);
            assert_eq!(resolved.config.thinking, Some(false));
            assert_eq!(resolved.config.reasoning_effort, None);
        }
    }
}

#[test]
fn anthropic_messages_profile_roundtrips_and_requires_deterministic_projection() {
    let text = r#"
[default]
provider_id = "anthropic"
model_id = "text"

[providers.anthropic]
name = "Anthropic provider"
profile = "anthropic_messages"
base_url = "https://api.anthropic.com/v1"
api_key_env = "PA_TEST_ANTHROPIC_KEY_MUST_NOT_BE_READ"

[providers.anthropic.models.text]
wire_model = "claude-sonnet-4-5"
context_window = 32768
max_output_tokens = 8192
"#;
    let catalog: ProviderCatalog = toml::from_str(text).unwrap();
    catalog.validate().unwrap();
    let resolved = catalog.resolve(catalog.default.as_ref().unwrap()).unwrap();
    assert_eq!(resolved.config.profile, Profile::AnthropicMessages);
    assert_eq!(resolved.config.model, "claude-sonnet-4-5");
    assert_eq!(resolved.config.endpoint().unwrap().path(), "/v1/messages");
    let body = build_request(
        &resolved.config,
        &[
            serde_json::json!({ "role": "system", "content": "system text" }),
            serde_json::json!({ "role": "user", "content": "user text" }),
        ],
        &[],
    )
    .unwrap();
    assert_eq!(body["system"], "system text");
    assert_eq!(body["messages"][0]["role"], "user");
    assert_eq!(
        body["messages"][0]["content"][0],
        serde_json::json!({ "type": "text", "text": "user text" })
    );
    assert_eq!(body["max_tokens"], 8_192);

    // Settings/catalog JSON roundtrip keeps the new profile and does not fall
    // back to a Chat profile.
    let encoded = serde_json::to_value(&catalog).unwrap();
    assert_eq!(
        encoded["providers"]["anthropic"]["profile"],
        "anthropic_messages"
    );
    let restored: ProviderCatalog = serde_json::from_value(encoded).unwrap();
    restored.validate().unwrap();
    assert_eq!(
        restored
            .resolve(restored.default.as_ref().unwrap())
            .unwrap()
            .config
            .profile,
        Profile::AnthropicMessages
    );

    // A declared thinking default fails closed instead of silently dropping
    // the unsupported thinking configuration.
    let thinking: ProviderCatalog = toml::from_str(
        r#"
[default]
provider_id = "anthropic"
model_id = "text"

[providers.anthropic]
name = "Anthropic provider"
profile = "anthropic_messages"
base_url = "https://api.anthropic.com/v1"

[providers.anthropic.models.text]
wire_model = "claude-sonnet-4-5"
thinking = true
thinking_levels = ["high"]
default_thinking_level = "high"
"#,
    )
    .unwrap();
    thinking.validate().unwrap();
    let error = thinking
        .resolve(thinking.default.as_ref().unwrap())
        .unwrap_err();
    assert_eq!(error.kind(), "unsupported");
    assert_eq!(error.code(), "anthropic_messages_reasoning_configuration");
}

#[test]
fn preset_settings_require_deepseek_and_one_search_supplier() {
    let mut catalog: ProviderCatalog = toml::from_str(CATALOG).unwrap();
    let provider = catalog.providers.get_mut("first").unwrap();
    provider.plugin = Some("deepseek".into());
    provider.web_search = true;
    catalog.validate().unwrap();
    let encoded = serde_json::to_value(&catalog).unwrap();
    let decoded: ProviderCatalog = serde_json::from_value(encoded).unwrap();
    assert_eq!(
        decoded.providers["first"].plugin.as_deref(),
        Some("deepseek")
    );
    let mut other = catalog.providers["first"].clone();
    other.models.clear();
    catalog.providers.insert("second-search".into(), other);
    assert!(catalog.validate().is_err());
    catalog.providers.get_mut("second-search").unwrap().enabled = false;
    catalog.validate().unwrap();
    catalog.providers.get_mut("first").unwrap().profile = super::super::chat::Profile::OpenAi;
    assert!(catalog.validate().is_err());
    catalog.providers.get_mut("first").unwrap().profile = super::super::chat::Profile::DeepSeek;
    catalog.providers.get_mut("first").unwrap().plugin = Some("unknown".into());
    assert!(catalog.validate().is_err());
}

#[test]
fn anthropic_modes_remain_explicit_through_catalog_legacy_and_actual_output_limits() {
    use crate::providers::chat::AnthropicThinking;
    for mode in [
        AnthropicThinking::Adaptive {},
        AnthropicThinking::Enabled {
            budget_tokens: 1024,
        },
    ] {
        let config = ProviderConfig {
            profile: Profile::AnthropicMessages,
            anthropic_thinking: Some(mode),
            reasoning_effort: Some("high".into()),
            max_output_tokens: 2048,
            ..Default::default()
        };
        let catalog = ProviderCatalog::from_legacy(Some(config.clone()));
        catalog.validate().unwrap();
        let selected = catalog.default.as_ref().unwrap();
        let actual = catalog.resolve(selected).unwrap().config;
        assert_eq!(
            serde_json::to_value(&actual).unwrap(),
            serde_json::to_value(&config).unwrap()
        );
        let bytes = serde_json::to_value(&catalog).unwrap();
        let restored: ProviderCatalog = serde_json::from_value(bytes.clone()).unwrap();
        assert_eq!(
            serde_json::to_value(restored.resolve(selected).unwrap().config).unwrap(),
            serde_json::to_value(&config).unwrap()
        );
        assert_eq!(serde_json::to_value(&restored).unwrap(), bytes);
        let mut bad = catalog.clone();
        let model = bad
            .providers
            .get_mut(&selected.provider_id)
            .unwrap()
            .models
            .get_mut(&selected.model_id)
            .unwrap();
        let level = model.default_thinking_level.clone().unwrap();
        model
            .thinking_level_map
            .get_mut(&level)
            .unwrap()
            .anthropic_thinking = Some(AnthropicThinking::Enabled {
            budget_tokens: 2048,
        });
        assert_eq!(
            bad.resolve(selected).unwrap_err().code(),
            "anthropic_thinking_budget"
        );
        bad.providers
            .get_mut(&selected.provider_id)
            .unwrap()
            .profile = Profile::OpenAiResponses;
        assert_eq!(
            bad.resolve(selected).unwrap_err().code(),
            "openai_responses_reasoning_configuration"
        );
    }
}

#[test]
fn responses_explicit_mapping_overrides_even_a_known_level() {
    let mut catalog = ProviderCatalog::from_legacy(Some(ProviderConfig {
        profile: Profile::OpenAiResponses,
        model: "explicit-model".into(),
        reasoning_effort: Some("medium".into()),
        ..ProviderConfig::default()
    }));
    let selection = catalog.default.clone().unwrap();
    assert_eq!(
        catalog
            .resolve(&selection)
            .unwrap()
            .config
            .reasoning_effort
            .as_deref(),
        Some("medium")
    );
    catalog
        .providers
        .get_mut("legacy")
        .unwrap()
        .models
        .get_mut("default")
        .unwrap()
        .thinking_level_map
        .get_mut("legacy")
        .unwrap()
        .thinking = Some(true);
    assert!(catalog.resolve(&selection).is_err());
    let model = catalog
        .providers
        .get_mut("legacy")
        .unwrap()
        .models
        .get_mut("default")
        .unwrap();
    model.thinking_level_map.clear();
    model.thinking_levels = vec!["high".into()];
    model.default_thinking_level = Some("high".into());
    assert_eq!(
        catalog
            .resolve(&selection)
            .unwrap()
            .config
            .reasoning_effort
            .as_deref(),
        Some("high")
    );
    catalog
        .providers
        .get_mut("legacy")
        .unwrap()
        .models
        .get_mut("default")
        .unwrap()
        .thinking_level_map
        .insert(
            "high".into(),
            ThinkingLevelMapping {
                thinking: None,
                reasoning_effort: Some("medium".into()),
                ..Default::default()
            },
        );
    assert_eq!(
        catalog
            .resolve(&selection)
            .unwrap()
            .config
            .reasoning_effort
            .as_deref(),
        Some("medium")
    );
    let encoded = serde_json::to_value(&catalog).unwrap();
    let decoded: ProviderCatalog = serde_json::from_value(encoded).unwrap();
    assert_eq!(
        decoded
            .resolve(&selection)
            .unwrap()
            .config
            .reasoning_effort
            .as_deref(),
        Some("medium")
    );
}

#[test]
fn search_allow_v2_binds_canonical_transport_references_without_reading_env() {
    use crate::providers::registry::ProviderRegistry;
    use sha2::{Digest, Sha256};
    let mut catalog: ProviderCatalog = serde_json::from_value(json!({"providers": {"search": {
        "profile":"deep_seek", "web_search":true, "base_url":"https://search.example/v1",
        "headers":{"X-Zeta":{"value_env":"PA_MISSING_ZETA"},"X-Alpha":{"value_env":"PA_MISSING_ALPHA"}},
        "proxy":{"url":"HTTPS://Proxy.Example:443"}
    }}})).unwrap();
    let review = serde_json::to_value(
        ProviderRegistry::new(catalog.clone())
            .unwrap()
            .search_policy_review()
            .unwrap(),
    )
    .unwrap();
    let scope = json!({"headers":{"x-alpha":"PA_MISSING_ALPHA","x-zeta":"PA_MISSING_ZETA"},"proxy":{"url":"https://proxy.example/"}});
    assert_eq!(review["transport"], scope);
    let identity = serde_json::to_vec(&(
        "pa-search-trust-v2",
        "search",
        Profile::DeepSeek,
        "https://search.example/v1/tools/search",
        &scope,
    ))
    .unwrap();
    assert_eq!(
        review["binding_sha256"],
        format!("{:x}", Sha256::digest(identity))
    );
    catalog
        .providers
        .get_mut("search")
        .unwrap()
        .web_search_policy = Some(SearchPolicy::Allow {
        binding_sha256: review["binding_sha256"].as_str().unwrap().into(),
    });
    catalog.validate().unwrap();
    let mut equivalent = serde_json::to_value(&catalog).unwrap();
    equivalent["providers"]["search"]["headers"] = json!({"x-alpha":{"value_env":"PA_MISSING_ALPHA"},"x-zeta":{"value_env":"PA_MISSING_ZETA"}});
    equivalent["providers"]["search"]["proxy"] = json!({"url":"https://proxy.example/"});
    serde_json::from_value::<ProviderCatalog>(equivalent)
        .unwrap()
        .validate()
        .unwrap();
    for (field, changed) in [
        ("headers", json!({})),
        (
            "headers",
            json!({"X-Zeta":{"value_env":"PA_MISSING_ZETA"},"X-Alpha":{"value_env":"ROTATED_REFERENCE"}}),
        ),
        (
            "headers",
            json!({"X-Zeta":{"value_env":"PA_MISSING_ZETA"},"X-Alpha":{"value_env":"PA_MISSING_ALPHA"},"X-Extra":{"value_env":"EXTRA"}}),
        ),
        ("proxy", json!(null)),
        ("proxy", json!({"url":"http://proxy.example/"})),
        ("proxy", json!({"url":"https://other.example/"})),
        ("proxy", json!({"url_env":"PA_MISSING_PROXY"})),
    ] {
        let mut changed_catalog = serde_json::to_value(&catalog).unwrap();
        changed_catalog["providers"]["search"][field] = changed;
        let changed_catalog: ProviderCatalog = serde_json::from_value(changed_catalog).unwrap();
        assert_eq!(
            changed_catalog.validate().unwrap_err().code(),
            "search_policy_binding_mismatch"
        );
    }
    let provider = catalog.providers.get_mut("search").unwrap();
    provider.web_search_policy = None;
    provider.proxy = Some(serde_json::from_value(json!({"url_env":"PA_MISSING_PROXY"})).unwrap());
    let review = ProviderRegistry::new(catalog.clone())
        .unwrap()
        .search_policy_review()
        .unwrap();
    catalog
        .providers
        .get_mut("search")
        .unwrap()
        .web_search_policy = Some(SearchPolicy::Allow {
        binding_sha256: review.binding_sha256,
    });
    // Rebuilding with the same ENV reference is pure, regardless of the backing
    // secret's rotation. A different reference requires a new confirmation.
    catalog.validate().unwrap();
    catalog
        .providers
        .get_mut("search")
        .unwrap()
        .proxy
        .as_mut()
        .unwrap()
        .url_env = Some("PA_OTHER_PROXY".into());
    assert_eq!(
        catalog.validate().unwrap_err().code(),
        "search_policy_binding_mismatch"
    );
}

#[test]
fn search_allow_binds_provider_profile_and_canonical_endpoint() {
    use crate::providers::registry::ProviderRegistry;

    let mut catalog = ProviderCatalog::default();
    catalog.providers.insert(
        "search".into(),
        ProviderDefinition {
            profile: Profile::DeepSeek,
            web_search: true,
            base_url: "https://search.example/v1/".into(),
            ..ProviderDefinition::default()
        },
    );
    assert!(
        serde_json::to_value(&catalog).unwrap()["providers"]["search"]
            .get("web_search_policy")
            .is_none()
    );
    let review = ProviderRegistry::new(catalog.clone())
        .unwrap()
        .search_policy_review()
        .unwrap();
    let binding_sha256 = review.binding_sha256.clone();
    assert_eq!(
        serde_json::to_value(review).unwrap()["endpoint"],
        "https://search.example/v1/tools/search"
    );
    catalog
        .providers
        .get_mut("search")
        .unwrap()
        .web_search_policy = Some(SearchPolicy::Allow { binding_sha256 });
    catalog.validate().unwrap();

    let mut equivalent = catalog.clone();
    let provider = equivalent.providers.get_mut("search").unwrap();
    provider.base_url = "https://search.example:443/v1/chat/completions".into();
    provider.api_key_env = "ROTATED_REFERENCE".into();
    equivalent.validate().unwrap();
    for base_url in [
        "https://other.example/v1",
        "https://search.example/another/v1",
        "http://search.example/v1",
    ] {
        let mut changed = catalog.clone();
        changed.providers.get_mut("search").unwrap().base_url = base_url.into();
        assert_eq!(
            changed.validate().unwrap_err().code(),
            "search_policy_binding_mismatch"
        );
    }
    let mut renamed = catalog.clone();
    let provider = renamed.providers.remove("search").unwrap();
    renamed.providers.insert("other".into(), provider);
    assert_eq!(
        renamed.validate().unwrap_err().code(),
        "search_policy_binding_mismatch"
    );
    let mut changed = catalog.clone();
    changed.providers.get_mut("search").unwrap().profile = Profile::OpenAi;
    assert!(changed.validate().is_err());
    let mut disabled = catalog.clone();
    disabled.providers.get_mut("search").unwrap().web_search = false;
    assert_eq!(
        disabled.validate().unwrap_err().code(),
        "search_policy_requires_enabled_search"
    );

    for bad in [
        json!(null),
        json!({"mode":"ask"}),
        json!({"mode":"allow","binding_sha256":"a".repeat(64),"extra":true}),
    ] {
        let mut value = serde_json::to_value(&catalog).unwrap();
        value["providers"]["search"]["web_search_policy"] = bad;
        assert!(serde_json::from_value::<ProviderCatalog>(value).is_err());
    }
}

#[test]
fn legacy_toml_preserves_only_configured_reasoning_across_catalog_round_trip() {
    for (profile, expected_mode, fields, active) in [
        ("open_ai", "chat_effort", "", false),
        ("open_ai", "chat_effort", "reasoning_effort = 'xhigh'", true),
        ("open_ai_responses", "responses_effort", "", false),
        (
            "open_ai_responses",
            "responses_effort",
            "thinking = false",
            false,
        ),
        (
            "open_ai_responses",
            "responses_effort",
            "reasoning_effort = 'none'",
            true,
        ),
        (
            "open_ai_responses",
            "responses_effort",
            "reasoning_effort = 'high'",
            true,
        ),
        (
            "anthropic_messages",
            "anthropic_thinking",
            "anthropic_thinking = { type = 'adaptive' }",
            true,
        ),
        (
            "anthropic_messages",
            "anthropic_thinking",
            "anthropic_thinking = { type = 'enabled', budget_tokens = 1024 }\nreasoning_effort = 'high'",
            true,
        ),
    ] {
        let input = format!(
            "[provider]\nprofile = '{profile}'\nbase_url = 'https://example.invalid/v1'\nmodel = 'fixture'\nmax_output_tokens = 4096\n{fields}"
        );
        let config: crate::config::Config = toml::from_str(&input).unwrap();
        let original = config.provider.as_ref().unwrap();
        original.validate().unwrap();
        let catalog = config.effective_catalog().unwrap();
        let restored: ProviderCatalog =
            serde_json::from_value(serde_json::to_value(catalog).unwrap()).unwrap();
        let selected = restored.default.as_ref().unwrap();
        let levels = restored.selectable_thinking_levels(selected).unwrap();
        let expected = if active { vec!["legacy"] } else { vec![] };
        assert_eq!(levels, expected, "{profile} {fields}");
        let description = restored.thinking_description(selected, &levels).unwrap();
        assert_eq!(description["mode"], expected_mode);
        assert_eq!(description["declared_levels"], serde_json::json!(expected));
        assert_eq!(
            description["selectable_levels"],
            serde_json::json!(expected)
        );
        assert_eq!(
            description["default_level"],
            serde_json::json!(active.then_some("legacy"))
        );
        for choice in [None, active.then_some("legacy")] {
            let frozen = restored
                .resolve_with_thinking(selected, choice)
                .unwrap()
                .config;
            assert_eq!(frozen.profile, original.profile);
            assert_eq!(frozen.thinking, original.thinking);
            assert_eq!(frozen.reasoning_effort, original.reasoning_effort);
            assert!(frozen.anthropic_thinking == original.anthropic_thinking);
        }
    }
}

#[test]
fn declared_openai_levels_resolve_with_same_name_defaults_and_explicit_overrides() {
    for profile in [Profile::OpenAi, Profile::OpenAiResponses] {
        let mut catalog = ProviderCatalog::from_legacy(Some(ProviderConfig {
            profile,
            model: "fixture".into(),
            ..ProviderConfig::default()
        }));
        let selected = catalog.default.clone().unwrap();
        let messages = [
            json!({"role":"system","content":"test instructions"}),
            json!({"role":"user","content":"hello"}),
        ];
        let body =
            build_request(&catalog.resolve(&selected).unwrap().config, &messages, &[]).unwrap();
        assert!(body.get("reasoning").is_none() && body.get("reasoning_effort").is_none());
        {
            let model = catalog
                .providers
                .get_mut("legacy")
                .unwrap()
                .models
                .get_mut("default")
                .unwrap();
            model.thinking = true;
            model.thinking_levels = [
                "low", "medium", "xhigh", "none", "careful", "high", "invalid",
            ]
            .map(str::to_owned)
            .into();
            model.thinking_level_map = BTreeMap::from([
                (
                    "careful".into(),
                    ThinkingLevelMapping {
                        reasoning_effort: Some("low".into()),
                        ..Default::default()
                    },
                ),
                (
                    "high".into(),
                    ThinkingLevelMapping {
                        reasoning_effort: Some("medium".into()),
                        ..Default::default()
                    },
                ),
                (
                    "invalid".into(),
                    ThinkingLevelMapping {
                        thinking: Some(true),
                        ..Default::default()
                    },
                ),
            ]);
        }
        let no_default = catalog.resolve(&selected).unwrap().config;
        assert!(no_default.reasoning_effort.is_none());
        assert_eq!(
            no_default.thinking,
            (profile == Profile::OpenAiResponses).then_some(false)
        );
        let model = catalog
            .providers
            .get_mut("legacy")
            .unwrap()
            .models
            .get_mut("default")
            .unwrap();
        model.default_thinking_level = Some("medium".into());
        let levels = catalog.selectable_thinking_levels(&selected).unwrap();
        assert_eq!(
            levels,
            ["low", "medium", "xhigh", "none", "careful", "high"]
        );
        assert_eq!(
            catalog.thinking_description(&selected, &levels).unwrap()["default_level"],
            "medium"
        );
        assert!(
            catalog
                .resolve_with_thinking(&selected, Some("minimal"))
                .is_err()
        );
        assert!(
            catalog
                .resolve_with_thinking(&selected, Some("invalid"))
                .is_err()
        );
        for (choice, effort) in [
            (None, "medium"),
            (Some("xhigh"), "xhigh"),
            (Some("careful"), "low"),
            (Some("high"), "medium"),
            (Some("none"), "none"),
        ] {
            let cfg = catalog
                .resolve_with_thinking(&selected, choice)
                .unwrap()
                .config;
            let body = build_request(&cfg, &messages, &[]).unwrap();
            if profile == Profile::OpenAi {
                assert_eq!(body["reasoning_effort"], effort);
                assert!(body.get("reasoning").is_none() && body.get("include").is_none());
            } else {
                assert_eq!(body["reasoning"]["effort"], effort);
                assert_eq!(body.get("include").is_some(), effort != "none");
                assert!(body.get("reasoning_effort").is_none());
            }
            assert!(body.get("thinking").is_none());
        }
        let unchanged = serde_json::to_value(&catalog).unwrap();
        assert!(
            unchanged["providers"]["legacy"]["models"]["default"]["thinking_level_map"]
                .get("medium")
                .is_none()
        );
    }
}

#[test]
fn responses_implicit_none_does_not_admit_protected_capabilities() {
    for (dynamic, updates, code) in [
        (true, false, "responses_dynamic_tools_requires_effort"),
        (
            false,
            true,
            "responses_configuration_updates_requires_effort",
        ),
    ] {
        let mut catalog = ProviderCatalog::from_legacy(Some(ProviderConfig {
            profile: Profile::OpenAiResponses,
            ..ProviderConfig::default()
        }));
        let selected = catalog.default.clone().unwrap();
        let model = catalog
            .providers
            .get_mut("legacy")
            .unwrap()
            .models
            .get_mut("default")
            .unwrap();
        model.thinking = true;
        model.thinking_levels = vec!["none".into(), "medium".into()];
        model.default_thinking_level = Some("none".into());
        model.responses_dynamic_tools = dynamic;
        model.responses_configuration_updates = updates;
        assert_eq!(catalog.resolve(&selected).unwrap_err().code(), code);
        assert!(
            catalog
                .resolve_with_thinking(&selected, Some("medium"))
                .is_ok()
        );
    }
}
