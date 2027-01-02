//! Manual M1 catalog. No discovery, credentials lookup, network, or permissions.
//!
//! TOML uses [default], [providers.<id>], [providers.<id>.models.<id>],
//! [providers.<id>.headers.<name>] and [providers.<id>.proxy]. Header sources
//! are { value_env = "ENV_NAME" } only; proxies are
//! { url = "http://localhost:8080" } OR { url_env = "PROXY_ENV" }.
//! Thinking maps use [providers.<id>.models.<id>.thinking_level_map.<level>]
//! with optional thinking/reasoning_effort fields. Missing default means no
//! explicit thinking override, NOT an inferred enablement from capability data.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

pub use super::chat::{HeaderValueSource, ProxyConfig, TransportConfig};
use super::chat::{Profile, ProviderConfig, ProviderError, fail};
use crate::journal::ModelSelection;

pub(crate) const MAX_PROVIDERS: usize = 128;
pub(crate) const MAX_MODELS: usize = 1024;
pub(crate) const MAX_ID_BYTES: usize = 128;
pub(crate) const MAX_LABEL_BYTES: usize = 512;
pub(crate) const MAX_BASE_URL_BYTES: usize = 4096;
pub(crate) const MAX_KEY_FILE_BYTES: usize = 4096;
pub(crate) const MAX_LEVELS: usize = 32;
pub(crate) const MAX_TOKENS: u32 = 16_777_216;
pub(crate) const DEFAULT_OUTPUT_TOKENS: u32 = 128 * 1024;
pub(crate) const MAX_TIMEOUT_MS: u64 = 86_400_000;

/// Canonical validation limits exposed read-only to the settings UI.
pub(crate) fn limits() -> Value {
    json!({
        "max_providers": MAX_PROVIDERS,
        "max_models": MAX_MODELS,
        "max_id_bytes": MAX_ID_BYTES,
        "max_label_bytes": MAX_LABEL_BYTES,
        "max_base_url_bytes": MAX_BASE_URL_BYTES,
        "max_api_key_file_bytes": MAX_KEY_FILE_BYTES,
        "max_timeout_ms": MAX_TIMEOUT_MS,
        "max_tokens": MAX_TOKENS,
        "default_output_tokens": DEFAULT_OUTPUT_TOKENS,
        "max_levels": MAX_LEVELS,
    })
}

pub use super::search::SearchPolicy;

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct ProviderCatalog {
    pub default: Option<ModelSelection>,
    pub providers: BTreeMap<String, ProviderDefinition>,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct ProviderDefinition {
    pub name: String,
    pub enabled: bool,
    pub profile: Profile,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plugin: Option<String>,
    /// Explicit protocol opt-in. Unversioned catalogs keep v1 and their original digest.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_version: Option<u16>,
    /// Non-secret alias of a plugin-managed account, never an API credential.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account_ref: Option<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub web_search: bool,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "super::search::deserialize_policy"
    )]
    pub web_search_policy: Option<SearchPolicy>,
    pub base_url: String,
    /// Environment variable name carrying the credential. Empty means no
    /// environment reference; a provider may then read `api_key_file`.
    pub api_key_env: String,
    /// Absolute path to a 0600 credential file. Empty means not configured.
    /// The path is configuration, never a secret, and is not read during
    /// catalog validation.
    pub api_key_file: String,
    pub connect_timeout_ms: u64,
    pub idle_timeout_ms: u64,
    pub total_timeout_ms: u64,
    pub headers: BTreeMap<String, HeaderValueSource>,
    pub proxy: Option<ProxyConfig>,
    pub models: BTreeMap<String, ModelDefinition>,
}

impl Default for ProviderDefinition {
    fn default() -> Self {
        let c = ProviderConfig::default();
        Self {
            name: String::new(),
            enabled: true,
            profile: c.profile,
            plugin: None,
            provider_version: None,
            account_ref: None,
            web_search: false,
            web_search_policy: None,
            base_url: c.base_url,
            api_key_env: c.api_key_env,
            api_key_file: String::new(),
            connect_timeout_ms: c.connect_timeout_ms,
            idle_timeout_ms: c.idle_timeout_ms,
            total_timeout_ms: c.total_timeout_ms,
            headers: BTreeMap::new(),
            proxy: None,
            models: BTreeMap::new(),
        }
    }
}

