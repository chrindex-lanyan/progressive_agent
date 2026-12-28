//! Provider catalog settings RPC surface.
//!
//! Saving validates and publishes a fresh immutable catalog snapshot without
//! touching an executing turn: every step owns its resolved model. The file is
//! written after validation and before the swap, so a successful save always
//! survives a restart. Pre-publication failures preserve the live catalog and
//! its keys; an uncertain durability barrier requires recovery before new work.
//! Reset removes the overlay and republishes the TOML-derived base catalog.
//!
//! Projection contract: get returns the editable catalog; save/reset return
//! sanitized display receipts, not editor input. A client must clear one-time
//! credentials and perform an authoritative get after each successful mutation.
//! Failed refresh/uncertain writes must not allow another stale mutation.
//!
//! Every mutation and every read runs under one write lock. The revision is
//! content-addressed (overlay file SHA-256, or a canonical config baseline), so
//! two clients that both loaded the same state cannot silently overwrite each
//! other when they send \`expected_revision\`.

use super::*;
use crate::plugin_registry::PluginProviderDeclaration;
use crate::providers::catalog::{MaxOutputSource, ProviderCatalog, ProviderDefinition};
use crate::wire::STORAGE_ERROR;
use std::collections::{BTreeMap, BTreeSet};

fn storage_problem() -> RpcError {
    RpcError::new(STORAGE_ERROR, "provider settings could not be persisted")
}

fn credential_file_references(catalog: &ProviderCatalog) -> BTreeSet<std::path::PathBuf> {
    catalog
        .credential_file_paths()
        .map(std::path::Path::to_path_buf)
        .collect()
}

fn revision_problem() -> RpcError {
    RpcError::new(STORAGE_ERROR, "provider settings revision is unavailable")
}

fn settings_unavailable() -> RpcError {
    RpcError::new(NOT_READY, "provider settings are unavailable")
}

fn credential_problem() -> RpcError {
    RpcError::invalid_params("provider credentials are invalid").with_data(json!({
        "code": "provider_credentials_invalid",
        "field": "credentials",
    }))
}

/// Validates credential values before any filesystem mutation. The returned
/// map contains trimmed keys; no error ever includes a value.
fn validate_credentials(
    catalog: &ProviderCatalog,
    credentials: &BTreeMap<String, String>,
    clear_credentials: &[String],
) -> Result<(BTreeMap<String, String>, BTreeSet<String>), RpcError> {
    let mut normalized = BTreeMap::new();
    for (provider_id, value) in credentials {
        if !catalog.providers.contains_key(provider_id) {
            return Err(credential_problem());
        }
        let key = value.trim();
        if key.is_empty()
            || key.len() > crate::provider_settings::MAX_API_KEY_BYTES
            || key.chars().any(char::is_control)
        {
            return Err(credential_problem());
        }
        normalized.insert(provider_id.clone(), key.to_owned());
    }
    let mut clear = BTreeSet::new();
    for provider_id in clear_credentials {
        if !catalog.providers.contains_key(provider_id) || !clear.insert(provider_id.clone()) {
            return Err(credential_problem());
        }
        if normalized.contains_key(provider_id) {
            return Err(credential_problem());
        }
    }
    Ok((normalized, clear))
}

/// Applies paths and clear operations to the candidate catalog without touching
/// disk. The candidate is validated and its registry built before any key write.
fn apply_credentials(
    settings: &ProviderSettings,
    catalog: &mut ProviderCatalog,
    credentials: &BTreeMap<String, String>,
    clear: &BTreeSet<String>,
) -> Result<BTreeMap<String, std::path::PathBuf>, RpcError> {
    let mut paths = BTreeMap::new();
    for provider_id in credentials.keys() {
        let path = settings.new_managed_key_path(provider_id);
        paths.insert(provider_id.clone(), path.clone());
        let path = path
            .to_str()
            .filter(|path| std::path::Path::new(path).is_absolute())
            .ok_or_else(credential_problem)?;
        let provider = catalog
            .providers
            .get_mut(provider_id)
            .ok_or_else(credential_problem)?;
        // A directly submitted key is explicit: make the managed file the
        // authoritative source instead of letting a stale ENV reference win.
        provider.api_key_env.clear();
        provider.api_key_file = path.to_owned();
    }
    for provider_id in clear {
        if let Some(provider) = catalog.providers.get_mut(provider_id) {
            provider.api_key_file.clear();
        }
    }
    Ok(paths)
}

