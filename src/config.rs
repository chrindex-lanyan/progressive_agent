//! Core configuration.
//!
//! The core owns runtime paths, the logical client capacity and the launch
//! description of the trusted ingress plugin. The plugin's own configuration
//! (IngressConfig::config) is forwarded verbatim. Validation only checks that
//! it is an object and that `token_env` does not name the transport variable;
//! it never reads, validates or logs authentication token values.
//!
//! Loading a configuration file does not create directories, does not start
//! child processes, does not read provider credentials from the environment
//! and does not inspect the filesystem beyond reading the configuration file
//! itself. It does read the explicitly allowlisted configuration variables in
//! [`CONFIGURATION_ENV_NAMES`]; credential values such as
//! `PA_PROVIDER_API_KEY` or `PA_DEBUG_UI_TOKEN` are never consulted here.
//! Precedence is built-in defaults < TOML < allowlisted environment overrides
//! < per-session settings (resolved by the runtime, never by startup code).
//! The provider, runtime and tool sections are optional: with no provider
//! configured the core still starts and refuses execution.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fmt;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};

pub(crate) const JOURNAL_CACHE_ENV: &str = "PA_STORAGE_JOURNAL_CACHE_MAX_BYTES";
pub(crate) const JOURNAL_MAP_ENV: &str = "PA_STORAGE_JOURNAL_MAP_MAX_BYTES";
pub(crate) const JOURNAL_MAP_MIB: std::ops::RangeInclusive<u16> = 256..=32768;

/// Every environment variable that configuration loading may consult.
///
/// The list is exhaustive by design: only these startup-domain fields can be
/// overridden from the environment, and every value is treated as
/// configuration text, never as a credential. `PA_PROVIDER_API_KEY` and
/// `PA_DEBUG_UI_TOKEN` carry values rather than configuration references and
/// are deliberately absent; the legacy provider variable below is
/// `PA_PROVIDER_API_KEY_ENV`, whose value is the *name* of a credential
/// variable and is never resolved during loading or validation.
pub const CONFIGURATION_ENV_NAMES: &[&str] = &[
    "PA_DATA_DIR",
    "PA_WORKSPACE_DIR",
    "PA_MAX_CLIENTS",
    "PA_LOG_LEVEL",
    "PA_RUNTIME_CONTEXT_BUDGET_TOKENS",
    "PA_RUNTIME_APPROVAL_TIMEOUT_SECONDS",
    "PA_PROMPT_GLOBAL",
    "PA_PROMPT_WORKSPACE",
    "PA_PROVIDER_PROFILE",
    "PA_PROVIDER_BASE_URL",
    "PA_PROVIDER_MODEL",
    "PA_PROVIDER_API_KEY_ENV",
    "PA_PROVIDER_CONNECT_TIMEOUT_MS",
    "PA_PROVIDER_IDLE_TIMEOUT_MS",
    "PA_PROVIDER_TOTAL_TIMEOUT_MS",
    "PA_MODEL_PROVIDER",
    "PA_MODEL_ID",
    "PA_INGRESS_CONFIG_JSON",
    "PA_EXPORTS_TTL_SECONDS",
    JOURNAL_CACHE_ENV,
    JOURNAL_MAP_ENV,
];

const MAX_ENV_PATH_BYTES: usize = 8_192;
const MAX_ENV_LOG_LEVEL_BYTES: usize = 16;
const MAX_ENV_PROVIDER_PROFILE_BYTES: usize = 32;
const MAX_ENV_PROVIDER_URL_BYTES: usize = 4_096;
const MAX_ENV_PROVIDER_MODEL_BYTES: usize = 256;
const MAX_ENV_PROVIDER_KEY_NAME_BYTES: usize = 256;
/// Matches the prompt limit enforced by `crate::prompts`.
const MAX_ENV_PROMPT_BYTES: usize = 128 * 1024;
const MAX_ENV_INGRESS_CONFIG_JSON_BYTES: usize = 64 * 1024;

/// Linux `sockaddr_un.sun_path` is 108 bytes including the terminating NUL,
/// so a public workspaces socket path may use at most 107 bytes.
/// `src/workspaces/socket.rs` enforces the same bound at bind time; checking it
/// here turns a startup failure into an actionable configuration error.
#[cfg(target_os = "linux")]
const LINUX_SOCKET_PATH_MAX_BYTES: usize = 107;

/// Appended to the implicit Core data directory before binding: `src/main.rs`
/// passes `<data_dir>/workspaces` to the registry and `socket.rs` appends
/// `workspaces.sock`.
#[cfg(target_os = "linux")]
const IMPLICIT_WORKSPACES_SOCKET_SUFFIX: &str = "/workspaces/workspaces.sock";

/// Appended to an explicit `[workspaces].data_dir`, which is passed to the
/// registry directly, so only the socket file name is added.
#[cfg(target_os = "linux")]
const EXPLICIT_WORKSPACES_SOCKET_SUFFIX: &str = "/workspaces.sock";

/// Measured size of the model request Core builds before any conversation
/// history exists: system prompt, workspace environment and the default tool
/// schema, encoded as JSON. Measured 2026-11-26 on the default tool set:
/// 40,784 body bytes (the M1 fixture's first request).
///
/// This is a floor for the advisory `--check-config` diagnostics only; the
/// runtime window gate remains authoritative. Real sessions can be larger
/// (more tools, instructions or history) and can be smaller (restricted tools),
/// which is why this never rejects a model by itself.
const ESTIMATED_EMPTY_HISTORY_REQUEST_BODY_BYTES: usize = 40_784;