#[derive(Clone, Serialize)]
pub struct ModelDefinition {
    pub wire_model: String,
    pub label: String,
    pub enabled: bool,
    /// Input limit, independently bounded from output tokens.
    pub context_window: u32,
    #[serde(skip)]
    pub(crate) legacy_context: bool,
    #[serde(skip)]
    pub(crate) context_window_source: ContextWindowSource,
    /// Declared output ceiling; output_tokens is the concrete request budget.
    pub max_output_tokens: u32,
    #[serde(skip)]
    pub(crate) max_output_source: MaxOutputSource,
    pub output_tokens: Option<u32>,
    pub vision: bool,
    /// Explicit activation is separate from a stored capability declaration.
    pub vision_enabled: bool,
    pub thinking: bool,
    pub thinking_levels: Vec<String>,
    pub default_thinking_level: Option<String>,
    pub thinking_level_map: BTreeMap<String, ThinkingLevelMapping>,
    /// Explicit opt-in for Anthropic Messages endpoints that omit thinking signatures.
    pub anthropic_allow_empty_signature: bool,
    /// Opt in only for endpoints supporting additional_tools and allowed_tools.
    pub responses_dynamic_tools: bool,
    /// Opt in only for confirmed configuration_update support.
    pub responses_configuration_updates: bool,
    /// Opt in to stateless replay of complete reasoning items without encryption.
    pub responses_unencrypted_reasoning_replay: bool,
    /// Metadata only: this does not authorize any tool.
    pub tools: bool,
}

impl Default for ModelDefinition {
    fn default() -> Self {
        Self {
            wire_model: ProviderConfig::default().model,
            label: String::new(),
            enabled: true,
            context_window: 1000000,
            legacy_context: false,
            context_window_source: ContextWindowSource::DefaultFallback,
            max_output_tokens: 128000,
            max_output_source: MaxOutputSource::DefaultFallback,
            output_tokens: None,
            vision: false,
            vision_enabled: false,
            responses_dynamic_tools: false,
            responses_configuration_updates: false,
            responses_unencrypted_reasoning_replay: false,
            anthropic_allow_empty_signature: false,
            thinking: false,
            thinking_levels: Vec::new(),
            default_thinking_level: None,
            thinking_level_map: BTreeMap::new(),
            tools: true,
        }
    }
}

/// Deserialization shadow that retains whether token limits were explicitly
/// configured. Numeric equality must never decide provenance: an explicitly
/// declared fallback-sized limit is still a declaration.
#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
struct ModelDefinitionFields {
    wire_model: String,
    label: String,
    enabled: bool,
    #[serde(default, deserialize_with = "deserialize_explicit_u32")]
    context_window: Option<u32>,
    #[serde(default, deserialize_with = "deserialize_explicit_u32")]
    max_output_tokens: Option<u32>,
    output_tokens: Option<u32>,
    vision: bool,
    vision_enabled: bool,
    thinking: bool,
    thinking_levels: Vec<String>,
    default_thinking_level: Option<String>,
    thinking_level_map: BTreeMap<String, ThinkingLevelMapping>,
    responses_dynamic_tools: bool,
    responses_configuration_updates: bool,
    responses_unencrypted_reasoning_replay: bool,
    anthropic_allow_empty_signature: bool,
    tools: bool,
}

impl Default for ModelDefinitionFields {
    fn default() -> Self {
        let model = ModelDefinition::default();
        Self {
            wire_model: model.wire_model,
            label: model.label,
            enabled: model.enabled,
            context_window: None,
            max_output_tokens: None,
            output_tokens: model.output_tokens,
            vision: model.vision,
            vision_enabled: model.vision_enabled,
            thinking: model.thinking,
            thinking_levels: model.thinking_levels,
            default_thinking_level: model.default_thinking_level,
            thinking_level_map: model.thinking_level_map,
            responses_dynamic_tools: model.responses_dynamic_tools,
            responses_configuration_updates: model.responses_configuration_updates,
            responses_unencrypted_reasoning_replay: model.responses_unencrypted_reasoning_replay,
            anthropic_allow_empty_signature: model.anthropic_allow_empty_signature,
            tools: model.tools,
        }
    }
}

/// Missing uses the outer Option's default; a present value, including null,
/// must still satisfy the original u32 field type.
fn deserialize_explicit_u32<'de, D>(deserializer: D) -> Result<Option<u32>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    u32::deserialize(deserializer).map(Some)
}

