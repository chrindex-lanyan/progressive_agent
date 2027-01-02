//! Immutable M1 catalog plus lazily constructed, per-selection clients.
//! Saving configuration requires restart; selection and authorization belong to Core.

pub(crate) mod quota;

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fmt;
use std::sync::{Arc, Mutex, OnceLock, RwLock, RwLockReadGuard};

use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use super::capabilities::{PluginCapabilities, effective_plugin};
use super::catalog::{
    ModelCapabilities, ProviderCatalog, ProviderDefinition, ResolvedModel, valid_id,
};
use super::chat::fail;
use super::chat::{ChatClient, Profile, ProviderConfig, ProviderError, TransportConfig};
use super::credentials::{CredentialFingerprint, CredentialSource};
use super::discovery::{self, DiscoverModelsParams, DiscoveryReport};
use super::plugin::Route;
use super::search::{PluginSearch, SearchPolicyReview, SearchProvider};
use crate::journal::ModelSelection;
use crate::network::NetworkProxy;
use crate::plugin_registry::{PRESET_CODING_PLANS_ID, PlanDiscovery, PluginProviderDeclaration};
use crate::wire::{CONFLICT, NOT_FOUND, NOT_READY, RpcError};

#[derive(Clone)]
pub struct ActiveModel {
    pub selection: ModelSelection,
    pub config: ProviderConfig,
    pub client: Arc<ChatClient>,
    pub capabilities: ModelCapabilities,
}

impl fmt::Debug for ActiveModel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ActiveModel")
            .field("selection", &self.selection)
            .field("context_window", &self.capabilities.context_window)
            .field("max_output_tokens", &self.capabilities.max_output_tokens)
            .field("output_tokens", &self.config.max_output_tokens)
            .finish_non_exhaustive()
    }
}

type KeyLookup = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// Cache identity: a selection plus the credential fingerprint it was built
/// with. A rewritten key file therefore misses the old entry instead of
/// reusing a client that holds the previous secret.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct ClientCacheKey {
    provider_id: String,
    model_id: String,
    credential: CredentialFingerprint,
    route: Option<Route>,
}

pub struct ProviderRegistry {
    catalog: ProviderCatalog,
    network: OnceLock<NetworkProxy>,
    // Captured catalogs keep their credentials and endpoint, but a pending
    // search must also observe a plugin disabled while awaiting approval.
    plugins: OnceLock<Arc<RwLock<Vec<PluginCapabilities>>>>,
    clients: Mutex<BTreeMap<ClientCacheKey, Arc<ChatClient>>>,
    quota: quota::Cache,
    // One ENV resolver for credentials and transport; injection stays pure until resolution.
    key_lookup: KeyLookup,
    // Legacy absence of a client is authoritative, even if ENV later changes.
    legacy: bool,
    // A captured registry can still read its file after a catalog swap
    // (for example, while a web search waits for approval).
    credential_protection: crate::tools::CredentialProtection,
}

impl fmt::Debug for ProviderRegistry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProviderRegistry")
            .field("default", &self.catalog.default)
            .field("provider_count", &self.catalog.providers.len())
            .finish_non_exhaustive()
    }
}

impl ProviderRegistry {
    pub(crate) fn network(&self) -> &NetworkProxy {
        self.network.get_or_init(Default::default)
    }

    pub(crate) fn bind_network(&self, network: &NetworkProxy) {
        self.network.get_or_init(|| network.clone());
    }

    pub(crate) fn set_provider_plugins(&self, declarations: &[PluginProviderDeclaration]) {
        let capabilities = declarations.iter().filter_map(effective_plugin).collect();
        let plugins = self.plugins.get_or_init(Default::default);
        *plugins.write().unwrap_or_else(|error| error.into_inner()) = capabilities;
    }

    pub(crate) fn inherit_services(&self, previous: &Self) {
        self.bind_network(previous.network());
        if let Some(plugins) = previous.plugins.get() {
            let _ = self.plugins.set(Arc::clone(plugins));
        }
    }