/// `src/runtime/turn.rs` adds the model's output reserve plus 256 bytes before
/// comparing a request with the window; the advisory estimate uses the same
/// contract so operators see the number the gate would use.
const REQUEST_ESTIMATOR_OVERHEAD_TOKENS: usize = 256;

/// Which pathname, if any, a start-up mode asks Linux to bind as the
/// workspaces socket. Only the two socket-bearing layouts pay the AF_UNIX
/// pathname budget; `--legacy-single-workspace` and a workbench worker never
/// create that socket.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WorkspaceSocketPath {
    /// The selected mode binds no workspaces socket.
    NotUsed,
    /// `[workspaces].data_dir` (also selected by `--workspace-state`) is the
    /// registry root, so `/workspaces.sock` is appended.
    Explicit,
    /// The default Linux multi-workspace service uses
    /// `<data_dir>/workspaces/workspaces.sock`.
    Implicit,
}

impl WorkspaceSocketPath {
    /// Resolves the layout from the same inputs that select the start-up branch
    /// in `src/main.rs`.
    ///
    /// `--check-config` passes the inputs of the mode it would start: clap
    /// forbids combining it with `--legacy-single-workspace`, `--headless` or
    /// `--workbench-worker`, so it validates either an explicit
    /// `[workspaces]`/`--workspace-state` layout or the implicit Linux default.
    pub fn for_startup(
        worker: bool,
        legacy_single_workspace: bool,
        headless: bool,
        workspaces_configured: bool,
        linux: bool,
    ) -> Self {
        if worker || legacy_single_workspace || !(linux || workspaces_configured || headless) {
            Self::NotUsed
        } else if workspaces_configured {
            Self::Explicit
        } else {
            Self::Implicit
        }
    }
}

/// Runtime configuration of the core.
#[derive(Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// Directory owned by the core for persistent state.
    pub data_dir: PathBuf,
    /// Operator workspace root exposed to the agent.
    pub workspace_dir: PathBuf,
    /// Core-owned multi-workspace service; absent for older single-root deployments.
    pub workspaces: Option<WorkspaceServiceConfig>,
    /// Maximum number of logical clients shared by every ingress plugin.
    pub max_clients: usize,
    /// One of: trace, debug, info, warn, error, off.
    pub log_level: String,
    /// Trusted ingress plugin managed by the host.
    pub ingress: IngressConfig,
    /// Optional model provider. None means no provider is configured; loading
    /// this configuration never reads an API key or contacts the network.
    pub provider: Option<crate::providers::chat::ProviderConfig>,
    /// Manual catalog, mutually exclusive with the legacy provider section.
    pub catalog: crate::providers::catalog::ProviderCatalog,
    pub prompts: crate::prompts::PromptSettings,
    pub exports: crate::exports::ExportSettings,
    pub storage: crate::storage::StorageSettings,
    /// Runtime execution budgets and approval policy.
    pub runtime: crate::runtime::RuntimeSettings,
    /// Tool limits and the explicitly registered executors.
    pub tools: crate::tools::ToolSettings,
    /// Optional MCP servers configured at startup.
    pub mcp: crate::mcp::McpSettings,
}

/// A Core-owned workspace catalog and operator-approved local directory roots.
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceServiceConfig {
    pub data_dir: PathBuf,
    pub allowed_roots: Vec<PathBuf>,
}

impl WorkspaceServiceConfig {
    pub fn validate(&self) -> Result<()> {
        validate_directory("workspaces.data_dir", &self.data_dir)?;
        if !self.data_dir.is_absolute() || self.data_dir.parent().is_none() {
            bail!(
                "workspaces.data_dir must be an absolute private directory below the filesystem root"
            );
        }
        if self.allowed_roots.is_empty() || self.allowed_roots.len() > 32 {
            bail!("workspaces.allowed_roots must contain 1 to 32 absolute directories");
        }
        for root in &self.allowed_roots {
            validate_directory("workspaces.allowed_roots entry", root)?;
            if !root.is_absolute() || root.parent().is_none() {
                bail!(
                    "workspaces.allowed_roots entries must be absolute directories below the filesystem root"
                );
            }
        }
        Ok(())
    }
}

/// Host-to-ingress protocol selected only in startup TOML.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum IngressTransport {
    #[default]
    Stdio,
    Loopback,
}