impl<'de> Deserialize<'de> for ModelDefinition {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let fields = ModelDefinitionFields::deserialize(deserializer)?;
        let defaults = Self::default();
        Ok(Self {
            wire_model: fields.wire_model,
            label: fields.label,
            enabled: fields.enabled,
            context_window: fields.context_window.unwrap_or(defaults.context_window),
            // Only the legacy constructors may apply a legacy input budget.
            legacy_context: false,
            context_window_source: if fields.context_window.is_some() {
                ContextWindowSource::Declared
            } else {
                ContextWindowSource::DefaultFallback
            },
            max_output_tokens: fields
                .max_output_tokens
                .unwrap_or(defaults.max_output_tokens),
            max_output_source: if fields.max_output_tokens.is_some() {
                MaxOutputSource::Declared
            } else {
                MaxOutputSource::DefaultFallback
            },
            output_tokens: fields.output_tokens,
            vision: fields.vision,
            vision_enabled: fields.vision_enabled,
            thinking: fields.thinking,
            thinking_levels: fields.thinking_levels,
            default_thinking_level: fields.default_thinking_level,
            thinking_level_map: fields.thinking_level_map,
            responses_dynamic_tools: fields.responses_dynamic_tools,
            responses_configuration_updates: fields.responses_configuration_updates,
            responses_unencrypted_reasoning_replay: fields.responses_unencrypted_reasoning_replay,
            anthropic_allow_empty_signature: fields.anthropic_allow_empty_signature,
            tools: fields.tools,
        })
    }
}

#[derive(Clone, Default, PartialEq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct ThinkingLevelMapping {
    pub thinking: Option<bool>,
    pub reasoning_effort: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub anthropic_thinking: Option<super::chat::AnthropicThinking>,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ModelCapabilities {
    pub context_window: u32,
    #[serde(default)]
    pub context_window_source: ContextWindowSource,
    pub max_output_tokens: u32,
    #[serde(default)]
    pub max_output_source: MaxOutputSource,
    pub vision: bool,
    pub thinking: bool,
    pub thinking_levels: Vec<String>,
    pub default_thinking_level: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub anthropic_allow_empty_signature: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub responses_dynamic_tools: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub responses_configuration_updates: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub responses_unencrypted_reasoning_replay: bool,
    #[serde(default = "default_tools")]
    pub tools: bool,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ContextWindowSource {
    // Historical persisted capabilities had no source and were declarations.
    #[default]
    Declared,
    LegacyHarnessBudget,
    DefaultFallback,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MaxOutputSource {
    // Historical persisted capabilities had no source and were declarations.
    #[default]
    Declared,
    LegacyHarnessBudget,
    DefaultFallback,
}

fn default_tools() -> bool {
    true
}

#[derive(Clone)]
pub struct ResolvedModel {
    pub selection: ModelSelection,
    pub config: ProviderConfig,
    pub transport: TransportConfig,
    pub capabilities: ModelCapabilities,
    /// Credential file reference carried out of the catalog. It is a path, not
    /// a secret, and it never participates in a persisted request snapshot.
    pub api_key_file: String,
}

pub(crate) fn valid_id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= MAX_ID_BYTES
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
}

fn valid_label(s: &str) -> bool {
    s.len() <= MAX_LABEL_BYTES && !s.chars().any(char::is_control)
}

impl ProviderDefinition {
    pub(super) fn transport(&self) -> TransportConfig {
        TransportConfig {
            headers: self.headers.clone(),
            proxy: self.proxy.clone(),
        }
    }

    pub(super) fn config(&self, model: &ModelDefinition) -> ProviderConfig {
        ProviderConfig {
            profile: self.profile,
            base_url: self.base_url.clone(),
            model: model.wire_model.clone(),
            provider_v2: self
                .plugin
                .as_ref()
                .filter(|_| self.provider_version == Some(2))
                .map(|plugin| pa_plugin_protocol::provider::v2::Route {
                    plugin: plugin.clone(),
                    account_ref: self.account_ref.clone(),
                    // Bind replay to configured references, never to secret bytes or to the
                    // current availability of an environment variable during offline replay.
                    key_ref_sha256: self.account_ref.is_none().then(|| {
                        let digest = Sha256::new()
                            .chain_update(self.api_key_env.as_bytes())
                            .chain_update([0])
                            .chain_update(self.api_key_file.as_bytes())
                            .finalize();
                        format!("{digest:x}")
                    }),
                }),
            api_key_env: if self.account_ref.is_some() {
                String::new()
            } else {
                self.api_key_env.clone()
            },
            max_output_tokens: model.output_reserve(),
            max_output_tokens_declared: matches!(
                model.max_output_source,
                MaxOutputSource::Declared
            ),
            thinking: None,
            reasoning_effort: None,
            anthropic_thinking: None,
            vision_enabled: model.vision_enabled,
            responses_dynamic_tools: model.responses_dynamic_tools,
            responses_configuration_updates: model.responses_configuration_updates,
            responses_unencrypted_reasoning_replay: model.responses_unencrypted_reasoning_replay,
            anthropic_allow_empty_signature: model.anthropic_allow_empty_signature,
            connect_timeout_ms: self.connect_timeout_ms,
            idle_timeout_ms: self.idle_timeout_ms,
            total_timeout_ms: self.total_timeout_ms,
        }
    }

    /// Structural credential reference validation. Never opens the file: an
    /// operator may save a catalog before the key file exists, and a missing or
    /// unreadable file stays a resolve-time NOT_READY.
    fn validate_credential_reference(&self) -> Result<(), ProviderError> {
        if self.api_key_file.is_empty() {
            return Ok(());
        }
        if self.api_key_file.len() > MAX_KEY_FILE_BYTES
            || self.api_key_file.contains('\0')
            || !Path::new(&self.api_key_file).is_absolute()
        {
            return Err(fail("configuration", "invalid_credential_file"));
        }
        Ok(())
    }

    pub(super) fn quota_kind(&self) -> Option<&'static str> {
        use crate::plugin_registry::{PRESET_CODING_PLANS_ID, PRESET_OPENAI_OAUTH_ID};
        if !self.enabled || self.provider_version != Some(2) {
            return None;
        }
        match (self.plugin.as_deref()?, self.base_url.trim_end_matches('/')) {
            (PRESET_OPENAI_OAUTH_ID, _) => Some("openai-oauth"),
            (PRESET_CODING_PLANS_ID, "https://api.minimax.cn/anthropic/v1") => {
                Some("minimax-m-plan")
            }
            (PRESET_CODING_PLANS_ID, "https://api.kimi.com/coding/v1") => Some("kimi-code"),
            _ => None,
        }
    }

    fn sanitized(&self) -> Value {
        let models: BTreeMap<_, _> = self
            .models
            .iter()
            .map(|(id, model)| (id, model.sanitized()))
            .collect();
        let mut value = json!({ "name": self.name, "enabled": self.enabled, "profile": self.profile,
            "plugin":self.plugin,"web_search":self.web_search,
            "base_url": "[redacted; use configured endpoint]", "api_key_env": self.api_key_env,
            "api_key_file_configured": !self.api_key_file.is_empty(),
            "connect_timeout_ms": self.connect_timeout_ms, "idle_timeout_ms": self.idle_timeout_ms,
            "total_timeout_ms": self.total_timeout_ms,
            "transport": self.transport().sanitized(), "models": models });
        if let Some(kind) = self.quota_kind() {
            value["quota_kind"] = json!(kind);
        }
        if let Some(version) = self.provider_version {
            value["provider_version"] = json!(version);
        }
        if self.account_ref.is_some() {
            value["api_key_env"] = json!("");
        }
        value
    }
}