    // Standalone callers without a plugin registry keep legacy behavior.
    fn plugins(&self) -> Option<RwLockReadGuard<'_, Vec<PluginCapabilities>>> {
        self.plugins
            .get()
            .map(|plugins| plugins.read().unwrap_or_else(|error| error.into_inner()))
    }

    fn plugin_route(&self, provider: &ProviderDefinition) -> Result<Option<Route>, RpcError> {
        let Some(id) = &provider.plugin else {
            return Ok(None);
        };
        let route = match self.plugins() {
            Some(rows) => rows
                .iter()
                .find(|row| &row.id == id && row.profile == provider.profile)
                .map(|row| {
                    row.program
                        .clone()
                        .map_or(Route::DeepSeek, Route::Installed)
                }),
            None if provider.profile == Profile::DeepSeek => Some(Route::DeepSeek),
            None => None,
        };
        route.map(Some).ok_or_else(|| {
            configuration_error(fail("configuration", "provider_plugin_unavailable"))
        })
    }

    pub(crate) fn search_provider(&self) -> Option<&str> {
        let plugins = self.plugins();
        self.catalog.providers.iter().find_map(|(id, provider)| {
            (provider.enabled
                && provider.web_search
                && plugins
                    .as_ref()
                    .map_or(provider.profile == Profile::DeepSeek, |rows| {
                        rows.iter().any(|row| row.search_for(provider))
                    }))
            .then_some(id.as_str())
        })
    }

    pub(crate) fn search_service(&self) -> &str {
        self.search_provider()
            .and_then(|id| self.catalog.providers[id].plugin.as_deref())
            .filter(|id| *id != crate::plugin_registry::PRESET_DEEPSEEK_ID)
            .unwrap_or("DeepSeek")
    }

    pub(crate) fn extract_available(&self) -> bool {
        let Some(id) = self.search_provider() else {
            return false;
        };
        let provider = &self.catalog.providers[id];
        self.plugins().is_some_and(|rows| {
            rows.iter()
                .any(|row| row.search_for(provider) && row.web_extract)
        })
    }

    pub(crate) fn search_allow_binding(&self, provider_id: &str) -> Option<&str> {
        self.catalog
            .providers
            .get(provider_id)?
            .web_search_policy
            .as_ref()
            .map(|policy| policy.binding())
    }

    pub(crate) fn search_policy_review(&self) -> Option<SearchPolicyReview> {
        // Review describes the saved endpoint even when its plugin is disabled.
        let (id, provider) = self
            .catalog
            .providers
            .iter()
            .find(|(_, p)| p.enabled && p.web_search)?;
        // Only the legacy route has a fixed, reviewable search endpoint.
        if provider.profile != Profile::DeepSeek {
            return None;
        }
        let config = provider.config(&super::catalog::ModelDefinition::default());
        SearchPolicyReview::new(id, &config, &provider.transport()).ok()
    }

    /// Search has its own API and does not require an enabled inference model.
    pub(crate) fn resolve_search(
        &self,
        provider_id: &str,
    ) -> Result<impl SearchProvider, RpcError> {
        let provider = self
            .catalog
            .providers
            .get(provider_id)
            .filter(|_| self.search_provider() == Some(provider_id))
            .ok_or_else(|| RpcError::new(NOT_READY, "search provider unavailable"))?;
        let route = self.plugin_route(provider)?.unwrap_or(Route::DeepSeek);
        self.cache_healthy()?;
        let credential = CredentialSource::select(
            &provider.api_key_env,
            &provider.api_key_file,
            self.key_lookup.as_ref(),
        )?
        .materialize()?;
        ChatClient::with_network(
            provider.config(&super::catalog::ModelDefinition::default()),
            credential.value,
            provider.transport(),
            &|name| (self.key_lookup)(name),
            self.network(),
        )
        .map(|client| PluginSearch::with_route(client, route))
        .map_err(configuration_error)
    }

    /// Pure validation. Does not read ENV, build clients, or contact providers.
    pub fn new(catalog: ProviderCatalog) -> Result<Self, RpcError> {
        Self::with_lookup(catalog, Arc::new(|name| std::env::var(name).ok()))
    }

    fn with_lookup(mut catalog: ProviderCatalog, key_lookup: KeyLookup) -> Result<Self, RpcError> {
        catalog.validate().map_err(configuration_error)?;
        // The plan URL identifies a fixed route, including for capability lookup and replay.
        for provider in catalog.providers.values_mut() {
            if provider.plugin.as_deref() == Some(PRESET_CODING_PLANS_ID) {
                let url = &mut provider.base_url;
                url.truncate(url.trim_end_matches('/').len());
            }
        }
        Ok(Self {
            catalog,
            network: OnceLock::new(),
            plugins: OnceLock::new(),
            clients: Mutex::new(BTreeMap::new()),
            key_lookup,
            quota: Default::default(),
            legacy: false,
            credential_protection: Default::default(),
        })
    }

    #[cfg(test)]
    pub(crate) fn with_test_lookup(
        catalog: ProviderCatalog,
        lookup: KeyLookup,
    ) -> Result<Self, RpcError> {
        Self::with_lookup(catalog, lookup)
    }

    pub fn from_legacy(config: Option<ProviderConfig>, client: Option<Arc<ChatClient>>) -> Self {
        let catalog = ProviderCatalog::from_legacy(config);
        let mut clients = BTreeMap::new();
        if let (Some(selection), Some(client)) = (&catalog.default, client) {
            clients.insert(
                cache_key(selection, CredentialFingerprint::Environment),
                client,
            );
        }
        Self {
            catalog,
            network: OnceLock::new(),
            plugins: OnceLock::new(),
            clients: Mutex::new(clients),
            key_lookup: Arc::new(|_| None),
            quota: Default::default(),
            legacy: true,
            credential_protection: Default::default(),
        }
    }

    pub fn from_legacy_with_budget(
        config: Option<ProviderConfig>,
        client: Option<Arc<ChatClient>>,
        budget: Option<usize>,
    ) -> Self {
        let mut registry = Self::from_legacy(config, client);
        if let Some(budget) = budget {
            registry.catalog = registry.catalog.with_legacy_budget(budget);
            if let Some(selection) = registry.catalog.default.as_ref()
                && let Ok(resolved) = registry.catalog.resolve(selection)
                && let Ok(mut clients) = registry.clients.lock()
                && let Some(cached) =
                    clients.get_mut(&cache_key(selection, CredentialFingerprint::Environment))
                && let Ok(updated) = cached.with_generation_config(resolved.config)
            {
                *cached = Arc::new(updated);
            }
        }
        registry
    }

    pub(crate) fn with_credential_protection(
        mut self,
        protection: crate::tools::CredentialProtection,
    ) -> Self {
        self.credential_protection = protection;
        self
    }

    pub(crate) fn credential_protection(&self) -> crate::tools::CredentialProtection {
        self.credential_protection.clone()
    }

    pub fn catalog(&self) -> &ProviderCatalog {
        &self.catalog
    }

    pub fn default_selection(&self) -> Option<ModelSelection> {
        self.catalog.default.clone()
    }

    /// Recheck only newly enabled or edited capabilities. An unrelated edit
    /// must still round-trip settings from a missing or downgraded plugin.
    pub(crate) fn validate_plugin_changes(
        &self,
        previous: &ProviderCatalog,
        declarations: &[PluginProviderDeclaration],
    ) -> Result<(), RpcError> {
        let plugins: Vec<_> = declarations.iter().filter_map(effective_plugin).collect();
        let unavailable =
            || configuration_error(fail("configuration", "provider_plugin_unavailable"));
        for (id, provider) in &self.catalog.providers {
            if !provider.enabled {
                continue;
            }
            let old = previous
                .providers
                .get(id)
                .filter(|old| old.enabled && old.profile == provider.profile);
            if provider.web_search
                && !old.is_some_and(|old| {
                    old.web_search
                        && (provider.profile == Profile::DeepSeek || old.plugin == provider.plugin)
                })
                && !plugins.iter().any(|row| row.search_for(provider))
            {
                return Err(configuration_error(fail(
                    "unsupported",
                    "provider_plugin_web_search",
                )));
            }
            let Some(plugin) = &provider.plugin else {
                continue;
            };
            let old = old.filter(|old| {
                old.plugin == provider.plugin
                    && old.provider_version == provider.provider_version
                    && old.account_ref == provider.account_ref
            });
            let caps = plugins
                .iter()
                .find(|row| &row.id == plugin && row.profile == provider.profile);
            if caps.is_none() && old.is_none() {
                return Err(unavailable());
            }
            if plugin == PRESET_CODING_PLANS_ID
                && old.is_none_or(|p| p.base_url != provider.base_url)
                && !caps.is_some_and(|c| c.supports_endpoint(&provider.base_url))
            {
                return Err(configuration_error(fail(
                    "configuration",
                    "invalid_plan_endpoint",
                )));
            }
            for (key, model) in &provider.models {
                if !model.enabled {
                    continue;
                }
                let prior = old
                    .and_then(|old| old.models.get(key))
                    .filter(|old| old.enabled);
                if prior.is_none() && caps.is_none() {
                    return Err(unavailable());
                }
                if model.vision_enabled
                    && !prior.is_some_and(|old| old.vision_enabled)
                    && !caps.is_some_and(|row| row.image_input)
                {
                    return Err(configuration_error(fail(
                        "unsupported",
                        "chat_vision_configuration",
                    )));
                }
                if model.thinking
                    && model.thinking_levels.iter().any(|level| {
                        let same_target = plugin != PRESET_CODING_PLANS_ID
                            || (old.is_some_and(|p| p.base_url == provider.base_url)
                                && prior.is_some_and(|m| m.wire_model == model.wire_model));
                        let retained = same_target
                            && prior.is_some_and(|old| {
                                old.thinking
                                    && old.thinking_levels.contains(level)
                                    && old.thinking_level_map.get(level)
                                        == model.thinking_level_map.get(level)
                                    && (model.default_thinking_level.as_ref() != Some(level)
                                        || old.default_thinking_level
                                            == model.default_thinking_level)
                            });
                        !retained
                            && !caps.is_some_and(|row| {
                                row.supports_level(&provider.base_url, model, level)
                            })
                    })
                {
                    return Err(configuration_error(fail(
                        "unsupported",
                        "provider_plugin_thinking_level",
                    )));
                }
            }
        }
        if self.catalog.default != previous.default
            && let Some(selection) = &self.catalog.default
        {
            let mut resolved = self
                .catalog
                .resolve(selection)
                .map_err(configuration_error)?;
            self.apply_plugin_caps(&mut resolved, &plugins)
                .map_err(configuration_error)?;
        }
        Ok(())
    }

    /// Save-time guard: a persisted default must be immediately runnable.
    /// Loading a historical TOML catalog keeps the looser validation semantics,
    /// but an online save must never create a catalog whose default is disabled,
    /// unknown, or unsupported for the next turn.
    pub fn require_runnable_default(&self, previous: &ProviderCatalog) -> Result<(), RpcError> {
        if let Some(selection) = &self.catalog.default {
            let current = self
                .catalog
                .resolve(selection)
                .map_err(configuration_error)?
                .config;
            // Check references after applying pending key edits. Staged files do not exist yet.
            let provider = &self.catalog.providers[&selection.provider_id];
            if provider.plugin.as_deref() == Some(PRESET_CODING_PLANS_ID)
                && provider.api_key_env.is_empty()
                && provider.api_key_file.is_empty()
                // Only grandfather an unchanged, previously enabled default. The v2
                // route includes its credential references, never the key value.
                && (previous.default != self.catalog.default
                    || !previous.resolve(selection).is_ok_and(|old| {
                        old.config.provider_v2 == current.provider_v2
                            && old.config.base_url == current.base_url
                            && old.config.model == current.model
                    }))
            {
                return Err(configuration_error(fail(
                    "configuration",
                    "missing_plan_key",
                )));
            }
        }
        Ok(())
    }

    pub(crate) fn resolve_config(
        &self,
        selection: &ModelSelection,
        level: Option<&str>,
    ) -> Result<ResolvedModel, ProviderError> {
        let mut resolved = self.catalog.resolve_with_thinking(selection, level)?;
        if let Some(plugins) = self.plugins() {
            self.apply_plugin_caps(&mut resolved, &plugins)?;
        } else if resolved.config.profile != Profile::DeepSeek
            && self.catalog.providers[&selection.provider_id]
                .plugin
                .is_some()
        {
            return Err(fail("configuration", "provider_plugin_unavailable"));
        }
        Ok(resolved)
    }

    fn apply_plugin_caps(
        &self,
        resolved: &mut ResolvedModel,
        plugins: &[PluginCapabilities],
    ) -> Result<(), ProviderError> {
        if let Some(id) = &self.catalog.providers[&resolved.selection.provider_id].plugin {
            let config = &resolved.config;
            let caps = plugins
                .iter()
                .find(|row| &row.id == id && row.profile == config.profile)
                .ok_or_else(|| fail("configuration", "provider_plugin_unavailable"))?;
            if !caps.supports_endpoint(&config.base_url) {
                return Err(fail("configuration", "invalid_plan_endpoint"));
            }
            if config.vision_enabled && !caps.image_input {
                return Err(fail("unsupported", "chat_vision_configuration"));
            }
            if !caps.supports_thinking(config.thinking, config.reasoning_effort.as_deref())
                || config.reasoning_effort.as_deref().is_some_and(|effort| {
                    !caps.allows_plan_effort(&config.base_url, &config.model, effort)
                })
            {
                return Err(fail("unsupported", "provider_plugin_thinking_level"));
            }
            let model = &self.catalog.providers[&resolved.selection.provider_id].models
                [&resolved.selection.model_id];
            caps.project(&config.base_url, model, &mut resolved.capabilities);
        }
        Ok(())
    }

    pub(crate) fn selectable_thinking_levels(
        &self,
        selection: &ModelSelection,
    ) -> Result<Vec<String>, ProviderError> {
        let mut levels = self.catalog.selectable_thinking_levels(selection)?;
        let provider = &self.catalog.providers[&selection.provider_id];
        if let Some(id) = &provider.plugin
            && let Some(plugins) = self.plugins()
        {
            let caps = plugins
                .iter()
                .find(|row| &row.id == id && row.profile == provider.profile);
            let model = &provider.models[&selection.model_id];
            levels.retain(|level| {
                caps.is_some_and(|caps| caps.supports_level(&provider.base_url, model, level))
            });
        }
        Ok(levels)
    }

    pub(crate) fn resolve_with_thinking(
        &self,
        selection: &ModelSelection,
        level: Option<&str>,
    ) -> Result<ActiveModel, RpcError> {
        let resolved = self
            .resolve_config(selection, level)
            .map_err(configuration_error)?;
        self.resolve_resolved(resolved)
    }

    pub fn resolve(&self, selection: &ModelSelection) -> Result<ActiveModel, RpcError> {
        // Validate existence, enabled state and activated capabilities before any
        // credential work. A cached client must never bypass the catalog policy.
        self.resolve_with_thinking(selection, None)
    }

    fn resolve_resolved(&self, resolved: ResolvedModel) -> Result<ActiveModel, RpcError> {
        let selection = &resolved.selection;
        if self.legacy {
            // The M1 constructor supplies its client directly; absence is
            // authoritative even if the environment later changes.
            let key = cache_key(selection, CredentialFingerprint::Environment);
            return match self.cached(&key)? {
                Some(client) => Ok(active_model(resolved, client)),
                None => Err(RpcError::new(
                    NOT_READY,
                    "legacy provider client unavailable",
                )),
            };
        }
        // A poisoned cache must fail closed before any credential lookup reads
        // a secret or the environment.
        self.cache_healthy()?;
        // Precedence is evaluated before cache access: a configured environment
        // reference wins when it currently resolves to a non-blank value,
        // otherwise the key file's identity decides whether the cached client is
        // still valid. Inspection never reads the secret.
        let provider = &self.catalog.providers[&selection.provider_id];
        let route = self.plugin_route(provider)?;
        let source = if provider.account_ref.is_some() {
            CredentialSource::PluginAccount
        } else {
            CredentialSource::select(
                &resolved.config.api_key_env,
                &resolved.api_key_file,
                self.key_lookup.as_ref(),
            )?
        };
        let mut key = cache_key(selection, source.fingerprint());
        key.route = route.clone();
        if let Some(client) = self.cached(&key)? {
            return Ok(active_model(resolved, client));
        }
        // A cache miss is the only path that reads the secret or builds a client.
        let credential = source.materialize()?;
        let mut key = cache_key(selection, credential.fingerprint);
        key.route = route.clone();
        // The file may have changed between inspection and materialization.
        if let Some(client) = self.cached(&key)? {
            return Ok(active_model(resolved, client));
        }
        let candidate = Arc::new(
            ChatClient::with_network(
                resolved.config.clone(),
                credential.value,
                resolved.transport.clone(),
                &|name| (self.key_lookup)(name),
                self.network(),
            )
            .and_then(|client| client.use_plugin(route))
            .map_err(configuration_error)?,
        );
        // Racing construction is harmless: no request is sent by new, and every
        // caller adopts the same winning Arc. A newer fingerprint evicts older
        // clients for this selection. Poison fails closed.
        let winner = {
            let mut clients = self.clients.lock().map_err(|_| cache_unavailable())?;
            clients.retain(|existing, _| {
                existing.provider_id != key.provider_id
                    || existing.model_id != key.model_id
                    || (existing.credential == key.credential && existing.route == key.route)
            });
            clients
                .entry(key)
                .or_insert_with(|| candidate.clone())
                .clone()
        };
        // Drop a losing candidate outside the lock as well.
        Ok(active_model(resolved, winner))
    }

    fn cached(&self, key: &ClientCacheKey) -> Result<Option<Arc<ChatClient>>, RpcError> {
        let clients = self.clients.lock().map_err(|_| cache_unavailable())?;
        Ok(clients.get(key).cloned())
    }

    fn cache_healthy(&self) -> Result<(), RpcError> {
        let _guard = self.clients.lock().map_err(|_| cache_unavailable())?;
        Ok(())
    }

    /// Configuration metadata only; not a credential or connectivity check.
    /// Only project enabled choices for live pickers. Settings and the
    /// journal retain the original declarations, including unavailable ones.
    pub(crate) fn available_catalog(&self) -> Cow<'_, ProviderCatalog> {
        self.project_catalog(self.plugins().as_deref().map(Vec::as_slice))
    }

    pub(crate) fn describe_with_plugins(
        &self,
        declarations: Option<&[PluginProviderDeclaration]>,
    ) -> Value {
        let capabilities =
            declarations.map(|list| list.iter().filter_map(effective_plugin).collect::<Vec<_>>());
        self.project_catalog(capabilities.as_deref()).sanitized()
    }

    fn project_catalog(&self, plugins: Option<&[PluginCapabilities]>) -> Cow<'_, ProviderCatalog> {
        let Some(plugins) = plugins else {
            return Cow::Borrowed(&self.catalog);
        };
        if !self
            .catalog
            .providers
            .values()
            .any(|p| p.plugin.is_some() || p.web_search)
        {
            return Cow::Borrowed(&self.catalog);
        }
        let mut catalog = self.catalog.clone();
        for provider in catalog.providers.values_mut() {
            provider.web_search &= plugins.iter().any(|p| p.search_for(provider));
            let Some(plugin) = &provider.plugin else {
                continue;
            };
            let Some(caps) = plugins.iter().find(|p| {
                &p.id == plugin
                    && p.profile == provider.profile
                    && p.supports_endpoint(&provider.base_url)
            }) else {
                provider.enabled = false;
                continue;
            };
            for model in provider.models.values_mut() {
                let mut effective = model.capabilities();
                caps.project(&provider.base_url, model, &mut effective);
                // Creating a new session or a team member uses the default.
                // An existing session can still switch to another valid level.
                model.enabled &= effective.default_thinking_level == model.default_thinking_level
                    && (!model.vision_enabled || effective.vision);
                model.vision = effective.vision;
                model.thinking = effective.thinking;
                model.default_thinking_level = effective.default_thinking_level;
                model.thinking_levels = effective.thinking_levels;
                model
                    .thinking_level_map
                    .retain(|level, _| model.thinking_levels.contains(level));
            }
        }
        catalog.default = catalog.default.filter(|s| {
            let provider = &catalog.providers[&s.provider_id];
            provider.enabled && provider.models[&s.model_id].enabled
        });
        Cow::Owned(catalog)
    }

    pub fn describe(&self) -> Value {
        self.available_catalog().sanitized()
    }

    /// Identity candidates for migration, not an authorization decision. Keys,
    /// transport secrets and cache readiness deliberately do not participate.
    pub fn compatible_selections(&self, previous: &ProviderConfig) -> Vec<ModelSelection> {
        let Some(previous_endpoint) = normalized_endpoint(previous) else {
            return Vec::new();
        };
        let mut selections = Vec::new();
        for (provider_id, provider) in &self.catalog.providers {
            for model_id in provider.models.keys() {
                let selection = ModelSelection {
                    provider_id: provider_id.clone(),
                    model_id: model_id.clone(),
                };
                let Ok(resolved) = self.catalog.resolve(&selection) else {
                    continue;
                };
                if resolved.config.profile == previous.profile
                    && resolved.config.provider_v2 == previous.provider_v2
                    && resolved.config.model == previous.model
                    && normalized_endpoint(&resolved.config).as_ref() == Some(&previous_endpoint)
                {
                    selections.push(selection);
                }
            }
        }
        selections
    }

    /// Explicit GET /models only. This never tests or invokes inference.
    pub async fn probe(
        &self,
        selection: &ModelSelection,
        cancel: CancellationToken,
    ) -> Result<Value, RpcError> {
        if self
            .catalog
            .providers
            .get(&selection.provider_id)
            .is_some_and(|p| p.provider_version == Some(2))
        {
            return Err(configuration_error(fail(
                "unsupported",
                "plugin_probe_unavailable",
            )));
        }
        let active = self.resolve(selection)?;
        let report = active
            .client
            .probe(cancel)
            .await
            .map_err(|error| provider_error(NOT_READY, "provider probe failed", error))?;
        // ProbeReport is already bounded and sanitized by ChatClient; retain
        // diagnostics such as 401/404 and malformed JSON without reinterpreting.
        serde_json::to_value(report)
            .map_err(|_| RpcError::new(NOT_READY, "provider probe report unavailable"))
    }

    /// Explicit management GET model discovery.
    ///
    /// Saved-target mode ({provider_id}) reuses the live registry's target,
    /// credential and transport. Draft-target mode accepts a normalized
    /// profile/base_url; a request-only key is mandatory only when that target
    /// is new or different. This never writes a catalog, revision, default,
    /// cache or credential and never calls inference. A provider with zero
    /// saved models is valid because discovery does not resolve a selection.
    pub(crate) async fn discover(
        &self,
        params: DiscoverModelsParams,
        cancel: CancellationToken,
    ) -> Result<DiscoveryReport, RpcError> {
        let DiscoverModelsParams {
            provider_id,
            plugin,
            profile,
            base_url,
            api_key,
        } = params;
        if !valid_id(&provider_id) {
            return Err(discovery_parameter_error("invalid_provider_id"));
        }
        let saved = self.catalog.providers.get(&provider_id);
        let draft = match (profile, base_url) {
            (None, None) => None,
            (Some(profile), Some(base_url)) => {
                discovery::target_endpoint(profile, &base_url).map_err(discovery_target_error)?;
                Some((profile, base_url))
            }
            _ => return Err(discovery_parameter_error("target_fields_required")),
        };
        // Only the active manifest can select a plan's discovery protocol and path.
        let saved_v2 = saved.filter(|p| p.provider_version == Some(2));
        let plan = if saved_v2.is_some() || plugin.is_some() {
            let unavailable =
                || configuration_error(fail("unsupported", "plugin_discovery_unavailable"));
            let url = match (&draft, plugin.as_deref()) {
                (Some((Profile::OpenAi, url)), Some(PRESET_CODING_PLANS_ID)) => url,
                (None, None) => {
                    &saved_v2
                        .filter(|p| p.plugin.as_deref() == Some(PRESET_CODING_PLANS_ID))
                        .ok_or_else(unavailable)?
                        .base_url
                }
                _ => return Err(unavailable()),
            };
            let mode = self
                .plugins()
                .and_then(|rows| {
                    rows.iter()
                        .find(|row| {
                            row.id == PRESET_CODING_PLANS_ID && row.profile == Profile::OpenAi
                        })
                        .and_then(|row| row.plan_discovery(url))
                        .cloned()
                })
                .ok_or_else(unavailable)?;
            if let PlanDiscovery::OpenCodeGo { path } = mode {
                if api_key.is_some() {
                    return Err(discovery_parameter_error("unexpected_api_key"));
                }
                // This public list needs no account or credential lookup.
                let config = match (saved_v2, &draft) {
                    (Some(provider), None) => discovery::provider_config(provider),
                    _ => discovery::draft_config(Profile::OpenAi, url.clone()),
                };
                return discovery::discover_go(&config, &path, self.network(), provider_id, cancel)
                    .await
                    .map_err(|error| {
                        provider_error(NOT_READY, "provider model discovery failed", error)
                    });
            }
            Some(mode)
        } else {
            None
        };
        if draft.is_none() && api_key.is_some() {
            // Saved-target mode is exactly {provider_id}; a one-time key only
            // belongs to an explicit draft target.
            return Err(discovery_parameter_error("unexpected_api_key"));
        }
        let draft_mode = draft.is_some();
        let explicit_key = api_key
            .map(discovery::normalize_key)
            .transpose()
            .map_err(discovery_target_error)?;
        let saved_target = match (saved, &draft) {
            (None, None) => return Err(discovery_unknown_provider()),
            (Some(_), None) => true,
            (Some(provider), Some((profile, base_url))) => {
                discovery::same_target(provider, *profile, base_url)
            }
            (None, Some(_)) => false,
        };
        if (!saved_target || plugin.is_some()) && explicit_key.is_none() {
            // Fail before any credential lookup, client construction or network.
            return Err(discovery_parameter_error("discovery_key_required"));
        }
        if self.legacy && saved_target && explicit_key.is_none() {
            // A legacy registry deliberately has no environment lookup. Its
            // preconstructed client is the only authoritative saved credential;
            // reuse it without resolving a model or populating another cache.
            let selection = self
                .catalog
                .default
                .as_ref()
                .filter(|selection| selection.provider_id == provider_id)
                .ok_or_else(|| RpcError::new(NOT_READY, "legacy provider client unavailable"))?;
            let key = cache_key(selection, CredentialFingerprint::Environment);
            let client = self
                .cached(&key)?
                .ok_or_else(|| RpcError::new(NOT_READY, "legacy provider client unavailable"))?;
            return discovery::discover(&client, provider_id, None, cancel)
                .await
                .map_err(|error| {
                    provider_error(NOT_READY, "provider model discovery failed", error)
                });
        }
        let credential = match &explicit_key {
            Some(key) => key.clone(),
            None => {
                let provider = saved.ok_or_else(discovery_unknown_provider)?;
                CredentialSource::select(
                    &provider.api_key_env,
                    &provider.api_key_file,
                    self.key_lookup.as_ref(),
                )?
                .materialize()?
                .value
            }
        };
        // Saved transport/timeouts are reused only for the exact saved target.
        // A new or changed target gets default transport and default timeouts;
        // it can never inherit saved headers or proxy credentials.
        let (mut config, transport) = match (saved, draft) {
            (Some(provider), None) | (Some(provider), Some(_))
                if saved_target && plugin.is_none() =>
            {
                (discovery::provider_config(provider), provider.transport())
            }
            (_, Some((profile, base_url))) => (
                discovery::draft_config(profile, base_url),
                TransportConfig::default(),
            ),
            _ => return Err(discovery_unknown_provider()),
        };
        let catalog_profile = config.profile;
        if matches!(plan, Some(PlanDiscovery::AnthropicMessages)) {
            config.profile = Profile::AnthropicMessages;
        }
        let client = match ChatClient::with_network(
            config,
            credential,
            transport,
            &|name| (self.key_lookup)(name),
            self.network(),
        ) {
            Ok(client) => client,
            Err(error) if draft_mode => return Err(discovery_target_error(error)),
            Err(error) => return Err(configuration_error(error)),
        };
        let mut report = discovery::discover(&client, provider_id, plan.as_ref(), cancel)
            .await
            .map_err(|error| provider_error(NOT_READY, "provider model discovery failed", error))?;
        report.profile = catalog_profile;
        Ok(report)
    }
}