/// Launch description of the trusted ingress plugin.
///
/// The value of 'config' is an opaque JSON object. The core passes it through
/// verbatim; the plugin interprets it, including any authentication settings.
#[derive(Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct IngressConfig {
    /// Host-to-plugin RPC transport. Only startup TOML may select it.
    pub transport: IngressTransport,
    /// Plugin name reported to the core.
    pub name: String,
    /// Optional plugin executable. The host prefers plugins/webui/webui in a
    /// release or a sibling webui Cargo artifact. No alternate UI is selected.
    pub command: Option<PathBuf>,
    /// Command line arguments passed to the plugin.
    pub args: Vec<String>,
    /// Optional working directory for the plugin process.
    pub cwd: Option<PathBuf>,
    /// Environment variable names passed through to the plugin; everything
    /// else is removed from the child environment.
    pub env_allowlist: Vec<String>,
    /// Time allowed for the plugin to become ready.
    pub startup_timeout_ms: u64,
    /// Time allowed for a graceful plugin shutdown.
    pub shutdown_timeout_ms: u64,
    /// Number of restart attempts after an unexpected exit.
    pub restart_attempts: u32,
    /// Opaque plugin configuration, except for the reserved environment check.
    pub config: serde_json::Value,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            data_dir: PathBuf::from(".progressive-agent"),
            workspace_dir: PathBuf::from("."),
            workspaces: None,
            max_clients: 4,
            log_level: String::from("info"),
            ingress: IngressConfig::default(),
            provider: None,
            catalog: crate::providers::catalog::ProviderCatalog::default(),
            prompts: crate::prompts::PromptSettings::default(),
            exports: crate::exports::ExportSettings::default(),
            storage: crate::storage::StorageSettings::default(),
            runtime: crate::runtime::RuntimeSettings::default(),
            tools: crate::tools::ToolSettings::default(),
            mcp: crate::mcp::McpSettings::default(),
        }
    }
}

impl Default for IngressConfig {
    fn default() -> Self {
        Self {
            transport: IngressTransport::default(),
            name: String::from("webui"),
            command: None,
            args: Vec::new(),
            cwd: None,
            env_allowlist: vec![
                String::from("PATH"),
                String::from("HOME"),
                String::from("PA_DEBUG_UI_TOKEN"),
            ],
            startup_timeout_ms: 10_000,
            shutdown_timeout_ms: 3_000,
            restart_attempts: 3,
            config: serde_json::json!({
                "bind": "127.0.0.1",
                "port": 8787,
                "token_env": "PA_DEBUG_UI_TOKEN",
                "idle_timeout_seconds": 1800,
            }),
        }
    }
}

impl fmt::Debug for Config {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Config")
            .field("data_dir", &self.data_dir)
            .field("workspace_dir", &self.workspace_dir)
            .field("workspace_service_configured", &self.workspaces.is_some())
            .field("max_clients", &self.max_clients)
            .field("log_level", &self.log_level)
            .field("ingress", &self.ingress)
            // Provider URLs, model parameters and the credential environment
            // variable name are configuration values and are never rendered.
            .field("provider_configured", &self.provider.is_some())
            .field("catalog_provider_count", &self.catalog.providers.len())
            .field("prompts", &self.prompts)
            .field("tools_executor_count", &self.tools.executors.len())
            .finish()
    }
}

impl fmt::Debug for IngressConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("IngressConfig")
            .field("transport", &self.transport)
            .field("name", &self.name)
            .field("command", &self.command)
            .field("args_count", &self.args.len())
            .field("cwd", &self.cwd)
            .field("env_allowlist_count", &self.env_allowlist.len())
            .field("startup_timeout_ms", &self.startup_timeout_ms)
            .field("shutdown_timeout_ms", &self.shutdown_timeout_ms)
            .field("restart_attempts", &self.restart_attempts)
            .field("config", &"<opaque: not displayed>")
            .finish()
    }
}

/// Tracks whether startup configuration explicitly specified key directories
/// (via TOML or environment variables) instead of relying on built-in defaults.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ConfigLoadOrigin {
    pub explicit_workspace: bool,
    pub explicit_data_dir: bool,
}

impl Config {
    /// Loads the configuration.
    ///
    /// The layers are: built-in defaults, then the TOML file (when a path is
    /// given), then the allowlisted environment overrides in
    /// [`CONFIGURATION_ENV_NAMES`]. Only after all three layers are merged is
    /// the single path-anchoring pass applied, so a relative environment path
    /// uses exactly the same base as a relative TOML path: the directory that
    /// contains the configuration file, or the process current directory when
    /// no file was given. Absolute paths are kept unchanged.
    ///
    /// Environment variables that are absent leave the TOML/default value
    /// untouched. A configured empty prompt is a real override (it is not
    /// treated as unset). Credential values are never read: the legacy
    /// provider variable accepted here is `PA_PROVIDER_API_KEY_ENV`, whose
    /// value is a variable *name*.
    ///
    /// This function only reads the file and the allowlisted variables. It
    /// does not create directories, resolve executor programs, read provider
    /// credentials, contact the network, or start the ingress plugin. Callers
    /// should run [`Config::validate`] before using the result.
    pub fn load(path: Option<&Path>) -> Result<Self> {
        Self::load_with_env(path, |name| std::env::var_os(name))
    }

    /// Testable form of [`Config::load`] with an injected environment lookup.
    ///
    /// The lookup is called only for the names in
    /// [`CONFIGURATION_ENV_NAMES`], once each, and is never called for a
    /// credential variable. Missing values mean "not configured".
    pub fn load_with_env<F>(path: Option<&Path>, lookup: F) -> Result<Self>
    where
        F: FnMut(&str) -> Option<OsString>,
    {
        Self::load_tracking_workspace(path, lookup).map(|(config, _)| config)
    }

