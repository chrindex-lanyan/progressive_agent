use super::*;
use crate::providers::catalog::{ContextWindowSource, MaxOutputSource};
#[test]
fn manual_catalog_and_prompt_overrides_validate_without_credentials() {
    let config = from_toml(
        r#"
[catalog]
default={provider_id="local",model_id="fast"}
[catalog.providers.local]
name="Local fixture"
profile="open_ai"
base_url="http://127.0.0.1:1/v1"
api_key_env="PA_NEVER_READ_DURING_VALIDATION"
[catalog.providers.local.models.fast]
wire_model="fixture/model"
context_window=32768
max_output_tokens=1024
[prompts]
global=" global exact "
workspace="workspace exact"
"#,
    )
    .unwrap();
    config.validate().unwrap();
    let catalog = config.effective_catalog().unwrap();
    let selection = catalog.default.clone().unwrap();
    assert_eq!(selection.provider_id, "local");
    assert_eq!(selection.model_id, "fast");
    assert_eq!(
        catalog.resolve(&selection).unwrap().config.model,
        "fixture/model"
    );
    assert_eq!(config.prompts.global.as_deref(), Some(" global exact "));
    assert_eq!(
        crate::prompts::resolve(&config.prompts, None)
            .unwrap()
            .content,
        "workspace exact"
    );
}
#[test]
fn legacy_and_catalog_cannot_silently_compete() {
    let mut config = Config::default();
    config.provider = Some(crate::providers::chat::ProviderConfig::default());
    config.catalog =
        crate::providers::catalog::ProviderCatalog::from_legacy(config.provider.clone());
    assert!(config.validate().is_err());
    config.catalog = Default::default();
    assert!(config.validate().is_ok());
    assert_eq!(
        config
            .effective_catalog()
            .unwrap()
            .default
            .unwrap()
            .provider_id,
        "legacy"
    );
}

#[test]
fn effective_legacy_catalog_marks_only_some_budget_as_legacy() {
    for (budget, window, source) in [
        (None, 1_000_000, ContextWindowSource::DefaultFallback),
        (
            Some(32_768),
            32_768,
            ContextWindowSource::LegacyHarnessBudget,
        ),
    ] {
        let mut config = Config {
            provider: Some(crate::providers::chat::ProviderConfig::default()),
            ..Default::default()
        };
        config.runtime.context_budget_tokens = budget;
        let catalog = config.effective_catalog().unwrap();
        let capabilities = catalog
            .resolve(catalog.default.as_ref().unwrap())
            .unwrap()
            .capabilities;
        assert_eq!(capabilities.context_window, window);
        assert_eq!(capabilities.context_window_source, source);
        assert_eq!(
            capabilities.max_output_source,
            MaxOutputSource::DefaultFallback
        );
    }
}

#[test]
fn catalog_and_prompts_debug_do_not_echo_private_configuration() {
    let mut config = Config::default();
    config.prompts.global = Some("PRIVATE_SYSTEM_BODY".into());
    config.prompts.workspace = Some("PRIVATE_WORKSPACE_BODY".into());
    config.catalog = crate::providers::catalog::ProviderCatalog::from_legacy(Some(
        crate::providers::chat::ProviderConfig {
            base_url: "https://PRIVATE_PROVIDER.example/v1".into(),
            api_key_env: "PRIVATE_KEY_REFERENCE".into(),
            ..Default::default()
        },
    ));
    let debug = format!("{config:?}");
    for needle in [
        "PRIVATE_SYSTEM_BODY",
        "PRIVATE_WORKSPACE_BODY",
        "PRIVATE_PROVIDER",
        "PRIVATE_KEY_REFERENCE",
    ] {
        assert!(!debug.contains(needle));
    }
    config.prompts.workspace = Some("PRIVATE_TOO_LONG".repeat(20000));
    assert!(!format!("{:#}", config.validate().unwrap_err()).contains("PRIVATE_TOO_LONG"));
}