/// Keeps a live, secure managed key authoritative when a stale catalog save
/// omits explicit credentials or a clear. Without this, a draft loaded before a
/// direct-key save can repoint the provider at its old ENV/file and orphan the
/// managed key. An explicit new key or clear always wins, and a missing or
/// insecure managed file is never fabricated as configured.
fn preserve_managed_authority(
    settings: &crate::provider_settings::ProviderSettings,
    effective: &mut ProviderCatalog,
    live: &ProviderCatalog,
    credentials: &BTreeMap<String, String>,
    clear: &BTreeSet<String>,
) {
    for (provider_id, provider) in &mut effective.providers {
        if credentials.contains_key(provider_id) || clear.contains(provider_id) {
            continue;
        }
        let Some(live_provider) = live.providers.get(provider_id) else {
            continue;
        };
        let managed = std::path::Path::new(&live_provider.api_key_file);
        if !settings.managed_key_is_secure(provider_id, managed) {
            continue;
        }
        provider.api_key_file = live_provider.api_key_file.clone();
        provider.api_key_env.clear();
    }
}

/// Clears a managed path that no longer has a file behind it. This keeps a
/// stale catalog from reviving a deleted managed reference after a clear; an
/// existing but insecure file is retained so the UI can report unreadable
/// instead of silently dropping the reference.
fn normalize_missing_managed(
    settings: &crate::provider_settings::ProviderSettings,
    effective: &mut ProviderCatalog,
    credentials: &BTreeMap<String, String>,
    clear: &BTreeSet<String>,
) {
    for (provider_id, provider) in &mut effective.providers {
        if credentials.contains_key(provider_id) || clear.contains(provider_id) {
            continue;
        }
        let managed = std::path::Path::new(&provider.api_key_file);
        if settings.owns_managed_key(provider_id, managed) && !managed.exists() {
            provider.api_key_file.clear();
        }
    }
}

/// Removes managed references that the live catalog does not own. This is the
/// reset counterpart of managed-key authority: an orphan key file left after
/// reset (or after switching to an external reference) must not be resurrected
/// by a stale catalog draft. Explicit credentials and clears already ran and
/// always win.
fn normalize_unowned_managed_references(
    settings: &crate::provider_settings::ProviderSettings,
    effective: &mut ProviderCatalog,
    live: &ProviderCatalog,
    credentials: &BTreeMap<String, String>,
    clear: &BTreeSet<String>,
) {
    for (provider_id, provider) in &mut effective.providers {
        if credentials.contains_key(provider_id) || clear.contains(provider_id) {
            continue;
        }
        let managed = std::path::Path::new(&provider.api_key_file);
        if !settings.owns_managed_key(provider_id, managed) {
            continue;
        }
        let live_owns = live
            .providers
            .get(provider_id)
            .is_some_and(|provider| std::path::Path::new(&provider.api_key_file) == managed);
        if !live_owns {
            provider.api_key_file.clear();
        }
    }
}

fn revision_mismatch(current: &str) -> RpcError {
    RpcError::new(CONFLICT, "provider settings revision mismatch").with_data(json!({
        "code": "provider_settings_revision_mismatch",
        "current_revision": current,
    }))
}

/// A rejected startup overlay is retained on disk (never silently deleted), so
/// its static kind remains visible to the GUI until a successful save or reset.
fn settings_file_warning(settings: &ProviderSettings) -> Option<&'static str> {
    match settings.load() {
        Err(error) => match error.kind() {
            "invalid" => Some("provider_settings_file_invalid"),
            "insecure" => Some("provider_settings_file_insecure"),
            "oversized" => Some("provider_settings_file_oversized"),
            "unreadable" => Some("provider_settings_file_unreadable"),
            _ => None,
        },
        Ok(Some(catalog)) if catalog.validate().is_err() => Some("provider_settings_file_invalid"),
        Ok(_) => None,
    }
}