impl ModelDefinition {
    pub(crate) fn output_reserve(&self) -> u32 {
        self.output_tokens.unwrap_or_else(|| {
            let fallback = self.max_output_tokens.min(DEFAULT_OUTPUT_TOKENS);
            if self.max_output_source == MaxOutputSource::DefaultFallback {
                fallback.min((self.context_window / 4).max(1))
            } else {
                fallback
            }
        })
    }

    pub(super) fn deepseek_level<'a>(
        &'a self,
        level: &'a str,
    ) -> Result<(Option<bool>, Option<&'a str>), ProviderError> {
        let mapping = self.thinking_level_map.get(level);
        if mapping.is_some_and(|m| m.anthropic_thinking.is_some()) {
            return Err(fail("unsupported", "deepseek_thinking_mapping"));
        }
        pa_deepseek_projection::resolve_level(
            level,
            mapping.map(|m| (m.thinking, m.reasoning_effort.as_deref())),
        )
        .map_err(|code| fail("unsupported", code))
    }
    pub(super) fn capabilities(&self) -> ModelCapabilities {
        ModelCapabilities {
            context_window: self.context_window,
            context_window_source: self.context_window_source,
            max_output_tokens: self.max_output_tokens,
            max_output_source: self.max_output_source,
            vision: self.vision,
            thinking: self.thinking,
            thinking_levels: self.thinking_levels.clone(),
            default_thinking_level: self.default_thinking_level.clone(),
            tools: self.tools,
            responses_dynamic_tools: self.responses_dynamic_tools,
            responses_configuration_updates: self.responses_configuration_updates,
            responses_unencrypted_reasoning_replay: self.responses_unencrypted_reasoning_replay,
            anthropic_allow_empty_signature: self.anthropic_allow_empty_signature,
        }
    }

    fn sanitized(&self) -> Value {
        json!({ "wire_model": self.wire_model, "label": self.label, "enabled": self.enabled,
            "capabilities": self.capabilities(), "output_tokens": self.output_tokens,
            "vision_enabled": self.vision_enabled, "thinking_level_map": self.thinking_level_map })
    }

    fn validate(&self) -> Result<(), ProviderError> {
        if !valid_label(&self.label) {
            return Err(fail("configuration", "invalid_model_label"));
        }
        if !(1..=MAX_TOKENS).contains(&self.context_window)
            || !(1..=MAX_TOKENS).contains(&self.max_output_tokens)
            || self
                .output_tokens
                .is_some_and(|n| n == 0 || n > self.max_output_tokens)
        {
            return Err(fail("configuration", "invalid_model_token_limits"));
        }
        if self.vision_enabled && !self.vision {
            return Err(fail("configuration", "vision_not_declared"));
        }
        if self.thinking_levels.len() > MAX_LEVELS || self.thinking_level_map.len() > MAX_LEVELS {
            return Err(fail("configuration", "too_many_thinking_levels"));
        }
        let mut seen = BTreeSet::new();
        for level in &self.thinking_levels {
            if !valid_id(level) || !seen.insert(level.as_str()) {
                return Err(fail("configuration", "invalid_thinking_levels"));
            }
        }
        if (!self.thinking_levels.is_empty()
            || self.default_thinking_level.is_some()
            || !self.thinking_level_map.is_empty())
            && !self.thinking
        {
            return Err(fail("configuration", "thinking_not_declared"));
        }
        if self
            .default_thinking_level
            .as_ref()
            .is_some_and(|level| !seen.contains(level.as_str()))
        {
            return Err(fail("configuration", "unknown_default_thinking_level"));
        }
        for (level, mapping) in &self.thinking_level_map {
            if !seen.contains(level.as_str()) {
                return Err(fail("configuration", "unknown_mapped_thinking_level"));
            }
            if mapping
                .reasoning_effort
                .as_ref()
                .is_some_and(|v| !valid_id(v))
            {
                return Err(fail("configuration", "invalid_thinking_mapping"));
            }
        }
        Ok(())
    }
}