    /// Also report whether the operator explicitly supplied `workspace_dir` or
    /// `data_dir` (via TOML or environment variables).
    pub fn load_tracking_startup<F>(
        path: Option<&Path>,
        mut lookup: F,
    ) -> Result<(Self, ConfigLoadOrigin)>
    where
        F: FnMut(&str) -> Option<OsString>,
    {
        let (mut config, base, mut origin) = match path {
            None => (
                Self::default(),
                current_directory()?,
                ConfigLoadOrigin::default(),
            ),
            Some(path) => {
                let text = std::fs::read_to_string(path).map_err(|error| {
                    anyhow!(
                        "failed to read configuration file {}: {}",
                        path.display(),
                        error
                    )
                })?;
                let config = from_toml(&text)?;
                let table = text
                    .parse::<toml::Table>()
                    .map_err(|_| anyhow!("failed to parse configuration file: invalid TOML"))?;
                let explicit_workspace = table.contains_key("workspace_dir");
                let explicit_data_dir = table.contains_key("data_dir")
                    || table
                        .get("workspaces")
                        .and_then(|value| value.as_table())
                        .is_some_and(|workspaces| workspaces.contains_key("data_dir"));
                (
                    config,
                    configuration_base(path)?,
                    ConfigLoadOrigin {
                        explicit_workspace,
                        explicit_data_dir,
                    },
                )
            }
        };
        let mut env_data_dir = false;
        config.apply_environment(|name| {
            let value = lookup(name);
            if name == "PA_WORKSPACE_DIR" && value.is_some() {
                origin.explicit_workspace = true;
            }
            if name == "PA_DATA_DIR" && value.is_some() {
                env_data_dir = true;
                origin.explicit_data_dir = true;
            }
            value
        })?;
        // A single anchoring pass over the merged result: relative values from
        // the file and from the environment share one base.
        config.anchor(&base);
        if env_data_dir && let Some(workspaces) = config.workspaces.as_mut() {
            workspaces.data_dir = config.data_dir.clone();
        }
        config.catalog.downgrade_loaded_legacy_search_allow();
        Ok((config, origin))
    }

    /// Also report whether the operator supplied the legacy workspace root.
    /// A configured `workspace_dir = "."` is not the same as an omitted key.
    pub fn load_tracking_workspace<F>(path: Option<&Path>, lookup: F) -> Result<(Self, bool)>
    where
        F: FnMut(&str) -> Option<OsString>,
    {
        Self::load_tracking_startup(path, lookup)
            .map(|(config, origin)| (config, origin.explicit_workspace))
    }

    /// Checks the loaded configuration without touching the filesystem and
    /// without reading any environment variable.
    ///
    /// Provider, runtime and tool settings are checked purely by syntax and
    /// bounds: credentials are referenced by name only, executor programs are
    /// not resolved and the sensitive-environment policy is enforced later by
    /// the ToolHost at startup. Error messages intentionally never repeat
    /// configuration values, plugin arguments or potential secrets.
    pub fn validate(&self) -> Result<()> {
        if self.max_clients == 0 || self.max_clients > u32::MAX as usize {
            bail!("max_clients must be between 1 and {}", u32::MAX);
        }
        let min = u64::from(*JOURNAL_MAP_MIB.start()) << 20;
        let max = u64::from(*JOURNAL_MAP_MIB.end()) << 20;
        if !(min..=max).contains(&self.storage.journal_map_max_bytes) {
            bail!("storage.journal_map_max_bytes must be between {min} and {max}");
        }
        validate_directory("data_dir", &self.data_dir)?;
        validate_directory("workspace_dir", &self.workspace_dir)?;
        if let Some(workspaces) = &self.workspaces {
            workspaces.validate()?;
        }
        if !is_supported_log_level(&self.log_level) {
            bail!("log_level must be one of: trace, debug, info, warn, error, off");
        }
        self.ingress.validate()?;
        if let Some(provider) = self.provider.as_ref() {
            // ProviderConfig::validate is pure: it never reads an environment
            // variable or resolves a host. Its error text is mapped to a
            // static message so no URL or credential reference is echoed.
            provider
                .validate()
                .map_err(|_| anyhow!("provider configuration is invalid"))?;
        }
        self.effective_catalog()?;
        self.prompts
            .validate()
            .map_err(|_| anyhow!("prompt settings are invalid"))?;
        self.runtime
            .validate()
            .map_err(|_| anyhow!("runtime settings are invalid"))?;
        self.tools
            .validate()
            .map_err(|error| anyhow::anyhow!(error.message()))?;
        self.exports
            .validate()
            .map_err(|_| anyhow!("export settings are invalid"))?;
        self.mcp
            .validate()
            .map_err(|err| anyhow!("mcp settings are invalid: {err}"))?;
        Ok(())
    }

    /// Checks the Linux AF_UNIX pathname budget for the workspaces socket that
    /// the selected start-up mode would bind.
    ///
    /// This is separate from [`Config::validate`] because the budget depends on
    /// the mode: `--legacy-single-workspace` and a workbench worker never create
    /// the socket, so their `data_dir` is not length-limited. The check stays
    /// lexical (no filesystem access); the registry canonicalizes the parent
    /// later, so a written path that would resolve shorter may still be
    /// rejected, which keeps the error actionable.
    #[cfg(target_os = "linux")]
    pub fn validate_workspaces_socket_paths(&self, layout: WorkspaceSocketPath) -> Result<()> {
        match layout {
            WorkspaceSocketPath::NotUsed => Ok(()),
            WorkspaceSocketPath::Implicit => validate_socket_path_budget(
                "data_dir",
                &self.data_dir,
                IMPLICIT_WORKSPACES_SOCKET_SUFFIX,
            ),
            WorkspaceSocketPath::Explicit => {
                let workspaces = self.workspaces.as_ref().ok_or_else(|| {
                    anyhow!("explicit workspaces socket layout requires a [workspaces] section")
                })?;
                validate_socket_path_budget(
                    "workspaces.data_dir",
                    &workspaces.data_dir,
                    EXPLICIT_WORKSPACES_SOCKET_SUFFIX,
                )
            }
        }
    }