/// Metadata-only credential availability. Never reads or serializes a secret.
/// Environment precedence matches runtime selection: a non-blank ENV reference
/// wins, otherwise the 0600 key file is inspected, otherwise the provider is
/// considered unreferenced.
fn credential_state(provider: &ProviderDefinition) -> &'static str {
    if provider.account_ref.is_some() {
        return "plugin_account";
    }
    if !provider.api_key_env.is_empty()
        && std::env::var(&provider.api_key_env).is_ok_and(|value| !value.trim().is_empty())
    {
        return "configured";
    }
    if !provider.api_key_file.is_empty() {
        return file_credential_state(&provider.api_key_file);
    }
    if provider.api_key_env.is_empty() {
        "not_referenced"
    } else {
        "missing"
    }
}

fn file_credential_state(path: &str) -> &'static str {
    match std::fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return "missing",
        Err(_) => return "unreadable",
        Ok(_) => {}
    }
    // Keep the settings projection on the same rules as actual credential
    // resolution: owner-only 0600, one link, regular file and the size bound.
    if crate::providers::credentials::key_file_is_usable(std::path::Path::new(path)) {
        "configured"
    } else {
        "unreadable"
    }
}

fn credential_states(catalog: &ProviderCatalog) -> Value {
    let states: std::collections::BTreeMap<&str, &'static str> = catalog
        .providers
        .iter()
        .map(|(id, provider)| (id.as_str(), credential_state(provider)))
        .collect();
    json!(states)
}

// The editable catalog retains its numeric shape for older clients. Tell the
// editor which ceilings to leave blank without guessing from their values.
fn automatic_output_models(catalog: &ProviderCatalog) -> BTreeMap<&str, Vec<&str>> {
    let mut automatic = BTreeMap::<&str, Vec<&str>>::new();
    for (id, provider) in &catalog.providers {
        for (name, model) in &provider.models {
            if model.max_output_source == MaxOutputSource::DefaultFallback {
                automatic.entry(id).or_default().push(name);
            }
        }
    }
    automatic
}

// Validate at edit time only. Older catalogs can still load, and changing
// credentials or labels must not force a rewrite of an existing budget.
fn validate_model_budgets(
    catalog: &ProviderCatalog,
    previous: &ProviderCatalog,
) -> Result<(), RpcError> {
    for (id, provider) in &catalog.providers {
        let prior = previous.providers.get(id);
        for (name, model) in &provider.models {
            let output = model.output_reserve();
            if prior.and_then(|p| p.models.get(name)).is_some_and(|old| {
                old.context_window == model.context_window && old.output_reserve() == output
            }) {
                continue;
            }
            if crate::compaction::ContextBudget::new(model.context_window, output, None)
                .send_limit()
                == 0
            {
                return Err(RpcError::invalid_params(
                    "model output leaves no input space; reduce output_tokens or increase context_window",
                )
                .with_data(json!({
                    "code": "model_input_budget_exhausted",
                    "provider_id": id,
                    "model_id": name,
                })));
            }
        }
    }
    Ok(())
}

fn build_provider_settings_view(
    registry: &ProviderRegistry,
    source: CatalogSource,
    revision: String,
    provider_settings: Option<&ProviderSettings>,
    enabled_provider_plugins: &[PluginProviderDeclaration],
) -> Result<Value, RpcError> {
    let catalog = serde_json::to_value(registry.catalog())
        .map_err(|_| problem("provider catalog is unavailable"))?;
    let credential_state = credential_states(registry.catalog());
    let mut warnings: Vec<&str> = provider_settings
        .and_then(settings_file_warning)
        .into_iter()
        .collect();
    if let Some(settings) = provider_settings
        && settings.managed_key_cleanup_pending(&credential_file_references(registry.catalog()))
    {
        warnings.push("provider_key_cleanup_pending");
    }
    Ok(json!({
        "catalog": catalog,
        "source": source.as_str(),
        "settings_file": crate::provider_settings::SETTINGS_FILE,
        "revision": revision,
        "warnings": warnings,
        "credential_state": credential_state,
        "credentials_supported": provider_settings.is_some(),
        "defaults": {
            "automatic_output_models": automatic_output_models(registry.catalog()),
            "preset_plugins": enabled_provider_plugins.iter().map(|plugin| &plugin.id).collect::<Vec<_>>(),
            "provider": crate::providers::catalog::ProviderDefinition::default(),
            "model": crate::providers::catalog::ModelDefinition::default(),
        },
        "limits": crate::providers::catalog::limits(),
        "adapter_capabilities": crate::providers::capabilities::describe_with_plugins(enabled_provider_plugins),
        "search_policy_review": registry.search_policy_review(),
    }))
}