impl ProviderCatalog {
    /// Configured file references, including fallbacks and disabled providers.
    pub fn credential_file_paths(&self) -> impl Iterator<Item = &Path> {
        self.providers
            .values()
            .filter(|provider| !provider.api_key_file.is_empty())
            .map(|provider| Path::new(&provider.api_key_file))
    }

    /// Pure structural validation. Unsupported, unselected capability declarations
    /// can be saved; only resolve checks whether an activated setting can run.
    pub fn validate(&self) -> Result<(), ProviderError> {
        self.validate_inner(false).map(|_| ())
    }

    /// Only durable configuration loaders call this. A catalog valid under the
    /// old binding contract becomes Ask in memory; malformed catalogs stay
    /// invalid, and no file or frozen history is rewritten.
    pub(crate) fn downgrade_loaded_legacy_search_allow(&mut self) {
        if let Ok(legacy) = self.validate_inner(true) {
            for id in legacy {
                self.providers
                    .get_mut(&id)
                    .expect("validated provider")
                    .web_search_policy = None;
            }
        }
    }

    fn validate_inner(&self, recognize_legacy_search: bool) -> Result<Vec<String>, ProviderError> {
        let mut legacy = Vec::new();
        if self
            .providers
            .values()
            .filter(|provider| provider.enabled && provider.web_search)
            .count()
            > 1
        {
            return Err(fail("configuration", "multiple_search_providers"));
        }
        if self.providers.len() > MAX_PROVIDERS {
            return Err(fail("configuration", "too_many_providers"));
        }
        let mut count = 0usize;
        for (id, provider) in &self.providers {
            if !valid_id(id) || !valid_label(&provider.name) {
                return Err(fail("configuration", "invalid_provider_identity"));
            }
            if provider.base_url.len() > MAX_BASE_URL_BYTES {
                return Err(fail("configuration", "invalid_base_url"));
            }
            for n in [
                provider.connect_timeout_ms,
                provider.idle_timeout_ms,
                provider.total_timeout_ms,
            ] {
                if !(1..=MAX_TIMEOUT_MS).contains(&n) {
                    return Err(fail("configuration", "invalid_timeout"));
                }
            }
            provider.validate_credential_reference()?;
            // Validate durable identity without requiring the plugin to be installed.
            // Activation requires a matching live declaration in ProviderRegistry.
            let valid_route = match provider.plugin.as_deref() {
                None => !provider.web_search || provider.profile == Profile::DeepSeek,
                Some(crate::plugin_registry::PRESET_DEEPSEEK_ID) => {
                    provider.profile == Profile::DeepSeek
                }
                Some(id) => provider.profile == Profile::OpenAi && valid_id(id),
            };
            if !valid_route {
                return Err(fail("configuration", "invalid_preset_plugin"));
            }
            if let Some(version) = provider.provider_version
                && (version != 2
                    || provider.profile != Profile::OpenAi
                    || provider.plugin.is_none())
            {
                return Err(fail("configuration", "invalid_provider_version"));
            }
            if let Some(alias) = &provider.account_ref
                && (provider.provider_version != Some(2)
                    || !valid_id(alias)
                    || !provider.api_key_file.is_empty()
                    || provider.web_search)
            {
                return Err(fail("configuration", "invalid_provider_account"));
            }
            if provider.plugin.as_deref() == Some(crate::plugin_registry::PRESET_CODING_PLANS_ID)
                && (provider.provider_version != Some(2)
                    || provider.account_ref.is_some()
                    || !provider.headers.is_empty()
                    || provider.proxy.is_some())
            {
                return Err(fail("configuration", "invalid_provider_account"));
            }
            if provider.plugin.as_deref() == Some(crate::plugin_registry::PRESET_OPENAI_OAUTH_ID)
                && (provider.account_ref.is_none()
                    || !provider.api_key_env.is_empty()
                    || !provider.headers.is_empty()
                    || provider.proxy.is_some()
                    || provider.base_url != "https://chatgpt.com/backend-api/codex")
            {
                return Err(fail("configuration", "invalid_provider_account"));
            }
            let config = provider.config(&ModelDefinition::default());
            config.validate()?;
            if let Some(policy) = &provider.web_search_policy {
                if !provider.enabled
                    || !provider.web_search
                    || provider.profile != Profile::DeepSeek
                {
                    return Err(fail(
                        "configuration",
                        "search_policy_requires_enabled_search",
                    ));
                }
                let review =
                    super::search::SearchPolicyReview::new(id, &config, &provider.transport())?;
                if policy.binding() != review.binding_sha256 {
                    if recognize_legacy_search
                        && policy.binding() == super::search::legacy_search_binding(id, &config)?
                    {
                        legacy.push(id.clone());
                    } else {
                        return Err(fail("configuration", "search_policy_binding_mismatch"));
                    }
                }
            }
            provider.transport().validate()?;
            count += provider.models.len();
            if count > MAX_MODELS {
                return Err(fail("configuration", "too_many_models"));
            }
            for (model_id, model) in &provider.models {
                if !valid_id(model_id) {
                    return Err(fail("configuration", "invalid_model_id"));
                }
                model.validate()?;
                // Catalog entries may describe an unsupported activation. Only
                // selecting such an entry rejects it; unrelated models stay usable.
                let mut transport = provider.config(model);
                transport.vision_enabled = false;
                transport.validate()?;
            }
        }
        if let Some(selection) = &self.default {
            self.lookup(selection)?;
        }
        Ok(legacy)
    }