    /// The workspace socket is Linux-only; other targets keep the legacy
    /// single-workspace path, so this is always a no-op there.
    #[cfg(not(target_os = "linux"))]
    pub fn validate_workspaces_socket_paths(&self, _layout: WorkspaceSocketPath) -> Result<()> {
        Ok(())
    }

    pub fn effective_catalog(&self) -> Result<crate::providers::catalog::ProviderCatalog> {
        let explicit = !self.catalog.providers.is_empty() || self.catalog.default.is_some();
        if self.provider.is_some() && explicit {
            bail!("choose either legacy provider or catalog, not both");
        }
        let catalog = if explicit {
            self.catalog.clone()
        } else {
            let legacy =
                crate::providers::catalog::ProviderCatalog::from_legacy(self.provider.clone());
            match self.runtime.context_budget_tokens {
                Some(budget) => legacy.with_legacy_budget(budget),
                None => legacy,
            }
        };
        catalog
            .validate()
            .map_err(|_| anyhow!("provider catalog is invalid"))?;
        Ok(catalog)
    }

    /// Advisory diagnostics for `--check-config`: an enabled model whose
    /// declared `context_window` cannot fit the measured empty-history request
    /// envelope.
    ///
    /// The estimate follows the runtime gate contract
    /// (`body_bytes + max_output_tokens + 256`, see `src/runtime/turn.rs`). It
    /// is deliberately advisory: the same model can work after tools are
    /// removed, so startup must not reject it. The returned strings name the
    /// provider/model, the declared window, the estimated requirement and the
    /// actionable fix; they never contain prompts, credentials or request
    /// bodies.
    pub fn context_window_diagnostics(&self) -> Result<Vec<String>> {
        let catalog = self.effective_catalog()?;
        let mut diagnostics = Vec::new();
        for (provider_id, provider) in &catalog.providers {
            if !provider.enabled {
                continue;
            }
            for (model_id, model) in &provider.models {
                if !model.enabled || !model.tools {
                    continue;
                }
                // Mirror ProviderDefinition::config's effective output reserve.
                let output = model.output_tokens.unwrap_or(
                    model
                        .max_output_tokens
                        .min(crate::providers::catalog::DEFAULT_OUTPUT_TOKENS),
                ) as usize;
                let required = ESTIMATED_EMPTY_HISTORY_REQUEST_BODY_BYTES
                    .saturating_add(output)
                    .saturating_add(REQUEST_ESTIMATOR_OVERHEAD_TOKENS);
                if (model.context_window as usize) < required {
                    diagnostics.push(format!(
                        "model {provider_id}/{model_id} declares context_window={} tokens; one empty-history request already needs about {required} tokens (system prompt + tool schema + max_output_tokens {output} + {REQUEST_ESTIMATOR_OVERHEAD_TOKENS}). Raise context_window to at least {required}, or reduce the tool set.",
                        model.context_window
                    ));
                }
            }
        }
        Ok(diagnostics)
    }

    /// Anchors relative paths to the directory that contains the configuration
    /// file; absolute paths are left unchanged.
    fn anchor(&mut self, base: &Path) {
        self.data_dir = anchored(base, &self.data_dir);
        self.workspace_dir = anchored(base, &self.workspace_dir);
        for directory in self.runtime.skills.extra_dirs.values_mut() {
            *directory = anchored(base, directory);
        }
        if let Some(command) = self.ingress.command.as_mut() {
            let resolved = anchored(base, command.as_path());
            *command = resolved;
        }
        if let Some(cwd) = self.ingress.cwd.as_mut() {
            let resolved = anchored(base, cwd.as_path());
            *cwd = resolved;
        }
        for executor in self.tools.executors.values_mut() {
            let resolved = anchored(base, executor.program.as_path());
            executor.program = resolved;
        }
    }