fn check_provider_revision(
    provider_settings: &ProviderSettings,
    expected_revision: Option<&str>,
) -> Result<(), RpcError> {
    let current = provider_settings
        .revision()
        .map_err(|_| revision_problem())?;
    if let Some(expected) = expected_revision
        && expected != current
    {
        return Err(revision_mismatch(&current));
    }
    Ok(())
}

fn map_durability_result<T>(
    result: Result<Result<T, crate::provider_settings::SettingsError>, tokio::task::JoinError>,
    tools: Option<&ToolHost>,
    protection: Option<crate::tools::CredentialProtection>,
    on_uncertain: impl FnOnce(),
) -> Result<T, RpcError> {
    match result {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(error)) if error.kind() != "durability_unknown" => Err(storage_problem()),
        _ => {
            // Publication may have occurred; retain every generation and
            // stop admission until restart reconciles the on-disk catalog.
            if let (Some(tools), Some(protection)) = (tools, protection) {
                tools.retain_uncertain_credential_protection(protection);
            }
            on_uncertain();
            Err(RpcError::new(
                STORAGE_ERROR,
                "provider settings durability is unknown; restart required",
            ))
        }
    }
}

impl RuntimeService {
    /// Current content-addressed revision. Callers must hold `catalog_write`.
    fn provider_revision(&self) -> Result<String, RpcError> {
        if let Some(settings) = &self.provider_settings {
            return settings.revision().map_err(|_| revision_problem());
        }
        // A process configured without a durable owner can still expose the
        // in-memory catalog read-only; its baseline revision is the effective
        // catalog itself.
        let bytes = serde_json::to_vec(self.registry().catalog())
            .map_err(|_| problem("provider catalog is unavailable"))?;
        Ok(format!("config:{}", digest(&bytes)))
    }

    /// The editable catalog for the settings UI.
    ///
    /// Full non-secret transport configuration (base URL, header ENV references,
    /// proxy URL/reference) is editable. Unlike save/reset receipts, this catalog
    /// can be edited and submitted again. No credential value exists here: a provider only
    /// names the environment variable to read (`api_key_env`), and header/proxy
    /// secrets are environment references as well.
    pub async fn provider_settings_get(&self) -> Result<Value, RpcError> {
        let _guard = self.catalog_write.lock().await;
        // Do not pair a potentially published on-disk revision with the old
        // live registry after an uncertain save or reset.
        self.check_catalog_settings_available()?;
        let revision = self.provider_revision()?;
        let registry = self.registry();
        build_provider_settings_view(
            &registry,
            self.catalog_source(),
            revision,
            self.provider_settings.as_ref(),
            &self.enabled_provider_plugins().unwrap_or_default(),
        )
    }

    /// Validates, persists, then hot-swaps the catalog.
    ///
    /// A rejected catalog never reaches the file and never replaces the live
    /// registry. The new registry is built before the write so a construction
    /// failure cannot leave a saved catalog that startup would load and reject.
    /// `expected_revision` is optional for backward compatibility; omitting it
    /// keeps the historical last-write-wins behavior.
    pub async fn provider_settings_save(
        &self,
        catalog: ProviderCatalog,
        expected_revision: Option<String>,
    ) -> Result<Value, RpcError> {
        self.provider_settings_save_credentials(
            catalog,
            expected_revision,
            BTreeMap::new(),
            Vec::new(),
        )
        .await
    }

    /// Saves the catalog plus optional write-only direct credentials.
    ///
    /// Validation, CAS and registry construction happen before any key write.
    /// New immutable key generations are staged before the catalog commit.
    /// A pre-commit failure leaves live keys intact; only unreferenced private
    /// files may remain. Cleared and superseded keys are pruned after commit.
    pub async fn provider_settings_save_credentials(
        &self,
        catalog: ProviderCatalog,
        expected_revision: Option<String>,
        credentials: BTreeMap<String, String>,
        clear_credentials: Vec<String>,
    ) -> Result<Value, RpcError> {
        self.provider_settings_save_request(crate::core::SaveProviderSettings {
            catalog,
            explicit_output_limits: false,
            expected_revision,
            credentials,
            clear_credentials,
        })
        .await
    }