    fn lookup(
        &self,
        selection: &ModelSelection,
    ) -> Result<(&ProviderDefinition, &ModelDefinition), ProviderError> {
        if !valid_id(&selection.provider_id) || !valid_id(&selection.model_id) {
            return Err(fail("configuration", "invalid_model_selection"));
        }
        let provider = self
            .providers
            .get(&selection.provider_id)
            .ok_or_else(|| fail("configuration", "unknown_provider"))?;
        let model = provider
            .models
            .get(&selection.model_id)
            .ok_or_else(|| fail("configuration", "unknown_model"))?;
        Ok((provider, model))
    }

    /// Freezes concrete model projection and transport references. Never reads ENV.
    pub fn resolve(&self, selection: &ModelSelection) -> Result<ResolvedModel, ProviderError> {
        self.resolve_with_thinking(selection, None)
    }

    pub(crate) fn resolve_with_thinking(
        &self,
        selection: &ModelSelection,
        level: Option<&str>,
    ) -> Result<ResolvedModel, ProviderError> {
        self.validate()?;
        let (provider, model) = self.lookup(selection)?;
        Self::resolve_entry(selection, provider, model, level)
    }

    pub(crate) fn selectable_thinking_levels(
        &self,
        selection: &ModelSelection,
    ) -> Result<Vec<String>, ProviderError> {
        self.validate()?;
        let (provider, model) = self.lookup(selection)?;
        Ok(model
            .thinking_levels
            .iter()
            .filter(|level| {
                Self::resolve_entry(selection, provider, model, Some(level.as_str())).is_ok()
            })
            .cloned()
            .collect())
    }

    pub(crate) fn thinking_description(
        &self,
        selection: &ModelSelection,
        selectable_levels: &[String],
    ) -> Option<Value> {
        let (provider, model) = self.lookup(selection).ok()?;
        Some(json!({
            "profile": provider.profile,
            "mode": super::capabilities::thinking_mode(provider.profile),
            "declared_levels": model.thinking_levels,
            "selectable_levels": selectable_levels,
            "default_level": model.default_thinking_level,
        }))
    }