    /// Applies the allowlisted environment layer over the default/TOML value.
    ///
    /// Values are parsed as configuration text and every error names only the
    /// variable and a static rule; a configured value is never repeated in an
    /// error message. The lookup is invoked exactly once per whitelisted name.
    fn apply_environment<F>(&mut self, lookup: F) -> Result<()>
    where
        F: FnMut(&str) -> Option<OsString>,
    {
        let values = read_environment(lookup)?;

        // --- core startup domain -------------------------------------------------
        if let Some(value) = environment_string(&values, "PA_DATA_DIR", MAX_ENV_PATH_BYTES)? {
            if value.is_empty() {
                bail!("PA_DATA_DIR must not be empty");
            }
            self.data_dir = PathBuf::from(value);
        }
        if let Some(value) = environment_string(&values, "PA_WORKSPACE_DIR", MAX_ENV_PATH_BYTES)? {
            if value.is_empty() {
                bail!("PA_WORKSPACE_DIR must not be empty");
            }
            self.workspace_dir = PathBuf::from(value);
        }
        if let Some(value) = environment_unsigned::<usize>(&values, "PA_MAX_CLIENTS")? {
            self.max_clients = value;
        }
        if let Some(value) = environment_string(&values, "PA_LOG_LEVEL", MAX_ENV_LOG_LEVEL_BYTES)? {
            self.log_level = value.to_owned();
        }

        // --- runtime budgets -----------------------------------------------------
        if let Some(value) =
            environment_unsigned::<usize>(&values, "PA_RUNTIME_CONTEXT_BUDGET_TOKENS")?
        {
            self.runtime.context_budget_tokens = Some(value);
        }
        if let Some(value) = environment_unsigned::<u32>(&values, "PA_RUNTIME_MAX_TEAM_MEMBERS")? {
            self.runtime.max_team_members = value;
        }
        if let Some(value) =
            environment_unsigned::<u64>(&values, "PA_RUNTIME_APPROVAL_TIMEOUT_SECONDS")?
        {
            self.runtime.approval_timeout_seconds = value;
        }

        // --- global / workspace prompts (raw bytes; empty is an override) --------
        if let Some(value) = environment_string(&values, "PA_PROMPT_GLOBAL", MAX_ENV_PROMPT_BYTES)?
        {
            self.prompts.global = Some(value.to_owned());
        }
        if let Some(value) =
            environment_string(&values, "PA_PROMPT_WORKSPACE", MAX_ENV_PROMPT_BYTES)?
        {
            self.prompts.workspace = Some(value.to_owned());
        }

        // --- provider / catalog --------------------------------------------------
        let model_provider =
            environment_string(&values, "PA_MODEL_PROVIDER", MAX_ENV_PROVIDER_MODEL_BYTES)?;
        let model_id = environment_string(&values, "PA_MODEL_ID", MAX_ENV_PROVIDER_MODEL_BYTES)?;
        let provider_profile = environment_string(
            &values,
            "PA_PROVIDER_PROFILE",
            MAX_ENV_PROVIDER_PROFILE_BYTES,
        )?;
        let provider_base_url =
            environment_string(&values, "PA_PROVIDER_BASE_URL", MAX_ENV_PROVIDER_URL_BYTES)?;
        let provider_model =
            environment_string(&values, "PA_PROVIDER_MODEL", MAX_ENV_PROVIDER_MODEL_BYTES)?;
        let provider_key_env = environment_string(
            &values,
            "PA_PROVIDER_API_KEY_ENV",
            MAX_ENV_PROVIDER_KEY_NAME_BYTES,
        )?;
        let provider_connect =
            environment_unsigned::<u64>(&values, "PA_PROVIDER_CONNECT_TIMEOUT_MS")?;
        let provider_idle = environment_unsigned::<u64>(&values, "PA_PROVIDER_IDLE_TIMEOUT_MS")?;
        let provider_total = environment_unsigned::<u64>(&values, "PA_PROVIDER_TOTAL_TIMEOUT_MS")?;

        let model_pair_present = model_provider.is_some() || model_id.is_some();
        let legacy_provider_present = provider_profile.is_some()
            || provider_base_url.is_some()
            || provider_model.is_some()
            || provider_key_env.is_some()
            || provider_connect.is_some()
            || provider_idle.is_some()
            || provider_total.is_some();
        let catalog_explicit = !self.catalog.providers.is_empty() || self.catalog.default.is_some();

        if model_pair_present && legacy_provider_present {
            bail!("PA_MODEL_PROVIDER/PA_MODEL_ID cannot be combined with PA_PROVIDER_* overrides");
        }
        if model_pair_present {
            let (Some(provider_id), Some(model_id)) = (model_provider, model_id) else {
                bail!("PA_MODEL_PROVIDER and PA_MODEL_ID must be set together");
            };
            if provider_id.is_empty() || model_id.is_empty() {
                bail!("PA_MODEL_PROVIDER and PA_MODEL_ID must not be empty");
            }
            if self.provider.is_some() {
                // Mixing the legacy single-provider section with a catalog
                // selection is rejected explicitly instead of being ignored.
                bail!(
                    "PA_MODEL_PROVIDER/PA_MODEL_ID cannot be combined with a legacy [provider] section"
                );
            }
            if self.catalog.providers.is_empty() {
                bail!("PA_MODEL_PROVIDER/PA_MODEL_ID requires a [catalog] section");
            }
            self.catalog.default = Some(crate::journal::ModelSelection {
                provider_id: provider_id.to_owned(),
                model_id: model_id.to_owned(),
            });
        }

        if legacy_provider_present {
            if catalog_explicit {
                bail!("PA_PROVIDER_* overrides cannot be combined with a [catalog] section");
            }
            let provider = self
                .provider
                .get_or_insert_with(crate::providers::chat::ProviderConfig::default);
            if let Some(value) = provider_profile {
                provider.profile = match value {
                    "open_ai" => crate::providers::chat::Profile::OpenAi,
                    "deep_seek" => crate::providers::chat::Profile::DeepSeek,
                    "open_ai_responses" => crate::providers::chat::Profile::OpenAiResponses,
                    "anthropic_messages" => crate::providers::chat::Profile::AnthropicMessages,
                    _ => bail!(
                        "PA_PROVIDER_PROFILE must be one of: open_ai, deep_seek, open_ai_responses, anthropic_messages"
                    ),
                };
            }
            if let Some(value) = provider_base_url {
                provider.base_url = value.to_owned();
            }
            if let Some(value) = provider_model {
                provider.model = value.to_owned();
            }
            if let Some(value) = provider_key_env {
                if !is_environment_variable_name(value) {
                    bail!("PA_PROVIDER_API_KEY_ENV must be a valid environment variable name");
                }
                // This is a reference name only. The referenced value is not
                // read during loading or validation.
                provider.api_key_env = value.to_owned();
            }
            if let Some(value) = provider_connect {
                provider.connect_timeout_ms = value;
            }
            if let Some(value) = provider_idle {
                provider.idle_timeout_ms = value;
            }
            if let Some(value) = provider_total {
                provider.total_timeout_ms = value;
            }
        }

        // --- opaque ingress plugin configuration ---------------------------------
        if let Some(value) = environment_string(
            &values,
            "PA_INGRESS_CONFIG_JSON",
            MAX_ENV_INGRESS_CONFIG_JSON_BYTES,
        )? {
            // Parse only enough to prove it is a bounded JSON object. Token and
            // authentication meanings stay opaque and are never interpreted.
            let parsed: serde_json::Value = serde_json::from_str(value)
                .map_err(|_| anyhow!("PA_INGRESS_CONFIG_JSON must be valid JSON"))?;
            if !parsed.is_object() {
                bail!("PA_INGRESS_CONFIG_JSON must be a JSON object");
            }
            self.ingress.config = parsed;
        }

        // --- exports -------------------------------------------------------------
        if let Some(value) = environment_unsigned::<u64>(&values, "PA_EXPORTS_TTL_SECONDS")? {
            self.exports.ttl_seconds = value;
        }
        if let Some(value) = environment_unsigned::<usize>(&values, JOURNAL_CACHE_ENV)? {
            self.storage.journal_cache_max_bytes = value;
        }
        if let Some(value) = environment_unsigned::<u64>(&values, JOURNAL_MAP_ENV)? {
            self.storage.journal_map_max_bytes = value;
        }

        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IngressReservedEnvironment(&'static str);

impl IngressReservedEnvironment {
    pub fn field(self) -> &'static str {
        self.0
    }
}

impl fmt::Display for IngressReservedEnvironment {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "ingress.{} must not use reserved environment variable {}",
            self.field(),
            crate::wire::loopback::ENV,
        )
    }
}