    pub(crate) async fn provider_settings_save_request(
        &self,
        args: crate::core::SaveProviderSettings,
    ) -> Result<Value, RpcError> {
        self.check_catalog_settings_available()?;
        let provider_settings = self
            .provider_settings
            .clone()
            .ok_or_else(settings_unavailable)?;
        // Serializes the whole revision/validate/persist/publish sequence: the
        // file, the revision and the live registry can never describe different
        // catalogs.
        let _guard = self.catalog_write.lock().await;
        self.check_catalog_settings_available()?;
        let live_catalog = self.registry().catalog().clone();
        let (registry, mut receipt, referenced) = Self::persist_provider_save(
            &provider_settings,
            &live_catalog,
            self.enabled_provider_plugins().as_deref(),
            args,
            Some(self.tools.as_ref()),
            || self.poison(),
        )
        .await?;
        self.install_catalog(Arc::new(registry), CatalogSource::Settings);
        // Best-effort hygiene: keys for providers removed by this save or
        // left by an earlier failed operation are not credentials anymore.
        Self::prune_managed_keys_async(&provider_settings, referenced, &mut receipt).await;
        Ok(receipt)
    }

    /// Removes the durable overlay and republishes the base catalog.
    ///
    /// Reset accepts the same optional `expected_revision` guard as save, so a
    /// stale client cannot delete an overlay it never saw. Holding the same
    /// write lock means a concurrent save can never leave a deleted file next
    /// to a newly installed registry.
    pub async fn provider_settings_reset(
        &self,
        expected_revision: Option<String>,
    ) -> Result<Value, RpcError> {
        self.check_catalog_settings_available()?;
        let provider_settings = self
            .provider_settings
            .clone()
            .ok_or_else(settings_unavailable)?;
        let _guard = self.catalog_write.lock().await;
        self.check_catalog_settings_available()?;
        let (registry, mut receipt, referenced) = Self::persist_provider_reset(
            &provider_settings,
            self.enabled_provider_plugins().as_deref(),
            expected_revision,
            Some(self.tools.as_ref()),
            || self.poison(),
        )
        .await?;
        self.install_catalog(Arc::new(registry), CatalogSource::Config);
        Self::prune_managed_keys_async(&provider_settings, referenced, &mut receipt).await;
        Ok(receipt)
    }

    /// Hot-reload the durable provider catalog from disk on a running worker
    /// after the Workbench Host commits a save or reset.
    pub(crate) async fn reload_provider_settings_from_disk(
        &self,
        check_credential: impl Fn(&std::path::Path) -> Result<(), RpcError>,
    ) -> Result<(), RpcError> {
        let _guard = self.catalog_write.lock().await;
        self.check_catalog_settings_available()?;
        let provider_settings = self
            .provider_settings
            .clone()
            .ok_or_else(settings_unavailable)?;
        self.refresh_provider_plugins();
        let load_settings = provider_settings.clone();
        let loaded = tokio::task::spawn_blocking(move || load_settings.load())
            .await
            .map_err(|_| storage_problem())?
            .map_err(|_| storage_problem())?;
        let (catalog, source) = match loaded {
            Some(catalog) => (catalog, CatalogSource::Settings),
            None => (provider_settings.base().clone(), CatalogSource::Config),
        };
        for path in catalog.credential_file_paths() {
            check_credential(path)?;
        }
        provider_settings.check_workbench_credentials(&catalog)?;
        let registry = ProviderRegistry::new(catalog)?;
        let protection = self.tools.stage_catalog_credentials(registry.catalog())?;
        self.install_catalog(
            Arc::new(registry.with_credential_protection(protection)),
            source,
        );
        Ok(())
    }