    fn resolve_entry(
        selection: &ModelSelection,
        provider: &ProviderDefinition,
        model: &ModelDefinition,
        level: Option<&str>,
    ) -> Result<ResolvedModel, ProviderError> {
        if let Some(level) = level
            && (!model.thinking || !model.thinking_levels.iter().any(|item| item == level))
        {
            return Err(fail("unsupported", "unknown_session_thinking_level"));
        }
        let level = level.or(model.default_thinking_level.as_deref());
        if !provider.enabled || !model.enabled {
            return Err(fail("configuration", "selection_disabled"));
        }
        if model.vision_enabled && provider.profile == Profile::DeepSeek {
            return Err(fail("unsupported", "chat_vision_configuration"));
        }
        let mut config = provider.config(model);
        if provider.profile == Profile::OpenAiResponses && model.thinking && level.is_none() {
            // Freeze the explicit off choice rather than relying on the
            // gateway's default when it sees a missing reasoning field.
            config.thinking = Some(false);
        }
        if let Some(level) = level {
            if provider.profile == Profile::AnthropicMessages {
                let mapping = model.thinking_level_map.get(level).ok_or_else(|| {
                    fail("unsupported", "anthropic_messages_reasoning_configuration")
                })?;
                if mapping.thinking.is_some() || mapping.anthropic_thinking.is_none() {
                    return Err(fail(
                        "unsupported",
                        "anthropic_messages_reasoning_configuration",
                    ));
                }
                config.anthropic_thinking = mapping.anthropic_thinking.clone();
                config.reasoning_effort = mapping.reasoning_effort.clone();
            } else if matches!(provider.profile, Profile::OpenAi | Profile::OpenAiResponses) {
                let (efforts, invalid_mapping) = if provider.profile == Profile::OpenAi {
                    (
                        super::capabilities::OPENAI_CHAT_EFFORTS,
                        "openai_reasoning_configuration",
                    )
                } else {
                    (
                        super::capabilities::RESPONSES_EFFORTS,
                        "openai_responses_reasoning_configuration",
                    )
                };
                if let Some(mapping) = model.thinking_level_map.get(level) {
                    if mapping.thinking.is_some() || mapping.anthropic_thinking.is_some() {
                        return Err(fail("unsupported", invalid_mapping));
                    }
                    let effort = mapping
                        .reasoning_effort
                        .as_deref()
                        .filter(|effort| efforts.contains(effort))
                        .ok_or_else(|| fail("unsupported", invalid_mapping))?;
                    config.reasoning_effort = Some(effort.to_owned());
                } else if !efforts.contains(&level) {
                    return Err(fail("unsupported", "unmapped_thinking_level"));
                } else if provider.profile == Profile::OpenAiResponses && level == "none" {
                    // The default mapping for the standard off level is text mode.
                    // A previously explicit effort of none keeps its wire contract.
                    config.thinking = Some(false);
                } else {
                    config.reasoning_effort = Some(level.to_owned());
                }
            } else {
                let (thinking, effort) = model.deepseek_level(level)?;
                config.thinking = thinking;
                config.reasoning_effort = effort.map(str::to_owned);
            }
        }
        config.validate()?;
        if config.responses_dynamic_tools && !super::responses::continuation::enabled(&config) {
            return Err(fail(
                "unsupported",
                "responses_dynamic_tools_requires_effort",
            ));
        }
        if config.responses_configuration_updates
            && !super::responses::continuation::enabled(&config)
        {
            return Err(fail(
                "unsupported",
                "responses_configuration_updates_requires_effort",
            ));
        }
        Ok(ResolvedModel {
            selection: selection.clone(),
            config,
            transport: provider.transport(),
            capabilities: model.capabilities(),
            api_key_file: provider.api_key_file.clone(),
        })
    }

    /// Safe for UI/diagnostics, including catalogs not yet validated. No raw URLs,
    /// header values, proxy credentials, or resolved environment values are emitted.
    pub fn sanitized(&self) -> Value {
        let providers: BTreeMap<_, _> = self
            .providers
            .iter()
            .map(|(id, p)| (id, p.sanitized()))
            .collect();
        let default = self.default.as_ref().map(|s| {
            json!({
            "provider_id": s.provider_id, "model_id": s.model_id })
        });
        json!({ "default": default, "providers": providers })
    }

    /// Older settings clients submit a complete numeric model shape without
    /// provenance. Preserve only a previous fallback for the same provider/model
    /// whose corresponding value is unchanged. New models and edited numbers
    /// remain declarations; an old declared overlay is never reclassified.
    pub(crate) fn inherit_unchanged_fallbacks(
        &mut self,
        previous: &Self,
        explicit_output_limits: bool,
    ) {
        for (provider_id, provider) in &mut self.providers {
            let Some(previous_provider) = previous.providers.get(provider_id) else {
                continue;
            };
            for (model_id, model) in &mut provider.models {
                let Some(previous_model) = previous_provider.models.get(model_id) else {
                    continue;
                };
                if model.context_window_source == ContextWindowSource::Declared
                    && previous_model.context_window_source == ContextWindowSource::DefaultFallback
                    && model.context_window == previous_model.context_window
                {
                    model.context_window_source = ContextWindowSource::DefaultFallback;
                }
                if !explicit_output_limits
                    && model.max_output_source == MaxOutputSource::Declared
                    && previous_model.max_output_source == MaxOutputSource::DefaultFallback
                    && model.max_output_tokens == previous_model.max_output_tokens
                {
                    model.max_output_source = MaxOutputSource::DefaultFallback;
                }
            }
        }
    }