impl std::error::Error for IngressReservedEnvironment {}

impl IngressConfig {
    /// The transport variable is exclusively controlled by the host, not a login token.
    pub fn validate_reserved_environment(&self) -> Result<(), IngressReservedEnvironment> {
        if self
            .env_allowlist
            .iter()
            .any(|name| is_ingress_transport_env(name))
        {
            return Err(IngressReservedEnvironment("env_allowlist"));
        }
        if self
            .config
            .get("token_env")
            .and_then(serde_json::Value::as_str)
            .is_some_and(is_ingress_transport_env)
        {
            return Err(IngressReservedEnvironment("config.token_env"));
        }
        Ok(())
    }

    pub(crate) fn validate(&self) -> Result<()> {
        self.validate_reserved_environment()?;
        if self.name.trim().is_empty() {
            bail!("ingress.name must not be empty");
        }
        if self.startup_timeout_ms == 0 {
            bail!("ingress.startup_timeout_ms must be greater than zero");
        }
        if self.shutdown_timeout_ms == 0 {
            bail!("ingress.shutdown_timeout_ms must be greater than zero");
        }
        if !self.config.is_object() {
            bail!("ingress.config must be a JSON object");
        }
        for (index, name) in self.env_allowlist.iter().enumerate() {
            if !is_environment_variable_name(name) {
                bail!(
                    "ingress.env_allowlist entry {} is not a valid environment variable name",
                    index
                );
            }
        }
        for (index, argument) in self.args.iter().enumerate() {
            if contains_nul(argument.as_bytes()) {
                bail!("ingress.args entry {} must not contain NUL", index);
            }
        }
        if let Some(command) = self.command.as_ref()
            && contains_nul(command.as_os_str().as_encoded_bytes())
        {
            bail!("ingress.command must not contain NUL");
        }
        if let Some(cwd) = self.cwd.as_ref()
            && contains_nul(cwd.as_os_str().as_encoded_bytes())
        {
            bail!("ingress.cwd must not contain NUL");
        }
        Ok(())
    }
}

#[cfg(not(windows))]
fn is_ingress_transport_env(name: &str) -> bool {
    name == crate::wire::loopback::ENV
}

#[cfg(windows)]
fn is_ingress_transport_env(name: &str) -> bool {
    if name.eq_ignore_ascii_case("PA_DESKTOP_BROWSER_TOKEN") {
        return true;
    }
    // Match the ordinal, case-insensitive environment-key comparison on Windows,
    // including non-ASCII names accepted by the opaque token_env field.
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CompareStringOrdinal(
            left: *const u16,
            left_len: i32,
            right: *const u16,
            right_len: i32,
            ignore_case: i32,
        ) -> i32;
    }
    let reserved = crate::wire::loopback::ENV
        .encode_utf16()
        .collect::<Vec<_>>();
    let name = name
        .encode_utf16()
        .take(reserved.len() + 1)
        .collect::<Vec<_>>();
    if name.len() != reserved.len() {
        return false;
    }
    // SAFETY: Both pointers are valid for the exact (bounded) lengths passed.
    unsafe {
        CompareStringOrdinal(
            name.as_ptr(),
            name.len() as i32,
            reserved.as_ptr(),
            reserved.len() as i32,
            1,
        ) == 2 // CSTR_EQUAL
    }
}