    /// Shared save validation, CAS, key staging, and atomic catalog publication
    /// used by both `RuntimeService` and the Workbench `Host`.
    pub(crate) async fn persist_provider_save(
        provider_settings: &ProviderSettings,
        live_catalog: &ProviderCatalog,
        plugins: Option<&[PluginProviderDeclaration]>,
        args: crate::core::SaveProviderSettings,
        tools: Option<&ToolHost>,
        on_uncertain: impl FnOnce(),
    ) -> Result<(ProviderRegistry, Value, BTreeSet<PathBuf>), RpcError> {
        check_provider_revision(provider_settings, args.expected_revision.as_deref())?;
        let (normalized, clear) =
            validate_credentials(&args.catalog, &args.credentials, &args.clear_credentials)?;
        if args.expected_revision.is_none()
            && args.catalog.providers.iter().any(|(id, provider)| {
                provider.web_search_policy.as_ref().is_some_and(|policy| {
                    live_catalog
                        .providers
                        .get(id)
                        .and_then(|prior| prior.web_search_policy.as_ref())
                        != Some(policy)
                })
            })
        {
            return Err(RpcError::invalid_params(
                "expected_revision is required to enable search Allow",
            ));
        }
        let mut effective = args.catalog;
        let staged_paths =
            apply_credentials(provider_settings, &mut effective, &normalized, &clear)?;
        // A stale save that carries an old ENV/file must not silently orphan a
        // secure managed key. Explicit credentials and clears were applied
        // above and always win over this authority guard.
        preserve_managed_authority(
            provider_settings,
            &mut effective,
            live_catalog,
            &normalized,
            &clear,
        );
        // A stale direct catalog can still carry a managed path that a prior
        // clear deleted. Never persist a configured reference to a missing
        // managed file, even when the live catalog no longer points at it.
        normalize_missing_managed(provider_settings, &mut effective, &normalized, &clear);
        // After reset/switching away, an existing orphan file is not ownership:
        // clear a managed path that the live catalog no longer references.
        normalize_unowned_managed_references(
            provider_settings,
            &mut effective,
            live_catalog,
            &normalized,
            &clear,
        );
        effective.inherit_unchanged_fallbacks(live_catalog, args.explicit_output_limits);
        let mut registry = ProviderRegistry::new(effective)?;
        validate_model_budgets(registry.catalog(), live_catalog)?;
        // Save must not persist a default that every new turn would reject.
        // Empty/no-default and fully disabled catalogs remain saveable as long
        // as they do not claim an unusable default.
        registry.require_runnable_default(live_catalog)?;
        if let Some(plugins) = plugins {
            registry.validate_plugin_changes(live_catalog, plugins)?;
        }
        provider_settings.check_workbench_credentials(registry.catalog())?;
        let protection = tools
            .map(|tools| tools.stage_catalog_credentials(registry.catalog()))
            .transpose()?;
        let persisted = registry.catalog().clone();
        if !normalized.is_empty() {
            let settings = provider_settings.clone();
            tokio::task::spawn_blocking(move || {
                for (provider_id, key) in normalized {
                    settings.write_managed_key(&provider_id, &staged_paths[&provider_id], &key)?;
                }
                Ok::<(), crate::provider_settings::SettingsError>(())
            })
            .await
            .map_err(|_| storage_problem())?
            .map_err(|_| storage_problem())?;
        }
        // Publishing the catalog is the commit point for both rotations and
        // clears. Old generations remain untouched until this succeeds.
        let revision_settings = provider_settings.clone();
        let revision = map_durability_result(
            tokio::task::spawn_blocking(move || revision_settings.save_revision(&persisted)).await,
            tools,
            protection.clone(),
            on_uncertain,
        )?;
        let sanitized = registry.describe_with_plugins(plugins);
        let credential_state = credential_states(registry.catalog());
        let referenced = credential_file_references(registry.catalog());
        if let Some(protection) = protection {
            registry = registry.with_credential_protection(protection);
        }
        Ok((
            registry,
            json!({
                "catalog": sanitized,
                "source": CatalogSource::Settings.as_str(),
                "revision": revision,
                "warnings": Vec::<&str>::new(),
                "credential_state": credential_state,
                "credentials_supported": true,
            }),
            referenced,
        ))
    }