fn same_generation_config(a: &ProviderConfig, b: &ProviderConfig) -> bool {
    a.thinking == b.thinking
        && a.reasoning_effort == b.reasoning_effort
        && a.anthropic_thinking == b.anthropic_thinking
        && a.responses_dynamic_tools == b.responses_dynamic_tools
        && a.responses_configuration_updates == b.responses_configuration_updates
}

fn active_model(resolved: ResolvedModel, client: Arc<ChatClient>) -> ActiveModel {
    // Reuse credentials and transport, and preserve the cached Arc when its
    // protocol configuration already matches; clone only when a different
    // thinking level overrides generation parameters.
    let client = if same_generation_config(&client.config, &resolved.config) {
        client
    } else {
        let mut adapted = (*client).clone();
        adapted.config = resolved.config.clone();
        Arc::new(adapted)
    };
    ActiveModel {
        selection: resolved.selection,
        config: resolved.config,
        client,
        capabilities: resolved.capabilities,
    }
}

/// Static, non-secret discovery request diagnostics.
fn discovery_parameter_error(code: &'static str) -> RpcError {
    RpcError::invalid_params("invalid model discovery parameters")
        .with_data(json!({ "code": code }))
}

fn discovery_target_error(error: ProviderError) -> RpcError {
    // Only the static code crosses this boundary; no URL, key or provider text.
    RpcError::invalid_params("invalid model discovery target")
        .with_data(json!({ "code": error.code() }))
}