    /// Legacy input limits were harness budgets, not provider capability declarations.
    pub fn with_legacy_budget(mut self, input_budget: usize) -> Self {
        for provider in self.providers.values_mut() {
            for model in provider.models.values_mut() {
                if model.legacy_context {
                    model.context_window = u32::try_from(input_budget).unwrap_or(u32::MAX);
                    model.context_window_source = ContextWindowSource::LegacyHarnessBudget;
                }
            }
        }
        self
    }

    pub fn from_legacy(config: Option<ProviderConfig>) -> Self {
        let Some(config) = config else {
            return Self::default();
        };
        let responses_off = config.profile == Profile::OpenAiResponses
            && config.thinking == Some(false)
            && config.reasoning_effort.is_none();
        let mut model = ModelDefinition {
            wire_model: config.model.clone(),
            legacy_context: true,
            context_window_source: ContextWindowSource::DefaultFallback,
            vision: config.vision_enabled,
            vision_enabled: config.vision_enabled,
            max_output_tokens: config.max_output_tokens,
            max_output_source: if config.max_output_tokens_declared {
                MaxOutputSource::Declared
            } else {
                MaxOutputSource::DefaultFallback
            },
            output_tokens: config
                .max_output_tokens_declared
                .then_some(config.max_output_tokens),
            responses_dynamic_tools: config.responses_dynamic_tools,
            responses_configuration_updates: config.responses_configuration_updates,
            responses_unencrypted_reasoning_replay: config.responses_unencrypted_reasoning_replay,
            anthropic_allow_empty_signature: config.anthropic_allow_empty_signature,
            thinking: config.profile == Profile::DeepSeek || responses_off,
            thinking_levels: if config.profile == Profile::DeepSeek {
                pa_deepseek_projection::EFFORTS
                    .iter()
                    .copied()
                    .map(str::to_owned)
                    .collect()
            } else {
                Vec::new()
            },
            ..ModelDefinition::default()
        };
        if !responses_off
            && (config.thinking.is_some()
                || config.reasoning_effort.is_some()
                || config.anthropic_thinking.is_some())
        {
            model.thinking = true;
            model.thinking_levels.push("legacy".into());
            model.default_thinking_level = Some("legacy".into());
            model.thinking_level_map.insert(
                "legacy".into(),
                ThinkingLevelMapping {
                    thinking: config.thinking,
                    reasoning_effort: config.reasoning_effort.clone(),
                    anthropic_thinking: config.anthropic_thinking.clone(),
                },
            );
        }
        let provider = ProviderDefinition {
            name: "Legacy provider".into(),
            plugin: config
                .provider_v2
                .as_ref()
                .map(|route| route.plugin.clone()),
            provider_version: config.provider_v2.as_ref().map(|_| 2),
            account_ref: config.provider_v2.and_then(|route| route.account_ref),
            profile: config.profile,
            base_url: config.base_url,
            api_key_env: config.api_key_env,
            connect_timeout_ms: config.connect_timeout_ms,
            idle_timeout_ms: config.idle_timeout_ms,
            total_timeout_ms: config.total_timeout_ms,
            models: BTreeMap::from([("default".into(), model)]),
            ..ProviderDefinition::default()
        };
        Self {
            default: Some(ModelSelection {
                provider_id: "legacy".into(),
                model_id: "default".into(),
            }),
            providers: BTreeMap::from([("legacy".into(), provider)]),
        }
    }
}

impl fmt::Debug for ProviderCatalog {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.sanitized())
    }
}
impl fmt::Debug for ProviderDefinition {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.sanitized())
    }
}
impl fmt::Debug for ModelDefinition {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.sanitized())
    }
}
impl fmt::Debug for ThinkingLevelMapping {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ThinkingLevelMapping { .. }")
    }
}
impl fmt::Debug for ModelCapabilities {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ModelCapabilities { metadata only }")
    }
}
impl fmt::Debug for ResolvedModel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ResolvedModel { frozen projection, redacted transport }")
    }
}

#[cfg(test)]
#[path = "../../tests/unit/providers/catalog.rs"]
mod tests;