/// Reads every allowlisted variable exactly once. A non-UTF-8 value is a
/// configuration error, not a silent fallback; the error never repeats bytes.
fn read_environment<F>(mut lookup: F) -> Result<BTreeMap<&'static str, String>>
where
    F: FnMut(&str) -> Option<OsString>,
{
    let mut values = BTreeMap::new();
    for name in CONFIGURATION_ENV_NAMES {
        let Some(value) = lookup(name) else {
            continue;
        };
        let value = value
            .into_string()
            .map_err(|_| anyhow!("{name} must be valid UTF-8"))?;
        values.insert(*name, value);
    }
    Ok(values)
}

fn environment_string<'a>(
    values: &'a BTreeMap<&'static str, String>,
    name: &'static str,
    max_bytes: usize,
) -> Result<Option<&'a str>> {
    match values.get(name) {
        None => Ok(None),
        Some(value) if value.len() > max_bytes => {
            bail!("{name} must not exceed {max_bytes} bytes")
        }
        Some(value) => Ok(Some(value.as_str())),
    }
}

fn environment_unsigned<T: std::str::FromStr>(
    values: &BTreeMap<&'static str, String>,
    name: &'static str,
) -> Result<Option<T>> {
    match values.get(name) {
        None => Ok(None),
        Some(value) => value
            .parse::<T>()
            .map(Some)
            .map_err(|_| anyhow!("{name} must be an unsigned integer")),
    }
}

fn from_toml(text: &str) -> Result<Config> {
    match toml::from_str::<Config>(text) {
        Ok(config) => Ok(config),
        Err(error) => {
            // Never format the original toml error: its message can quote the
            // configuration values it failed on. Only the position is reported.
            match error.span() {
                Some(span) => Err(anyhow!(
                    "failed to parse configuration file: invalid TOML at line {}",
                    line_number(text, span.start)
                )),
                None => Err(anyhow!("failed to parse configuration file: invalid TOML")),
            }
        }
    }
}

fn line_number(text: &str, byte_offset: usize) -> usize {
    let capped = byte_offset.min(text.len());
    let newlines = text.as_bytes()[..capped]
        .iter()
        .filter(|byte| **byte == b'\n')
        .count();
    newlines + 1
}

fn current_directory() -> Result<PathBuf> {
    std::env::current_dir().context("failed to determine the current working directory")
}

/// Resolves the directory that relative configuration paths are anchored to.
fn configuration_base(path: &Path) -> Result<PathBuf> {
    let parent = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => return current_directory(),
    };
    if parent.is_absolute() {
        Ok(normalise(parent))
    } else {
        Ok(normalise(&current_directory()?.join(parent)))
    }
}

fn anchored(base: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        normalise(&base.join(path))
    }
}

/// Removes '.' components and folds '..' lexically. It never queries the
/// filesystem, so symlinked configuration directories keep their given form.
fn normalise(path: &Path) -> PathBuf {
    let mut normalised = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(_) | Component::RootDir => normalised.push(component.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                let removable = matches!(
                    normalised.components().next_back(),
                    Some(Component::Normal(_))
                );
                if removable {
                    normalised.pop();
                } else if !normalised.has_root() {
                    normalised.push("..");
                }
            }
            Component::Normal(part) => normalised.push(part),
        }
    }
    normalised
}

/// Rejects a directory whose public workspaces socket path cannot fit
/// `sockaddr_un.sun_path` on Linux. The returned error names the measured
/// length, the limit and the actionable fix without echoing the path itself.
#[cfg(target_os = "linux")]
fn validate_socket_path_budget(field: &str, directory: &Path, suffix: &str) -> Result<()> {
    let length = directory.as_os_str().len();
    let total = length.saturating_add(suffix.len());
    if total > LINUX_SOCKET_PATH_MAX_BYTES {
        let limit = LINUX_SOCKET_PATH_MAX_BYTES - suffix.len();
        bail!(
            "{field} is {length} bytes; on Linux the workspaces socket path ({field} plus {suffix}) is {total} bytes, above the AF_UNIX limit of {LINUX_SOCKET_PATH_MAX_BYTES} bytes. {field} must be at most {limit} bytes: use a shorter data directory (for example move it to a shorter absolute path or set a shorter [workspaces].data_dir)."
        );
    }
    Ok(())
}

fn validate_directory(field: &str, path: &Path) -> Result<()> {
    if path.as_os_str().is_empty() {
        bail!("{} must not be empty", field);
    }
    if contains_nul(path.as_os_str().as_encoded_bytes()) {
        bail!("{} must not contain NUL", field);
    }
    Ok(())
}

fn contains_nul(bytes: &[u8]) -> bool {
    bytes.contains(&0)
}

fn is_supported_log_level(level: &str) -> bool {
    matches!(level, "trace" | "debug" | "info" | "warn" | "error" | "off")
}

/// Equivalent to the regular expression [A-Za-z_][A-Za-z0-9_]* with a full
/// match: the first byte must be a letter or underscore, the rest letters,
/// digits or underscores.
fn is_environment_variable_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    match bytes.next() {
        Some(first) if first.is_ascii_alphabetic() || first == b'_' => {}
        _ => return false,
    }
    bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

#[cfg(test)]
#[path = "../tests/unit/common/config.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/unit/common/config_catalog_config.rs"]
mod catalog_config_tests;