fn discovery_unknown_provider() -> RpcError {
    RpcError::new(NOT_FOUND, "provider is not configured")
        .with_data(json!({ "code": "unknown_provider" }))
}

fn cache_key(selection: &ModelSelection, credential: CredentialFingerprint) -> ClientCacheKey {
    ClientCacheKey {
        provider_id: selection.provider_id.clone(),
        model_id: selection.model_id.clone(),
        credential,
        route: None,
    }
}

fn cache_unavailable() -> RpcError {
    RpcError::new(NOT_READY, "provider client cache unavailable")
}

fn configuration_error(error: ProviderError) -> RpcError {
    provider_error(CONFLICT, "provider configuration unavailable", error)
}

fn provider_error(code: i64, message: &'static str, error: ProviderError) -> RpcError {
    // These accessors promise static, non-secret codes. Never serialize an error
    // body, partial completion, source error, config, or transport description.
    RpcError::new(code, message).with_data(json!({
        "kind": error.kind(),
        "code": error.code(),
        "http_status": error.http_status(),
    }))
}

fn normalized_endpoint(config: &ProviderConfig) -> Option<reqwest::Url> {
    // Migration must use exactly the endpoint the selected adapter will send to.
    config.validate().ok()?;
    config.endpoint().ok()
}

#[cfg(test)]
#[path = "../../tests/unit/providers/registry.rs"]
mod tests;