    /// Shared reset CAS and atomic overlay removal used by both `RuntimeService`
    /// and the Workbench `Host`.
    pub(crate) async fn persist_provider_reset(
        provider_settings: &ProviderSettings,
        plugins: Option<&[PluginProviderDeclaration]>,
        expected_revision: Option<String>,
        tools: Option<&ToolHost>,
        on_uncertain: impl FnOnce(),
    ) -> Result<(ProviderRegistry, Value, BTreeSet<PathBuf>), RpcError> {
        check_provider_revision(provider_settings, expected_revision.as_deref())?;
        let mut registry = ProviderRegistry::new(provider_settings.base().clone())?;
        provider_settings.check_workbench_credentials(registry.catalog())?;
        let protection = tools
            .map(|tools| tools.stage_catalog_credentials(registry.catalog()))
            .transpose()?;
        // Compute the baseline revision before deleting the overlay so a
        // hypothetical serialization failure cannot split file and registry.
        let revision = provider_settings
            .config_revision()
            .map_err(|_| revision_problem())?;
        let reset_settings = provider_settings.clone();
        map_durability_result(
            tokio::task::spawn_blocking(move || reset_settings.reset()).await,
            tools,
            protection.clone(),
            on_uncertain,
        )?;
        let sanitized = registry.describe_with_plugins(plugins);
        let referenced = credential_file_references(registry.catalog());
        if let Some(protection) = protection {
            registry = registry.with_credential_protection(protection);
        }
        Ok((
            registry,
            json!({
                "catalog": sanitized,
                "source": CatalogSource::Config.as_str(),
                "revision": revision,
                "warnings": Vec::<&str>::new(),
            }),
            referenced,
        ))
    }

    /// Host-level projection reusing the exact Core provider settings contract.
    #[cfg(any(target_os = "linux", windows))]
    pub(crate) fn host_provider_settings_get(
        provider_settings: &ProviderSettings,
        registry: &ProviderRegistry,
        source: CatalogSource,
        enabled_provider_plugins: &[PluginProviderDeclaration],
    ) -> Result<Value, RpcError> {
        let revision = provider_settings
            .revision()
            .map_err(|_| revision_problem())?;
        build_provider_settings_view(
            registry,
            source,
            revision,
            Some(provider_settings),
            enabled_provider_plugins,
        )
    }

    pub(crate) fn append_provider_warning(receipt: &mut Value, code: &str) {
        let warnings = match receipt.get_mut("warnings").and_then(Value::as_array_mut) {
            Some(warnings) => warnings,
            None => {
                receipt["warnings"] = json!([]);
                receipt["warnings"]
                    .as_array_mut()
                    .expect("warnings array initialized")
            }
        };
        if !warnings
            .iter()
            .any(|existing| existing.as_str() == Some(code))
        {
            warnings.push(json!(code));
        }
    }

    /// Best-effort cleanup of superseded/cleared managed keys after publication
    /// (and, on the Workbench Host, after all live workers reload).
    pub(crate) async fn prune_managed_keys_async(
        provider_settings: &ProviderSettings,
        referenced: BTreeSet<PathBuf>,
        receipt: &mut Value,
    ) {
        let prune_settings = provider_settings.clone();
        let pruned = tokio::task::spawn_blocking(move || {
            prune_settings.prune_unreferenced_managed_keys(&referenced)
        })
        .await
        .map_err(|_| ())
        .and_then(|result| result.map_err(|_| ()));
        if pruned.is_err() {
            log::warn!("cannot prune unreferenced managed provider keys");
            Self::append_provider_warning(receipt, "provider_key_cleanup_pending");
        }
    }

    fn check_catalog_settings_available(&self) -> Result<(), RpcError> {
        if self.closing.load(Ordering::SeqCst) || self.is_poisoned() {
            return Err(RpcError::new(
                NOT_READY,
                "runtime is closing or requires recovery",
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod warning_tests {
    use super::*;

    #[test]
    fn append_provider_warning_preserves_existing_warnings_without_duplicates() {
        let mut receipt = json!({"warnings": ["existing_warning"]});
        RuntimeService::append_provider_warning(&mut receipt, "provider_key_cleanup_pending");
        RuntimeService::append_provider_warning(&mut receipt, "provider_key_cleanup_pending");
        assert_eq!(
            receipt["warnings"],
            json!(["existing_warning", "provider_key_cleanup_pending"])
        );
    }
}
