//! Local manifest-driven plugin registry and per-plugin schema-validated config.
//!
//! Layout under `<data_dir>/plugins/`:
//! - `registry.json` (`0600`, atomic): installed manifest metadata, digests, and enabled flags.
//! - `<id>/config.json` (`0600`, atomic): per-plugin user configuration (secrets redacted on read).
//!
//! Phase-1 scope: CRUD, inspection, enable/disable, update, and schema-backed config.
//! Lifecycle changes take effect on Core restart/reload (`restart_required: true`).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use chrono::Utc;
use pa_plugin_protocol::{self as wire, RpcError};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::settings_file;

#[path = "../plugins/browser/src/executable.rs"]
mod browser_executable;

pub const PLUGINS_DIR: &str = "plugins";
pub const REGISTRY_FILE: &str = "registry.json";
pub const CONFIG_FILE: &str = "config.json";
pub const MANIFEST_FILE: &str = "plugin.json";
pub const REGISTRY_VERSION: u32 = 1;
pub const CONFIG_VERSION: u32 = 1;
pub const BUILTIN_WEBUI_ID: &str = "webui";
pub const PRESET_SSH_ID: &str = "ssh";
pub const PRESET_CODING_PLANS_ID: &str = "coding-plans";
pub const PRESET_OPENAI_OAUTH_ID: &str = "openai-oauth";
pub const PRESET_DEEPSEEK_ID: &str = "deepseek";
pub const PRESET_BROWSER_ID: &str = "browser";

pub(crate) fn manifest_change(method: &str) -> Option<&'static str> {
    [
        "plugin.install",
        "plugin.uninstall",
        "plugin.update",
        "plugin.enable",
        "plugin.disable",
    ]
    .into_iter()
    .find(|name| *name == method)
}

/// Bundled first-party presets `(dir_name, warn_if_missing)`.
/// `ssh` warns if missing from a release layout; `deepseek` is seeded
/// automatically whenever bundled alongside Core without warning on minimal fixtures.
const PRESET_PLUGIN_SPECS: &[(&str, bool)] = &[
    (PRESET_SSH_ID, true),
    (PRESET_DEEPSEEK_ID, false),
    (PRESET_OPENAI_OAUTH_ID, false),
    (PRESET_CODING_PLANS_ID, false),
    (PRESET_BROWSER_ID, false),
];

pub const MAX_PLUGINS: usize = 64;
pub const MAX_MANIFEST_BYTES: usize = 256 * 1024;
pub const MAX_REGISTRY_BYTES: usize = 2 * 1024 * 1024;
pub const MAX_CONFIG_BYTES: usize = 256 * 1024;
const MAX_SCHEMA_PROPERTIES: usize = 64;
const MAX_ARRAY_ITEMS: usize = 256;
const MAX_ARRAY_ITEM_BYTES: usize = 4096;
const MAX_ARGS: usize = 128;
const MAX_ARG_BYTES: usize = 4096;
const MAX_ENV_ALLOWLIST: usize = 64;
const MAX_CAPABILITIES: usize = 64;
// Core hosts ingress (UI/bridge), provider, pure model tool, and workspace backend plugins.
// Document/image UI rendering is exclusively the responsibility of ingress clients (e.g. WebUI).
const VALID_KINDS: &[&str] = &["ingress", "provider", "tool", "workspace"];
const VALID_PROVIDER_PROTOCOLS: &[&str] = &[
    "deep_seek",
    "open_ai",
    "open_ai_responses",
    "anthropic_messages",
    "custom",
];
const MAX_PLUGIN_TOOLS: usize = 32;
const MAX_PLUGIN_MEDIA_TYPES: usize = 64;
const MAX_PLUGIN_PROVIDERS: usize = 8;
const MAX_TOOL_SCHEMA_BYTES: usize = 16 * 1024;
const MIN_TOOL_TIMEOUT_MS: u64 = 100;
const MAX_TOOL_TIMEOUT_MS: u64 = 120_000;
const fn default_tool_timeout_ms() -> u64 {
    30_000
}
const MAX_RESTART_ATTEMPTS_LIMIT: u32 = 20;
const MIN_SHUTDOWN_TIMEOUT_MS: u64 = 100;
const MAX_SHUTDOWN_TIMEOUT_MS: u64 = 30_000;
const MAX_STARTUP_GRACE_MS: u64 = 30_000;

const fn default_true() -> bool {
    true
}
const fn default_max_restart_attempts() -> u32 {
    3
}
const fn default_shutdown_timeout_ms() -> u64 {
    3_000
}
const fn default_startup_grace_ms() -> u64 {
    250
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PluginLifecycle {
    #[default]
    Daemon,
    Oneshot,
}

impl PluginLifecycle {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Daemon => "daemon",
            Self::Oneshot => "oneshot",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RestartPolicy {
    #[default]
    OnFailure,
    Never,
    Always,
}

impl RestartPolicy {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::OnFailure => "on_failure",
            Self::Never => "never",
            Self::Always => "always",
        }
    }
}

/// Live process state overlay produced by `PluginSupervisor` for one installed plugin.
#[derive(Clone, Debug, Default, Serialize)]
pub struct ManagedStatus {
    pub runtime_state: String,
    pub pid: Option<u32>,
    pub generation: u64,
    pub restart_attempt: u32,
    pub started_at: Option<String>,
    pub stopped_at: Option<String>,
    pub last_exit_code: Option<i32>,
    pub last_error: Option<String>,
    pub applied_digest: Option<String>,
    pub applied_config_revision: Option<u64>,
    pub ready_signaled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace_protocol: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub workspace_capabilities: Vec<String>,
}

/// Authoritative launch specification read by `PluginSupervisor`.
/// `config_values` carries unredacted values for private stdin bootstrap only and
/// is redacted in `Debug`.
#[derive(Clone)]
pub struct LaunchSpec {
    pub id: String,
    pub manifest: PluginManifest,
    pub manifest_digest: String,
    pub source_dir: PathBuf,
    pub data_dir: PathBuf,
    pub enabled: bool,
    pub config_revision: u64,
    pub config_values: Map<String, Value>,
}

impl fmt::Debug for LaunchSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LaunchSpec")
            .field("id", &self.id)
            .field("version", &self.manifest.version)
            .field("lifecycle", &self.manifest.lifecycle)
            .field("enabled", &self.enabled)
            .field("config_revision", &self.config_revision)
            .field("config_values", &"[REDACTED]")
            .finish()
    }
}
const REGISTRY_TEMP_PREFIX: &str = ".registry.pending-";
const CONFIG_TEMP_PREFIX: &str = ".config.pending-";

pub const CAPABILITIES: &[&str] = &[
    "plugin.list",
    "plugin.get",
    "plugin.inspect",
    "plugin.install",
    "plugin.uninstall",
    "plugin.enable",
    "plugin.disable",
    "plugin.update",
    "plugin.config.get",
    "plugin.config.set",
    "capabilities.manifest",
];

pub const SUPERVISOR_CAPABILITIES: &[&str] = &[
    "plugin.start",
    "plugin.stop",
    "plugin.reload",
    "plugin.logs",
];

pub const WORKBENCH_CAPABILITIES: &[&str] = &[
    "workbench.plugin.list",
    "workbench.plugin.get",
    "workbench.plugin.inspect",
    "workbench.plugin.install",
    "workbench.plugin.uninstall",
    "workbench.plugin.enable",
    "workbench.plugin.disable",
    "workbench.plugin.update",
    "workbench.plugin.config.get",
    "workbench.plugin.config.set",
    "workbench.plugin.check",
    "workbench.plugin.start",
    "workbench.plugin.stop",
    "workbench.plugin.reload",
    "workbench.plugin.logs",
    "workbench.capabilities.manifest",
];

/// Host-supplied read-only runtime state for the built-in protected ingress plugin.
#[derive(Clone, Debug, Default)]
pub struct RuntimeSnapshot {
    pub ingress_name: Option<String>,
    pub ingress_command: Option<String>,
    pub ingress_args_count: usize,
    pub ingress_cwd: Option<String>,
    pub ingress_env_allowlist: Vec<String>,
    pub ingress_state: Option<String>,
    pub restart_attempt: u32,
    pub restart_supported: bool,
    pub bundled_dir: Option<PathBuf>,
    pub supervised: bool,
    pub managed: HashMap<String, ManagedStatus>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct PluginManifest {
    pub id: String,
    pub name: String,
    pub version: String,
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platform: Option<Vec<String>>,
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env_allowlist: Vec<String>,
    #[serde(default)]
    pub capabilities: Vec<String>,
    #[serde(default)]
    pub lifecycle: PluginLifecycle,
    #[serde(default = "default_true")]
    pub autostart: bool,
    #[serde(default)]
    pub restart_policy: RestartPolicy,
    #[serde(default = "default_max_restart_attempts")]
    pub max_restart_attempts: u32,
    #[serde(default = "default_shutdown_timeout_ms")]
    pub shutdown_timeout_ms: u64,
    #[serde(default = "default_startup_grace_ms")]
    pub startup_grace_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_schema: Option<Value>,
    #[serde(default)]
    pub provides: PluginProvides,
}

/// Display-agnostic media classification derived purely from file extension.
/// Core never renders files or chooses UI viewers; it only annotates kind and MIME.
#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
pub struct MediaClassification {
    pub extension: &'static str,
    pub kind: &'static str,
    pub mime: &'static str,
    pub display_aware: bool,
}

pub fn classify_media_by_extension(path: &str) -> MediaClassification {
    let ext = Path::new(path)
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase());
    let (extension, kind, mime) = match ext.as_deref() {
        Some("png") => ("png", "image", "image/png"),
        Some("jpg" | "jpeg" | "jfif") => ("jpeg", "image", "image/jpeg"),
        Some("webp") => ("webp", "image", "image/webp"),
        Some("gif") => ("gif", "image", "image/gif"),
        Some("svg") => ("svg", "image", "image/svg+xml"),
        Some("bmp") => ("bmp", "image", "image/bmp"),
        Some("ico") => ("ico", "image", "image/x-icon"),
        Some("avif") => ("avif", "image", "image/avif"),
        Some("pdf") => ("pdf", "document", "application/pdf"),
        Some("docx") => (
            "docx",
            "document",
            "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        ),
        Some("xlsx") => (
            "xlsx",
            "document",
            "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        ),
        Some("xls") => ("xls", "document", "application/vnd.ms-excel"),
        Some("ods") => (
            "ods",
            "document",
            "application/vnd.oasis.opendocument.spreadsheet",
        ),
        Some("pptx") => (
            "pptx",
            "document",
            "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        ),
        Some("md" | "markdown") => ("md", "text", "text/markdown; charset=utf-8"),
        Some("json") => ("json", "text", "application/json; charset=utf-8"),
        Some("toml") => ("toml", "text", "application/toml; charset=utf-8"),
        Some("yaml" | "yml") => ("yaml", "text", "application/yaml; charset=utf-8"),
        Some("csv") => ("csv", "text", "text/csv; charset=utf-8"),
        Some("txt" | "log") => ("txt", "text", "text/plain; charset=utf-8"),
        Some(
            "rs" | "py" | "pyi" | "js" | "mjs" | "cjs" | "ts" | "mts" | "cts" | "tsx" | "jsx" | "c"
            | "h" | "cc" | "cpp" | "cxx" | "hpp" | "hh" | "go" | "java" | "kt" | "kts" | "cs"
            | "swift" | "zig" | "glsl" | "vert" | "frag" | "comp" | "geom" | "wgsl" | "hlsl" | "sh"
            | "bash" | "zsh" | "fish" | "ps1" | "bat" | "cmd" | "css" | "scss" | "less" | "html"
            | "htm" | "xml" | "sql" | "lua" | "rb" | "ini" | "cfg" | "conf" | "diff" | "patch"
            | "cmake" | "mk" | "jsonc" | "jsonl" | "lock",
        ) => ("code", "text", "text/plain; charset=utf-8"),
        _ => ("", "binary", "application/octet-stream"),
    };
    MediaClassification {
        extension,
        kind,
        mime,
        display_aware: false,
    }
}

fn default_tool_parameters() -> Value {
    json!({"type": "object", "properties": {}})
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct PluginToolDeclaration {
    pub name: String,
    pub description: String,
    #[serde(default = "default_tool_parameters")]
    pub parameters: Value,
    #[serde(default)]
    pub read_only: bool,
    #[serde(default = "default_tool_timeout_ms")]
    pub timeout_ms: u64,
    /// When true, the tool documents a Core built-in backed by this worker and is
    /// not re-registered as a duplicate `plugin_<id>__<name>` wire tool.
    #[serde(default)]
    pub builtin_backed: bool,
}

/// Model listing may use a different API on the same host as inference.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "protocol")]
pub enum PlanDiscovery {
    #[serde(rename = "anthropic_messages")]
    AnthropicMessages,
    #[serde(rename = "open_ai")]
    OpenAi {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        path: Option<String>,
    },
    #[serde(rename = "opencode_go")]
    OpenCodeGo { path: String },
}

/// Preset model values. Nonempty effort lists constrain the exact endpoint and model.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct SubscriptionPlan {
    pub id: String,
    pub name: String,
    pub base_url: String,
    pub model: String,
    pub context_window: u32,
    pub vision: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_discovery: Option<PlanDiscovery>,
    /// Additional wire models sharing only the preset's thinking levels.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub shared_thinking_models: Vec<String>,
    pub thinking_levels: Vec<String>,
}

/// Populated only from an installed manifest. Catalog entries cannot supply a command.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct ProviderProgram {
    pub auth_dir: Option<PathBuf>,
    pub id: String,
    pub directory: PathBuf,
    pub command: String,
    pub args: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct PluginProviderDeclaration {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub plans: Vec<SubscriptionPlan>,
    #[serde(skip)]
    pub(crate) program: Option<ProviderProgram>,
    pub id: String,
    pub protocol: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_base_url: Option<String>,
    /// Legacy manifests inherit the adapter vocabulary. An explicit empty
    /// list disables thinking levels for this plugin route.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_levels: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_image_input: Option<bool>,
    #[serde(default)]
    pub supports_web_search: bool,
    #[serde(default)]
    pub supports_web_extract: bool,
}

fn default_workspace_protocol_version() -> u16 {
    wire::workspace::WORKSPACE_PROTOCOL_MAJOR
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PluginWorkspaceDeclaration {
    pub id: String,
    #[serde(default)]
    pub capabilities: Vec<String>,
    #[serde(default = "default_workspace_protocol_version")]
    pub protocol_version: u16,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct PluginProvides {
    #[serde(default)]
    pub tools: Vec<PluginToolDeclaration>,
    #[serde(default)]
    pub media_types: Vec<String>,
    #[serde(default)]
    pub providers: Vec<PluginProviderDeclaration>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<PluginWorkspaceDeclaration>,
    /// Only `kind == "ingress"` plugins may render UI; non-UI plugins stay display-agnostic.
    #[serde(default)]
    pub display_aware: bool,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct ResolvedWorkspacePlugin {
    pub plugin_id: String,
    pub backend_id: String,
    pub version: String,
    pub protocol_version: u16,
    pub capabilities: Vec<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct ResolvedAdaptorTool {
    pub plugin_id: String,
    pub tool_name: String,
    pub wire_name: String,
    pub description: String,
    pub parameters: Value,
    pub read_only: bool,
    pub timeout_ms: u64,
}

pub fn adaptor_wire_tool_name(plugin_id: &str, tool_name: &str) -> String {
    let clean_id: String = plugin_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    format!("plugin_{clean_id}__{tool_name}")
}

fn valid_tool_decl_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    (1..=64).contains(&bytes.len())
        && bytes[0].is_ascii_lowercase()
        && bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'_')
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct RegistryDocument {
    version: u32,
    revision: u64,
    #[serde(default)]
    plugins: Vec<InstalledPlugin>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    seeded_presets: Vec<String>,
}

impl Default for RegistryDocument {
    fn default() -> Self {
        Self {
            version: REGISTRY_VERSION,
            revision: 0,
            plugins: Vec::new(),
            seeded_presets: Vec::new(),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum InstalledOrigin {
    #[default]
    Local,
    /// First-party bundled plugin seeded from the packaged `plugins/` directory.
    Preset,
}

impl InstalledOrigin {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::Preset => "preset",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct InstalledPlugin {
    manifest: PluginManifest,
    manifest_digest: String,
    source_path: String,
    enabled: bool,
    installed_at: String,
    updated_at: String,
    #[serde(default)]
    config_revision: u64,
    #[serde(default)]
    origin: InstalledOrigin,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct ConfigDocument {
    version: u32,
    revision: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    updated_at: Option<String>,
    #[serde(default)]
    values: Map<String, Value>,
}

impl Default for ConfigDocument {
    fn default() -> Self {
        Self {
            version: CONFIG_VERSION,
            revision: 0,
            updated_at: None,
            values: Map::new(),
        }
    }
}

#[derive(Debug)]
struct LoadedManifest {
    manifest: PluginManifest,
    digest: String,
    source_dir: PathBuf,
    warnings: Vec<String>,
}

pub struct PluginRegistry {
    root: PathBuf,
    lock: Mutex<HashSet<String>>,
}

impl PluginRegistry {
    pub fn new(data_dir: PathBuf) -> Self {
        Self {
            root: data_dir.join(PLUGINS_DIR),
            lock: Mutex::new(HashSet::new()),
        }
    }

    pub fn clear_restart_required(&self, id: &str) {
        if let Ok(mut dirty) = self.lock.lock() {
            dirty.remove(id);
        }
    }

    pub fn clear_all_restart_required(&self) {
        if let Ok(mut dirty) = self.lock.lock() {
            dirty.clear();
        }
    }

    /// Reads the current launch spec (including unredacted private config) for one plugin.
    pub fn launch_spec(&self, id: &str) -> Result<Option<LaunchSpec>, RpcError> {
        validate_plugin_id(id)?;
        let _guard = self
            .lock
            .lock()
            .map_err(|_| storage_error("registry_lock_poisoned"))?;
        let doc = self.read_registry_rpc()?;
        let Some(record) = doc.plugins.iter().find(|item| item.manifest.id == id) else {
            return Ok(None);
        };
        let config = self.read_config_rpc(id)?;
        Ok(Some(self.build_launch_spec(record, config)))
    }

    /// Reads launch specs for all installed non-builtin plugins.
    pub fn all_launch_specs(&self) -> Result<Vec<LaunchSpec>, RpcError> {
        let _guard = self
            .lock
            .lock()
            .map_err(|_| storage_error("registry_lock_poisoned"))?;
        let doc = self.read_registry_rpc()?;
        let mut specs = Vec::with_capacity(doc.plugins.len());
        for record in &doc.plugins {
            let config = self.read_config_rpc(&record.manifest.id)?;
            specs.push(self.build_launch_spec(record, config));
        }
        Ok(specs)
    }

    /// Renders a single installed plugin view overlaid with live supervisor state.
    pub fn plugin_view(
        &self,
        id: &str,
        snapshot: &RuntimeSnapshot,
    ) -> Result<Option<Value>, RpcError> {
        validate_plugin_id(id)?;
        if id == BUILTIN_WEBUI_ID {
            return Ok(Some(builtin_webui_view(snapshot)));
        }
        let dirty = self
            .lock
            .lock()
            .map_err(|_| storage_error("registry_lock_poisoned"))?;
        let doc = self.read_registry_rpc()?;
        Ok(doc
            .plugins
            .iter()
            .find(|item| item.manifest.id == id)
            .map(|record| self.settings_view(record, dirty.contains(id), snapshot)))
    }

    fn settings_view(
        &self,
        record: &InstalledPlugin,
        dirty: bool,
        snapshot: &RuntimeSnapshot,
    ) -> Value {
        let id = &record.manifest.id;
        let mut view = installed_view_with_status(
            record,
            dirty,
            snapshot.supervised,
            snapshot.managed.get(id),
        );
        if enabled_browser(record) && view["source_missing"] == false {
            let mut status = browser_executable::dependency();
            if cfg!(windows)
                && record.config_revision > 0
                && let Ok(config) = self.read_config_rpc(id)
            {
                status["headless"] =
                    json!(config.values.get("headless") != Some(&Value::Bool(false)));
            }
            view["browser_dependency"] = status;
        }
        view
    }

    fn build_launch_spec(&self, record: &InstalledPlugin, config: ConfigDocument) -> LaunchSpec {
        LaunchSpec {
            id: record.manifest.id.clone(),
            manifest: record.manifest.clone(),
            manifest_digest: record.manifest_digest.clone(),
            source_dir: PathBuf::from(&record.source_path),
            data_dir: self.plugin_dir(&record.manifest.id),
            enabled: record.enabled,
            config_revision: config.revision,
            config_values: config.values,
        }
    }

    pub fn dispatch_rpc(
        &self,
        method: &str,
        params: Value,
        snapshot: &RuntimeSnapshot,
    ) -> Result<Value, RpcError> {
        match method {
            "plugin.list" => {
                parse_params::<EmptyParams>(params)?;
                self.list(snapshot)
            }
            "plugin.get" => {
                let args: IdParams = parse_params(params)?;
                self.get(&args.id, snapshot)
            }
            "plugin.inspect" => {
                let args: InspectParams = parse_params(params)?;
                self.inspect(&args.path)
            }
            "plugin.install" => {
                let args: InstallParams = parse_params(params)?;
                self.install(
                    &args.path,
                    args.enabled.unwrap_or(true),
                    args.expected_revision,
                )
            }
            "plugin.uninstall" => {
                let args: UninstallParams = parse_params(params)?;
                if !args.confirm {
                    return Err(RpcError::invalid_params("confirm must be true"));
                }
                self.uninstall(&args.id, args.expected_revision)
            }
            "plugin.enable" => {
                let args: ToggleParams = parse_params(params)?;
                self.set_enabled(&args.id, true, args.expected_revision)
            }
            "plugin.disable" => {
                let args: ToggleParams = parse_params(params)?;
                self.set_enabled(&args.id, false, args.expected_revision)
            }
            "plugin.update" => {
                let args: UpdateParams = parse_params(params)?;
                self.update(&args.id, args.path.as_deref(), args.expected_revision)
            }
            "plugin.config.get" => {
                let args: IdParams = parse_params(params)?;
                self.config_get(&args.id)
            }
            "plugin.config.set" => {
                let args: ConfigSetParams = parse_params(params)?;
                self.config_set(
                    &args.id,
                    args.values,
                    args.clear_secrets,
                    args.expected_revision,
                )
            }
            "capabilities.manifest" => self.capabilities_manifest(snapshot),
            _ => Err(RpcError::new(
                -32601,
                format!("unknown plugin method: {method}"),
            )),
        }
    }

    /// Human control frames are reserved for the bundled browser.
    pub(crate) fn browser_enabled(&self) -> bool {
        let Ok(_guard) = self.lock.lock() else {
            return false;
        };
        self.read_registry_strict()
            .is_ok_and(|doc| doc.plugins.iter().any(enabled_browser))
    }

    /// Returns all active (enabled, non-builtin-backed) adaptor tools exposed by
    /// installed `kind == "tool"` plugins. Collision-free wire names are assigned
    /// as `plugin_<sanitized_id>__<tool>`.
    pub fn enabled_adaptor_tools(&self) -> Vec<ResolvedAdaptorTool> {
        let Ok(_guard) = self.lock.lock() else {
            return Vec::new();
        };
        let Ok(doc) = self.read_registry_strict() else {
            return Vec::new();
        };
        let mut out = Vec::new();
        let mut seen_wire = HashSet::new();
        for record in &doc.plugins {
            if !record.enabled || record.manifest.kind != "tool" {
                continue;
            }
            if !Path::new(&record.source_path).join(MANIFEST_FILE).is_file() {
                continue;
            }
            for tool in &record.manifest.provides.tools {
                if tool.builtin_backed {
                    continue;
                }
                let wire_name = adaptor_wire_tool_name(&record.manifest.id, &tool.name);
                if seen_wire.insert(wire_name.clone()) {
                    out.push(ResolvedAdaptorTool {
                        plugin_id: record.manifest.id.clone(),
                        tool_name: tool.name.clone(),
                        wire_name,
                        description: tool.description.clone(),
                        parameters: tool.parameters.clone(),
                        read_only: tool.read_only,
                        timeout_ms: tool.timeout_ms,
                    });
                }
            }
        }
        out
    }

    /// Best-effort first-startup registration of bundled preset plugins (e.g. `plugins/ssh`).
    ///
    /// Never returns a fatal startup error: a missing or broken preset yields warnings only
    /// and must never prevent Core or local workspaces from starting. Once seeded, a preset
    /// behaves as an ordinary plugin and is not re-added if the user disables or uninstalls it.
    pub fn ensure_preset_plugins(&self, bundled_dir: Option<&Path>) -> Vec<String> {
        let mut warnings = Vec::new();
        let Some(bundled_dir) = bundled_dir else {
            return warnings;
        };
        let Ok(_dirty) = self.lock.lock() else {
            warnings.push("preset_registry_lock_poisoned".to_string());
            return warnings;
        };
        let mut doc = match self.read_registry_strict() {
            Ok(doc) => doc,
            Err(code) => {
                warnings.push(format!("preset_registry_skipped:{code}"));
                return warnings;
            }
        };
        let mut changed = false;
        for &(preset_dir_name, warn_if_missing) in PRESET_PLUGIN_SPECS {
            if doc.seeded_presets.iter().any(|id| id == preset_dir_name) {
                // Respect user uninstall (no record in `doc.plugins`), but if
                // the preset is still installed and its persisted `source_path`
                // went stale (e.g. AppImage ephemeral `/tmp/.mount_*` or
                // upgraded `desktop-runtime/<ver>`), relocate it to the current
                // bundled preset directory while keeping `enabled` and config.
                if let Some(existing_idx) = doc
                    .plugins
                    .iter()
                    .position(|record| record.manifest.id == *preset_dir_name)
                {
                    let dir = bundled_dir.join(preset_dir_name);
                    let existing_path = doc.plugins[existing_idx].source_path.clone();
                    if doc.plugins[existing_idx].origin != InstalledOrigin::Preset
                        && is_preset_source_path(&existing_path, &dir)
                    {
                        doc.plugins[existing_idx].origin = InstalledOrigin::Preset;
                        changed = true;
                    }
                    // Only preset-origin plugins follow bundled upgrades and
                    // relocations; operator-installed Local copies are never
                    // overwritten even if their directory is temporarily absent.
                    if doc.plugins[existing_idx].origin == InstalledOrigin::Preset
                        && dir.join(MANIFEST_FILE).is_file()
                        && let Some(path_str) = dir.to_str()
                    {
                        match load_manifest_from_path(path_str) {
                            Ok(loaded)
                                if loaded.manifest.id == *preset_dir_name
                                    && check_workspace_backend_conflict(
                                        &doc,
                                        Some(&doc.plugins[existing_idx].manifest.id),
                                        &loaded.manifest,
                                        doc.plugins[existing_idx].enabled,
                                    )
                                    .is_ok() =>
                            {
                                let loaded_path = loaded.source_dir.to_string_lossy().into_owned();
                                let rec = &mut doc.plugins[existing_idx];
                                if rec.manifest != loaded.manifest
                                    || rec.manifest_digest != loaded.digest
                                    || rec.source_path != loaded_path
                                    || rec.origin != InstalledOrigin::Preset
                                {
                                    rec.manifest = loaded.manifest;
                                    rec.manifest_digest = loaded.digest;
                                    rec.source_path = loaded_path;
                                    rec.origin = InstalledOrigin::Preset;
                                    rec.updated_at = now_rfc3339();
                                    changed = true;
                                }
                            }
                            Ok(_) => {
                                warnings.push(format!("preset_refresh_skipped:{preset_dir_name}"));
                            }
                            Err(err) => {
                                warnings.push(format!(
                                    "preset_refresh_invalid:{preset_dir_name}:{}",
                                    err.message
                                ));
                            }
                        }
                    }
                }
                continue;
            }
            if doc
                .plugins
                .iter()
                .any(|record| record.manifest.id == *preset_dir_name)
            {
                doc.seeded_presets.push((*preset_dir_name).to_string());
                changed = true;
                continue;
            }
            let dir = bundled_dir.join(preset_dir_name);
            if !dir.join(MANIFEST_FILE).is_file() {
                if warn_if_missing {
                    warnings.push(format!("preset_missing:{preset_dir_name}"));
                }
                continue;
            }
            let Some(path_str) = dir.to_str() else {
                warnings.push(format!("preset_invalid_path:{preset_dir_name}"));
                continue;
            };
            let loaded = match load_manifest_from_path(path_str) {
                Ok(loaded) => loaded,
                Err(err) => {
                    warnings.push(format!("preset_invalid:{preset_dir_name}:{}", err.message));
                    continue;
                }
            };
            if loaded.manifest.id != *preset_dir_name
                || doc.plugins.len() >= MAX_PLUGINS
                || check_workspace_backend_conflict(&doc, None, &loaded.manifest, true).is_err()
            {
                warnings.push(format!("preset_skipped:{preset_dir_name}"));
                continue;
            }
            let now = now_rfc3339();
            doc.plugins.push(InstalledPlugin {
                manifest: loaded.manifest,
                manifest_digest: loaded.digest,
                source_path: loaded.source_dir.to_string_lossy().into_owned(),
                enabled: preset_dir_name != PRESET_BROWSER_ID,
                installed_at: now.clone(),
                updated_at: now,
                config_revision: 0,
                origin: InstalledOrigin::Preset,
            });
            doc.seeded_presets.push((*preset_dir_name).to_string());
            changed = true;
        }
        if changed {
            doc.plugins
                .sort_by(|a, b| a.manifest.id.cmp(&b.manifest.id));
            doc.seeded_presets.sort();
            doc.seeded_presets.dedup();
            doc.revision = doc.revision.saturating_add(1);
            if let Err(err) = self.write_registry(&doc) {
                warnings.push(format!("preset_persist_failed:{}", err.message));
            }
        }
        warnings
    }

    pub fn enabled_workspace_plugins(&self) -> Vec<ResolvedWorkspacePlugin> {
        let Ok(_guard) = self.lock.lock() else {
            return Vec::new();
        };
        let Ok(doc) = self.read_registry_strict() else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for record in &doc.plugins {
            if !record.enabled || record.manifest.kind != "workspace" {
                continue;
            }
            if let Some(ws) = &record.manifest.provides.workspace {
                out.push(ResolvedWorkspacePlugin {
                    plugin_id: record.manifest.id.clone(),
                    backend_id: ws.id.clone(),
                    version: record.manifest.version.clone(),
                    protocol_version: ws.protocol_version,
                    capabilities: ws.capabilities.clone(),
                });
            }
        }
        out
    }

    pub fn workspace_plugin_for_backend(
        &self,
        backend_id: &str,
    ) -> Option<ResolvedWorkspacePlugin> {
        self.enabled_workspace_plugins()
            .into_iter()
            .find(|item| item.backend_id == backend_id)
    }

    /// Read route declarations and enablement from the same registry snapshot.
    pub fn enabled_provider_plugins(&self) -> Vec<PluginProviderDeclaration> {
        let Ok(_guard) = self.lock.lock() else {
            return Vec::new();
        };
        let Ok(doc) = self.read_registry_strict() else {
            return Vec::new();
        };
        let mut out: Vec<PluginProviderDeclaration> = Vec::new();
        for record in doc.plugins {
            if !record.enabled || record.manifest.kind != "provider" {
                continue;
            }
            for mut provider in record.manifest.provides.providers.iter().cloned() {
                if !model_route(&record.manifest, &provider) {
                    continue;
                }
                if provider.id == PRESET_CODING_PLANS_ID && record.origin != InstalledOrigin::Preset
                {
                    continue;
                }
                if provider.id != PRESET_DEEPSEEK_ID {
                    let auth_dir = if provider.id == PRESET_OPENAI_OAUTH_ID {
                        // Account storage belongs to the bundled provider, never a
                        // user-installed manifest claiming the same route.
                        if record.origin != InstalledOrigin::Preset
                            || !record
                                .manifest
                                .capabilities
                                .iter()
                                .any(|c| c == "provider.auth")
                        {
                            continue;
                        }
                        Some(self.plugin_dir(&provider.id).join("accounts"))
                    } else {
                        None
                    };
                    provider.program = Some(ProviderProgram {
                        auth_dir,
                        id: provider.id.clone(),
                        directory: PathBuf::from(&record.source_path),
                        command: record.manifest.command.clone(),
                        args: record.manifest.args.clone(),
                    });
                }
                if !out.iter().any(|existing| existing.id == provider.id) {
                    out.push(provider);
                }
            }
        }
        out
    }

    pub fn enabled_provider_plugin_ids(&self) -> Vec<String> {
        self.enabled_provider_plugins()
            .into_iter()
            .map(|provider| provider.id)
            .collect()
    }

    pub fn capabilities_manifest(&self, snapshot: &RuntimeSnapshot) -> Result<Value, RpcError> {
        let dirty = self
            .lock
            .lock()
            .map_err(|_| storage_error("registry_lock_poisoned"))?;
        let doc = self.read_registry_strict().unwrap_or_default();
        let mut plugins = Vec::with_capacity(doc.plugins.len() + 1);
        plugins.push(json!({
            "id": BUILTIN_WEBUI_ID,
            "title": "WebUI 接入插件",
            "kind": "ingress",
            "origin": "builtin",
            "enabled": true,
            "lifecycle": "daemon",
            "runtime_state": snapshot.ingress_state.as_deref().unwrap_or("running"),
            "provides": {
                "display_aware": true,
                "tools": [],
                "media_types": [],
                "providers": [],
                "workspace": null,
            },
        }));
        let mut active_adaptor_tools = Vec::new();
        let mut active_workspace_backends = Vec::new();
        for record in &doc.plugins {
            let view = installed_view_with_status(
                record,
                dirty.contains(&record.manifest.id),
                snapshot.supervised,
                snapshot.managed.get(&record.manifest.id),
            );
            let tools_json: Vec<Value> = record
                .manifest
                .provides
                .tools
                .iter()
                .map(|tool| {
                    let wire_name = adaptor_wire_tool_name(&record.manifest.id, &tool.name);
                    if record.enabled && record.manifest.kind == "tool" && !tool.builtin_backed {
                        active_adaptor_tools.push(json!({
                            "plugin_id": record.manifest.id,
                            "tool_name": tool.name,
                            "wire_name": wire_name,
                            "description": tool.description,
                            "parameters": tool.parameters,
                            "read_only": tool.read_only,
                            "timeout_ms": tool.timeout_ms,
                        }));
                    }
                    json!({
                        "name": tool.name,
                        "wire_name": wire_name,
                        "description": tool.description,
                        "read_only": tool.read_only,
                        "timeout_ms": tool.timeout_ms,
                        "builtin_backed": tool.builtin_backed,
                    })
                })
                .collect();
            plugins.push(json!({
                "id": record.manifest.id,
                "title": view["title"],
                "kind": record.manifest.kind,
                "origin": record.origin.as_str(),
                "enabled": record.enabled,
                "lifecycle": record.manifest.lifecycle.as_str(),
                "runtime_state": view["runtime_state"],
                "provides": {
                    "display_aware": record.manifest.provides.display_aware,
                    "tools": tools_json,
                    "media_types": record.manifest.provides.media_types,
                    "providers": record.manifest.provides.providers,
                    "workspace": record.manifest.provides.workspace,
                },
            }));
            if record.enabled
                && record.manifest.kind == "workspace"
                && let Some(ws) = &record.manifest.provides.workspace
            {
                active_workspace_backends.push(json!({
                    "plugin_id": record.manifest.id,
                    "backend_id": ws.id,
                    "protocol_version": ws.protocol_version,
                    "capabilities": ws.capabilities,
                    "runtime_state": view["runtime_state"],
                }));
            }
        }
        Ok(json!({
            "version": 1,
            "revision": doc.revision,
            "core_display_agnostic": true,
            "builtins": {
                "tool_domains": [
                    "filesystem", "command", "documents", "plan",
                    "blackboard", "goal", "team", "web", "questions",
                    "history", "skills", "ssh"
                ],
                "provider_protocols": VALID_PROVIDER_PROTOCOLS,
                "recognized_image_extensions": [".png", ".jpg", ".jpeg", ".webp", ".gif"],
                "recognized_document_extensions": [".pdf", ".docx", ".xlsx", ".pptx"],
            },
            "plugins": plugins,
            "active_adaptor_tools": active_adaptor_tools,
            "active_workspace_backends": active_workspace_backends,
        }))
    }

    fn list(&self, snapshot: &RuntimeSnapshot) -> Result<Value, RpcError> {
        let dirty = self
            .lock
            .lock()
            .map_err(|_| storage_error("registry_lock_poisoned"))?;
        let mut warnings = Vec::new();
        let doc = match self.read_registry_strict() {
            Ok(doc) => doc,
            Err(code) => {
                warnings.push(code.to_string());
                RegistryDocument::default()
            }
        };
        let mut plugins = vec![builtin_webui_view(snapshot)];
        let mut installed_ids = HashSet::from([BUILTIN_WEBUI_ID.to_string()]);
        let mut any_restart_required = false;
        for record in &doc.plugins {
            installed_ids.insert(record.manifest.id.clone());
            let view = self.settings_view(record, dirty.contains(&record.manifest.id), snapshot);
            if view["restart_required"].as_bool() == Some(true) {
                any_restart_required = true;
            }
            plugins.push(view);
        }
        let bundled = discover_bundled(snapshot.bundled_dir.as_deref(), &installed_ids);
        Ok(json!({
            "revision": doc.revision,
            "plugins": plugins,
            "bundled": bundled,
            "warnings": warnings,
            "restart_required": if snapshot.supervised { any_restart_required } else { !dirty.is_empty() },
            "hot_reload_supported": snapshot.supervised,
        }))
    }

    fn get(&self, id: &str, snapshot: &RuntimeSnapshot) -> Result<Value, RpcError> {
        validate_plugin_id(id)?;
        let dirty = self
            .lock
            .lock()
            .map_err(|_| storage_error("registry_lock_poisoned"))?;
        if id == BUILTIN_WEBUI_ID {
            return Ok(json!({
                "plugin": builtin_webui_view(snapshot),
                "config": builtin_webui_config_view(),
                "ingress": {
                    "name": snapshot.ingress_name,
                    "command": snapshot.ingress_command,
                    "args_count": snapshot.ingress_args_count,
                    "cwd": snapshot.ingress_cwd,
                    "env_allowlist": snapshot.ingress_env_allowlist,
                    "restart_attempt": snapshot.restart_attempt,
                    "restart_supported": snapshot.restart_supported,
                }
            }));
        }
        let doc = self.read_registry_rpc()?;
        let record = doc
            .plugins
            .iter()
            .find(|item| item.manifest.id == id)
            .ok_or_else(|| not_found_error(id))?;
        let config = self.read_config_rpc(id)?;
        Ok(json!({
            "revision": doc.revision,
            "plugin": self.settings_view(record, dirty.contains(id), snapshot),
            "config": render_config_view(id, record.manifest.config_schema.as_ref(), &config),
        }))
    }

    fn inspect(&self, path: &str) -> Result<Value, RpcError> {
        let _dirty = self
            .lock
            .lock()
            .map_err(|_| storage_error("registry_lock_poisoned"))?;
        let loaded = load_manifest_from_path(path)?;
        let protected_conflict = loaded.manifest.id == BUILTIN_WEBUI_ID;
        let existing = self.read_registry_strict().ok().and_then(|doc| {
            doc.plugins
                .into_iter()
                .find(|item| item.manifest.id == loaded.manifest.id)
        });
        let mut warnings = loaded.warnings;
        if let Some(record) = &existing
            && let Ok(cfg) = self.read_config_rpc(&record.manifest.id)
        {
            warnings.extend(check_existing_config_compatibility(
                loaded.manifest.config_schema.as_ref(),
                &cfg.values,
            ));
        }
        let already_installed = existing.is_some();
        Ok(json!({
            "manifest": loaded.manifest,
            "manifest_digest": loaded.digest,
            "source_dir": loaded.source_dir.to_string_lossy(),
            "already_installed": already_installed,
            "installed_version": existing.as_ref().map(|item| item.manifest.version.as_str()),
            "installed_digest": existing.as_ref().map(|item| item.manifest_digest.as_str()),
            "protected_conflict": protected_conflict,
            "can_install": !protected_conflict && !already_installed,
            "can_update": !protected_conflict && already_installed,
            "warnings": warnings,
        }))
    }

    fn install(
        &self,
        path: &str,
        enabled: bool,
        expected_revision: Option<u64>,
    ) -> Result<Value, RpcError> {
        let mut dirty = self
            .lock
            .lock()
            .map_err(|_| storage_error("registry_lock_poisoned"))?;
        let mut doc = self.read_registry_rpc()?;
        check_revision(doc.revision, expected_revision, "plugin_revision_mismatch")?;
        if doc.plugins.len() >= MAX_PLUGINS {
            return Err(RpcError::new(
                wire::CONFLICT,
                "maximum number of installed plugins reached",
            )
            .with_data(json!({"code": "plugin_limit_reached", "max": MAX_PLUGINS})));
        }
        let loaded = load_manifest_from_path(path)?;
        let id = loaded.manifest.id.clone();
        if id == BUILTIN_WEBUI_ID {
            return Err(protected_error(&id));
        }
        if doc.plugins.iter().any(|item| item.manifest.id == id) {
            return Err(RpcError::new(
                wire::CONFLICT,
                format!("plugin '{id}' is already installed"),
            )
            .with_data(json!({"code": "plugin_already_installed", "id": id})));
        }
        check_workspace_backend_conflict(&doc, None, &loaded.manifest, enabled)?;
        let now = now_rfc3339();
        let record = InstalledPlugin {
            manifest: loaded.manifest,
            manifest_digest: loaded.digest,
            source_path: loaded.source_dir.to_string_lossy().into_owned(),
            enabled,
            installed_at: now.clone(),
            updated_at: now,
            config_revision: 0,
            origin: InstalledOrigin::Local,
        };
        doc.revision = doc
            .revision
            .checked_add(1)
            .ok_or_else(|| RpcError::invalid_params("plugin registry revision exhausted"))?;
        doc.plugins.push(record.clone());
        doc.plugins
            .sort_by(|a, b| a.manifest.id.cmp(&b.manifest.id));
        self.write_registry(&doc)?;
        dirty.insert(id);
        Ok(json!({
            "revision": doc.revision,
            "plugin": installed_view(&record, true),
            "warnings": loaded.warnings,
            "restart_required": true,
        }))
    }

    fn uninstall(&self, id: &str, expected_revision: Option<u64>) -> Result<Value, RpcError> {
        validate_plugin_id(id)?;
        if id == BUILTIN_WEBUI_ID {
            return Err(protected_error(id));
        }
        let mut dirty = self
            .lock
            .lock()
            .map_err(|_| storage_error("registry_lock_poisoned"))?;
        let mut doc = self.read_registry_rpc()?;
        check_revision(doc.revision, expected_revision, "plugin_revision_mismatch")?;
        let before = doc.plugins.len();
        doc.plugins.retain(|item| item.manifest.id != id);
        if doc.plugins.len() == before {
            return Err(not_found_error(id));
        }
        doc.revision = doc
            .revision
            .checked_add(1)
            .ok_or_else(|| RpcError::invalid_params("plugin registry revision exhausted"))?;
        self.write_registry(&doc)?;
        self.remove_plugin_dir(id);
        dirty.insert(id.to_string());
        Ok(json!({
            "revision": doc.revision,
            "removed_id": id,
            "restart_required": true,
        }))
    }

    fn set_enabled(
        &self,
        id: &str,
        enabled: bool,
        expected_revision: Option<u64>,
    ) -> Result<Value, RpcError> {
        validate_plugin_id(id)?;
        if id == BUILTIN_WEBUI_ID && !enabled {
            return Err(protected_error(id));
        }
        let mut dirty = self
            .lock
            .lock()
            .map_err(|_| storage_error("registry_lock_poisoned"))?;
        let mut doc = self.read_registry_rpc()?;
        check_revision(doc.revision, expected_revision, "plugin_revision_mismatch")?;
        let index = doc
            .plugins
            .iter()
            .position(|item| item.manifest.id == id)
            .ok_or_else(|| {
                if id == BUILTIN_WEBUI_ID {
                    protected_error(id)
                } else {
                    not_found_error(id)
                }
            })?;
        if enabled {
            check_workspace_backend_conflict(&doc, Some(id), &doc.plugins[index].manifest, true)?;
        }
        let record = &mut doc.plugins[index];
        let changed = record.enabled != enabled;
        if changed {
            record.enabled = enabled;
            record.updated_at = now_rfc3339();
            doc.revision = doc
                .revision
                .checked_add(1)
                .ok_or_else(|| RpcError::invalid_params("plugin registry revision exhausted"))?;
            let snapshot_record = record.clone();
            self.write_registry(&doc)?;
            dirty.insert(id.to_string());
            return Ok(json!({
                "revision": doc.revision,
                "changed": true,
                "plugin": installed_view(&snapshot_record, true),
                "restart_required": true,
            }));
        }
        Ok(json!({
            "revision": doc.revision,
            "changed": false,
            "plugin": installed_view(record, dirty.contains(id)),
            "restart_required": dirty.contains(id),
        }))
    }

    fn update(
        &self,
        id: &str,
        override_path: Option<&str>,
        expected_revision: Option<u64>,
    ) -> Result<Value, RpcError> {
        validate_plugin_id(id)?;
        if id == BUILTIN_WEBUI_ID {
            return Err(protected_error(id));
        }
        let mut dirty = self
            .lock
            .lock()
            .map_err(|_| storage_error("registry_lock_poisoned"))?;
        let mut doc = self.read_registry_rpc()?;
        check_revision(doc.revision, expected_revision, "plugin_revision_mismatch")?;
        let index = doc
            .plugins
            .iter()
            .position(|item| item.manifest.id == id)
            .ok_or_else(|| not_found_error(id))?;
        let target_path = override_path
            .map(str::to_string)
            .unwrap_or_else(|| doc.plugins[index].source_path.clone());
        let loaded = load_manifest_from_path(&target_path)?;
        if loaded.manifest.id != id {
            return Err(RpcError::invalid_params(format!(
                "manifest id '{}' does not match plugin '{id}'",
                loaded.manifest.id
            ))
            .with_data(json!({
                "code": "plugin_id_mismatch",
                "expected": id,
                "actual": loaded.manifest.id,
            })));
        }
        check_workspace_backend_conflict(
            &doc,
            Some(id),
            &loaded.manifest,
            doc.plugins[index].enabled,
        )?;
        let source_str = loaded.source_dir.to_string_lossy().into_owned();
        let existing_cfg = self.read_config_rpc(id)?;
        let config_warnings = check_existing_config_compatibility(
            loaded.manifest.config_schema.as_ref(),
            &existing_cfg.values,
        );
        let source_moved = override_path.is_some() && doc.plugins[index].source_path != source_str;
        let changed = doc.plugins[index].manifest_digest != loaded.digest
            || doc.plugins[index].source_path != source_str
            || (source_moved && doc.plugins[index].origin != InstalledOrigin::Local);
        if changed {
            doc.plugins[index].manifest = loaded.manifest;
            doc.plugins[index].manifest_digest = loaded.digest;
            doc.plugins[index].source_path = source_str;
            if source_moved {
                doc.plugins[index].origin = InstalledOrigin::Local;
            }
            doc.plugins[index].updated_at = now_rfc3339();
            doc.revision = doc
                .revision
                .checked_add(1)
                .ok_or_else(|| RpcError::invalid_params("plugin registry revision exhausted"))?;
            self.write_registry(&doc)?;
            dirty.insert(id.to_string());
        }
        let restart_required = dirty.contains(id);
        Ok(json!({
            "revision": doc.revision,
            "changed": changed,
            "plugin": installed_view(&doc.plugins[index], restart_required),
            "warnings": loaded.warnings,
            "config_warnings": config_warnings,
            "restart_required": restart_required,
        }))
    }

    fn config_get(&self, id: &str) -> Result<Value, RpcError> {
        validate_plugin_id(id)?;
        let _dirty = self
            .lock
            .lock()
            .map_err(|_| storage_error("registry_lock_poisoned"))?;
        if id == BUILTIN_WEBUI_ID {
            return Ok(builtin_webui_config_view());
        }
        let doc = self.read_registry_rpc()?;
        let record = doc
            .plugins
            .iter()
            .find(|item| item.manifest.id == id)
            .ok_or_else(|| not_found_error(id))?;
        let config = self.read_config_rpc(id)?;
        let mut view = render_config_view(id, record.manifest.config_schema.as_ref(), &config);
        if provider_config_managed_by_model_settings(&record.manifest)
            && let Some(obj) = view.as_object_mut()
        {
            obj.insert("managed_by".into(), json!("provider.settings"));
        }
        Ok(view)
    }

    fn config_set(
        &self,
        id: &str,
        incoming: Map<String, Value>,
        clear_secrets: Vec<String>,
        expected_revision: Option<u64>,
    ) -> Result<Value, RpcError> {
        validate_plugin_id(id)?;
        if id == BUILTIN_WEBUI_ID {
            return Err(RpcError::new(
                wire::CONFLICT,
                "built-in webui startup settings are managed via ingress.settings",
            )
            .with_data(json!({
                "code": "plugin_managed_by_ingress_settings",
                "id": id,
            })));
        }
        let mut dirty = self
            .lock
            .lock()
            .map_err(|_| storage_error("registry_lock_poisoned"))?;
        let mut doc = self.read_registry_rpc()?;
        let index = doc
            .plugins
            .iter()
            .position(|item| item.manifest.id == id)
            .ok_or_else(|| not_found_error(id))?;
        let schema = doc.plugins[index].manifest.config_schema.clone();
        let mut current = self.read_config_rpc(id)?;
        check_revision(
            current.revision,
            expected_revision,
            "plugin_config_revision_mismatch",
        )?;
        let merged =
            merge_and_validate_config(schema.as_ref(), &current.values, incoming, &clear_secrets)?;
        current.revision = current
            .revision
            .checked_add(1)
            .ok_or_else(|| RpcError::invalid_params("plugin config revision exhausted"))?;
        current.updated_at = Some(now_rfc3339());
        current.values = merged;
        self.write_config(id, &current)?;
        doc.plugins[index].config_revision = current.revision;
        doc.plugins[index].updated_at = now_rfc3339();
        self.write_registry(&doc)?;
        dirty.insert(id.to_string());
        let mut view = render_config_view(id, schema.as_ref(), &current);
        view["restart_required"] = json!(true);
        Ok(view)
    }

    fn read_registry_strict(&self) -> Result<RegistryDocument, &'static str> {
        let path = self.root.join(REGISTRY_FILE);
        let bytes = match settings_file::read(&path, MAX_REGISTRY_BYTES) {
            Ok(Some(bytes)) => bytes,
            Ok(None) => return Ok(RegistryDocument::default()),
            Err(settings_file::Error::Oversized) => return Err("plugin_registry_oversized"),
            Err(settings_file::Error::Insecure) => return Err("plugin_registry_insecure"),
            Err(_) => return Err("plugin_registry_unreadable"),
        };
        let doc: RegistryDocument =
            serde_json::from_slice(&bytes).map_err(|_| "plugin_registry_corrupt")?;
        if doc.version != REGISTRY_VERSION {
            return Err("plugin_registry_unsupported_version");
        }
        Ok(doc)
    }

    fn read_registry_rpc(&self) -> Result<RegistryDocument, RpcError> {
        self.read_registry_strict().map_err(storage_error)
    }

    fn write_registry(&self, doc: &RegistryDocument) -> Result<(), RpcError> {
        let bytes =
            serde_json::to_vec_pretty(doc).map_err(|_| storage_error("plugin_registry_encode"))?;
        settings_file::publish(
            &self.root,
            REGISTRY_FILE,
            REGISTRY_TEMP_PREFIX,
            MAX_REGISTRY_BYTES,
            &bytes,
        )
        .map_err(|error| map_settings_file_error(error, "plugin_registry"))
    }

    fn plugin_dir(&self, id: &str) -> PathBuf {
        self.root.join(id)
    }

    fn read_config_rpc(&self, id: &str) -> Result<ConfigDocument, RpcError> {
        let path = self.plugin_dir(id).join(CONFIG_FILE);
        let bytes = match settings_file::read(&path, MAX_CONFIG_BYTES) {
            Ok(Some(bytes)) => bytes,
            Ok(None) => return Ok(ConfigDocument::default()),
            Err(error) => return Err(map_settings_file_error(error, "plugin_config")),
        };
        let doc: ConfigDocument =
            serde_json::from_slice(&bytes).map_err(|_| storage_error("plugin_config_corrupt"))?;
        if doc.version != CONFIG_VERSION {
            return Err(storage_error("plugin_config_unsupported_version"));
        }
        Ok(doc)
    }

    fn write_config(&self, id: &str, doc: &ConfigDocument) -> Result<(), RpcError> {
        let bytes =
            serde_json::to_vec_pretty(doc).map_err(|_| storage_error("plugin_config_encode"))?;
        settings_file::ensure_private_dir(&self.root)
            .map_err(|error| map_settings_file_error(error, "plugin_config"))?;
        let dir = self.plugin_dir(id);
        settings_file::publish(
            &dir,
            CONFIG_FILE,
            CONFIG_TEMP_PREFIX,
            MAX_CONFIG_BYTES,
            &bytes,
        )
        .map_err(|error| map_settings_file_error(error, "plugin_config"))
    }

    fn remove_plugin_dir(&self, id: &str) {
        let dir = self.plugin_dir(id);
        if let Ok(meta) = fs::symlink_metadata(&dir)
            && meta.is_dir()
            && !meta.file_type().is_symlink()
        {
            let _ = fs::remove_dir_all(&dir);
            let _ = settings_file::sync_dir(&self.root);
        }
    }
}

/// Best-effort discovery of a local `plugins/` sibling directory for bundled manifests.
pub fn default_bundled_plugins_dir() -> Option<PathBuf> {
    if let Ok(exe) = std::env::current_exe() {
        for ancestor in exe.ancestors().skip(1).take(4) {
            let candidate = ancestor.join("plugins");
            if candidate.is_dir() {
                return Some(candidate);
            }
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        let candidate = cwd.join("plugins");
        if candidate.is_dir() {
            return Some(candidate);
        }
    }
    None
}

fn is_preset_source_path(source_path: &str, bundled_preset_dir: &Path) -> bool {
    let source = Path::new(source_path);
    let target = crate::platform::canonicalize_normalized(bundled_preset_dir)
        .unwrap_or_else(|_| bundled_preset_dir.to_path_buf());
    let existing =
        crate::platform::canonicalize_normalized(source).unwrap_or_else(|_| source.to_path_buf());
    crate::platform::paths_equal(&existing, &target)
        || source_path.contains("/.mount_")
        || source_path.contains("/desktop-runtime/")
        || source_path.contains("\\desktop-runtime\\")
}

fn discover_bundled(dir: Option<&Path>, installed: &HashSet<String>) -> Vec<Value> {
    let Some(dir) = dir else {
        return Vec::new();
    };
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() || !path.join(MANIFEST_FILE).is_file() {
            continue;
        }
        let Some(path_str) = path.to_str() else {
            continue;
        };
        let Ok(loaded) = load_manifest_from_path(path_str) else {
            continue;
        };
        if installed.contains(&loaded.manifest.id) {
            continue;
        }
        found.push(json!({
            "id": loaded.manifest.id,
            "name": loaded.manifest.name,
            "title": loaded.manifest.title.as_deref().unwrap_or(&loaded.manifest.name),
            "version": loaded.manifest.version,
            "kind": loaded.manifest.kind,
            "description": loaded.manifest.description.as_deref().unwrap_or(""),
            "source_dir": loaded.source_dir.to_string_lossy(),
            "has_config_schema": loaded.manifest.config_schema.is_some(),
        }));
    }
    found.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
    found
}

fn builtin_webui_view(snapshot: &RuntimeSnapshot) -> Value {
    let runtime_state = snapshot.ingress_state.as_deref().unwrap_or("running");
    let display_name = snapshot
        .ingress_name
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or(BUILTIN_WEBUI_ID);
    json!({
        "id": BUILTIN_WEBUI_ID,
        "name": display_name,
        "title": "WebUI 接入插件",
        "version": pa_plugin_protocol::APP_VERSION,
        "kind": "ingress",
        "description": "内置 Web 控制台与 RPC 桥接插件，受核心保护，不可禁用或卸载。",
        "origin": "builtin",
        "lifecycle": "daemon",
        "autostart": true,
        "restart_policy": "on_failure",
        "installed": true,
        "enabled": true,
        "protected": true,
        "runtime_state": runtime_state,
        "restart_attempt": snapshot.restart_attempt,
        "restart_supported": snapshot.restart_supported,
        "restart_required": false,
        "source_path": null,
        "source_missing": false,
        "command": snapshot.ingress_command,
        "args_count": snapshot.ingress_args_count,
        "env_allowlist": snapshot.ingress_env_allowlist,
        "capabilities": ["http.webui", "rpc.bridge"],
        "provides": {
            "display_aware": true,
            "tools": [],
            "media_types": [],
            "providers": [],
        },
        "has_config_schema": false,
        "config_managed_by": "ingress.settings",
    })
}

fn builtin_webui_config_view() -> Value {
    json!({
        "id": BUILTIN_WEBUI_ID,
        "revision": 0,
        "schema": null,
        "values": {},
        "defaults": {},
        "configured_secrets": [],
        "updated_at": null,
        "managed_by": "ingress.settings",
    })
}

// Semantic v1 uses the Chat message/tool vocabulary. Other protocols
// carry native continuation state that this version cannot transport.
fn model_route(manifest: &PluginManifest, provider: &PluginProviderDeclaration) -> bool {
    if manifest.kind != "provider"
        || manifest.lifecycle != PluginLifecycle::Oneshot
        || manifest.id != provider.id
        || manifest.config_schema.is_some()
    {
        return false;
    }
    if provider.id == PRESET_DEEPSEEK_ID {
        return provider.protocol == "deep_seek";
    }
    provider.protocol == "open_ai"
        && crate::providers::catalog::valid_id(&provider.id)
        && manifest
            .capabilities
            .iter()
            .any(|cap| cap == "provider.infer")
}

fn provider_config_managed_by_model_settings(manifest: &PluginManifest) -> bool {
    manifest
        .provides
        .providers
        .iter()
        .any(|provider| model_route(manifest, provider))
}

fn installed_view(record: &InstalledPlugin, restart_required: bool) -> Value {
    installed_view_with_status(record, restart_required, false, None)
}

fn enabled_browser(record: &InstalledPlugin) -> bool {
    record.enabled
        && record.origin == InstalledOrigin::Preset
        && record.manifest.id == PRESET_BROWSER_ID
        && record.manifest.kind == "tool"
        && record.manifest.lifecycle == PluginLifecycle::Daemon
}

fn installed_view_with_status(
    record: &InstalledPlugin,
    dirty: bool,
    supervised: bool,
    managed: Option<&ManagedStatus>,
) -> Value {
    let source_missing = !Path::new(&record.source_path).join(MANIFEST_FILE).is_file();
    let title = record
        .manifest
        .title
        .as_deref()
        .unwrap_or(&record.manifest.name);
    let default_state = if source_missing {
        "error"
    } else if supervised && record.enabled && record.manifest.lifecycle == PluginLifecycle::Oneshot
    {
        "ready"
    } else {
        "stopped"
    };
    let runtime_state = managed
        .map(|s| s.runtime_state.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(default_state);
    let active_process = matches!(runtime_state, "starting" | "running");
    let stale_running = active_process
        && managed.is_some_and(|s| {
            s.applied_digest.as_deref() != Some(record.manifest_digest.as_str())
                || s.applied_config_revision != Some(record.config_revision)
        });
    let restart_required = if supervised { stale_running } else { dirty };
    let mut view = json!({
        "id": record.manifest.id,
        "name": record.manifest.name,
        "title": title,
        "version": record.manifest.version,
        "kind": record.manifest.kind,
        "description": record.manifest.description.as_deref().unwrap_or(""),
        "platform": record.manifest.platform,
        "origin": record.origin.as_str(),
        "lifecycle": record.manifest.lifecycle.as_str(),
        "autostart": record.manifest.autostart,
        "restart_policy": record.manifest.restart_policy.as_str(),
        "max_restart_attempts": record.manifest.max_restart_attempts,
        "shutdown_timeout_ms": record.manifest.shutdown_timeout_ms,
        "startup_grace_ms": record.manifest.startup_grace_ms,
        "installed": true,
        "enabled": record.enabled,
        "protected": false,
        "runtime_state": runtime_state,
        "pid": managed.and_then(|s| s.pid),
        "generation": managed.map_or(0, |s| s.generation),
        "restart_attempt": managed.map_or(0, |s| s.restart_attempt),
        "started_at": managed.and_then(|s| s.started_at.as_deref()),
        "stopped_at": managed.and_then(|s| s.stopped_at.as_deref()),
        "last_exit_code": managed.and_then(|s| s.last_exit_code),
        "last_error": managed.and_then(|s| s.last_error.as_deref()),
        "ready_signaled": managed.is_some_and(|s| s.ready_signaled),
        "restart_required": restart_required,
        "restart_supported": supervised && record.manifest.lifecycle == PluginLifecycle::Daemon,
        "source_path": record.source_path,
        "source_missing": source_missing,
        "manifest_digest": record.manifest_digest,
        "command": record.manifest.command,
        "args": record.manifest.args,
        "args_count": record.manifest.args.len(),
        "env_allowlist": record.manifest.env_allowlist,
        "capabilities": record.manifest.capabilities,
        "installed_at": record.installed_at,
        "updated_at": record.updated_at,
        "config_revision": record.config_revision,
        "has_config_schema": record.manifest.config_schema.is_some(),
        "config_schema": record.manifest.config_schema,
    });
    if let Some(obj) = view.as_object_mut() {
        obj.insert("provides".into(), json!(record.manifest.provides));
        if provider_config_managed_by_model_settings(&record.manifest) {
            obj.insert("config_managed_by".into(), json!("provider.settings"));
        }
        if let Some(proto) = managed.and_then(|s| s.workspace_protocol.as_deref()) {
            obj.insert("workspace_protocol".into(), json!(proto));
        }
        if let Some(caps) = managed.filter(|s| !s.workspace_capabilities.is_empty()) {
            obj.insert(
                "workspace_capabilities".into(),
                json!(caps.workspace_capabilities),
            );
        }
    }
    view
}

fn load_manifest_from_path(raw_path: &str) -> Result<LoadedManifest, RpcError> {
    let trimmed = raw_path.trim();
    if trimmed.is_empty() || trimmed.contains('\0') {
        return Err(invalid(
            "path",
            "invalid_path",
            "plugin path must be nonempty",
        ));
    }
    let input = Path::new(trimmed);
    if !input.is_absolute() {
        return Err(invalid(
            "path",
            "path_must_be_absolute",
            "plugin path must be an absolute path",
        ));
    }
    let canonical = crate::platform::canonicalize_normalized(input).map_err(|_| {
        RpcError::invalid_params("plugin path does not exist or is unreadable")
            .with_data(json!({"field": "path", "code": "manifest_not_found"}))
    })?;
    let (source_dir, manifest_path) = if canonical.is_dir() {
        (canonical.clone(), canonical.join(MANIFEST_FILE))
    } else if canonical.file_name().and_then(|name| name.to_str()) == Some(MANIFEST_FILE) {
        let parent = canonical.parent().ok_or_else(|| {
            invalid(
                "path",
                "manifest_not_found",
                "manifest parent directory missing",
            )
        })?;
        (parent.to_path_buf(), canonical)
    } else {
        return Err(invalid(
            "path",
            "invalid_manifest_path",
            "path must point to a plugin directory or plugin.json file",
        ));
    };
    let meta = fs::metadata(&manifest_path).map_err(|_| {
        invalid(
            "path",
            "manifest_not_found",
            "plugin.json not found in target directory",
        )
    })?;
    if !meta.is_file() {
        return Err(invalid(
            "path",
            "invalid_manifest_path",
            "plugin.json must be a regular file",
        ));
    }
    if meta.len() > MAX_MANIFEST_BYTES as u64 {
        return Err(invalid(
            "manifest",
            "manifest_oversized",
            "plugin.json exceeds 256 KiB limit",
        ));
    }
    let file = fs::File::open(&manifest_path)
        .map_err(|_| invalid("path", "manifest_unreadable", "unable to open plugin.json"))?;
    let mut bytes = Vec::new();
    file.take(MAX_MANIFEST_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| invalid("path", "manifest_unreadable", "unable to read plugin.json"))?;
    if bytes.len() > MAX_MANIFEST_BYTES {
        return Err(invalid(
            "manifest",
            "manifest_oversized",
            "plugin.json exceeds 256 KiB limit",
        ));
    }
    let digest = sha256_hex(&bytes);
    let mut manifest: PluginManifest = serde_json::from_slice(&bytes).map_err(|error| {
        invalid(
            "manifest",
            "invalid_manifest_json",
            format!("invalid plugin.json: {error}"),
        )
    })?;
    let warnings = validate_and_normalize_manifest(&mut manifest, &source_dir)?;
    Ok(LoadedManifest {
        manifest,
        digest,
        source_dir,
        warnings,
    })
}

fn validate_and_normalize_manifest(
    manifest: &mut PluginManifest,
    source_dir: &Path,
) -> Result<Vec<String>, RpcError> {
    validate_plugin_id(&manifest.id)?;
    manifest.name = manifest.name.trim().to_string();
    if manifest.name.is_empty() || manifest.name.len() > 128 || has_control(&manifest.name) {
        return Err(invalid(
            "name",
            "invalid_manifest_field",
            "invalid plugin name",
        ));
    }
    manifest.version = manifest.version.trim().to_string();
    if manifest.version.is_empty() || manifest.version.len() > 64 || has_control(&manifest.version)
    {
        return Err(invalid(
            "version",
            "invalid_manifest_field",
            "invalid plugin version",
        ));
    }
    if !VALID_KINDS.contains(&manifest.kind.as_str()) {
        return Err(invalid(
            "kind",
            "invalid_plugin_kind",
            "plugin kind must be one of ingress, provider, tool, workspace (UI preview belongs in ingress/WebUI)",
        ));
    }
    if manifest.kind == "workspace" && manifest.lifecycle != PluginLifecycle::Daemon {
        return Err(invalid(
            "lifecycle",
            "invalid_manifest_field",
            "workspace plugins must use daemon lifecycle",
        ));
    }
    if let Some(title) = manifest.title.as_mut() {
        *title = title.trim().to_string();
        if title.is_empty() {
            manifest.title = None;
        } else if title.len() > 128 || has_control(title) {
            return Err(invalid(
                "title",
                "invalid_manifest_field",
                "invalid plugin title",
            ));
        }
    }
    if let Some(description) = manifest.description.as_mut() {
        *description = description.trim().to_string();
        if description.is_empty() {
            manifest.description = None;
        } else if description.len() > 512 || description.contains('\0') {
            return Err(invalid(
                "description",
                "invalid_manifest_field",
                "plugin description exceeds 512 bytes or contains NUL",
            ));
        }
    }
    if manifest.command.trim().is_empty()
        || manifest.command.len() > 4096
        || has_control(&manifest.command)
    {
        return Err(invalid(
            "command",
            "invalid_manifest_field",
            "invalid plugin command",
        ));
    }
    if manifest.args.len() > MAX_ARGS {
        return Err(invalid(
            "args",
            "invalid_manifest_field",
            "too many command arguments",
        ));
    }
    for arg in &manifest.args {
        if arg.len() > MAX_ARG_BYTES || arg.contains('\0') {
            return Err(invalid(
                "args",
                "invalid_manifest_field",
                "invalid command argument",
            ));
        }
    }
    if manifest.env_allowlist.len() > MAX_ENV_ALLOWLIST {
        return Err(invalid(
            "env_allowlist",
            "invalid_manifest_field",
            "too many env_allowlist entries",
        ));
    }
    let mut seen_env = BTreeSet::new();
    let mut dedup_env = Vec::with_capacity(manifest.env_allowlist.len());
    for var in &manifest.env_allowlist {
        if !valid_env_name(var) {
            return Err(invalid(
                "env_allowlist",
                "invalid_env_name",
                format!("invalid environment variable name '{var}'"),
            ));
        }
        if seen_env.insert(var.clone()) {
            dedup_env.push(var.clone());
        }
    }
    manifest.env_allowlist = dedup_env;

    if manifest.capabilities.len() > MAX_CAPABILITIES {
        return Err(invalid(
            "capabilities",
            "invalid_manifest_field",
            "too many capabilities declared",
        ));
    }
    for cap in &manifest.capabilities {
        if cap.is_empty() || cap.len() > 128 || has_control(cap) {
            return Err(invalid(
                "capabilities",
                "invalid_manifest_field",
                "invalid capability entry",
            ));
        }
    }
    if manifest.max_restart_attempts > MAX_RESTART_ATTEMPTS_LIMIT {
        return Err(invalid(
            "max_restart_attempts",
            "invalid_manifest_field",
            format!("max_restart_attempts must be <= {MAX_RESTART_ATTEMPTS_LIMIT}"),
        ));
    }
    if !(MIN_SHUTDOWN_TIMEOUT_MS..=MAX_SHUTDOWN_TIMEOUT_MS).contains(&manifest.shutdown_timeout_ms)
    {
        return Err(invalid(
            "shutdown_timeout_ms",
            "invalid_manifest_field",
            format!(
                "shutdown_timeout_ms must be between {MIN_SHUTDOWN_TIMEOUT_MS} and {MAX_SHUTDOWN_TIMEOUT_MS}"
            ),
        ));
    }
    if manifest.startup_grace_ms > MAX_STARTUP_GRACE_MS {
        return Err(invalid(
            "startup_grace_ms",
            "invalid_manifest_field",
            format!("startup_grace_ms must be <= {MAX_STARTUP_GRACE_MS}"),
        ));
    }
    if let Some(schema) = &manifest.config_schema {
        validate_config_schema(schema)?;
    }
    validate_provides(&manifest.kind, &mut manifest.provides)?;

    let mut warnings = Vec::new();
    if let Some(platforms) = &manifest.platform {
        if platforms.is_empty() || platforms.len() > 16 {
            return Err(invalid(
                "platform",
                "invalid_manifest_field",
                "platform list must contain 1..=16 entries",
            ));
        }
        let current_os = std::env::consts::OS;
        if !platforms
            .iter()
            .any(|p| p == current_os || (current_os == "macos" && p == "darwin"))
        {
            warnings.push(format!(
                "platform_mismatch: manifest targets [{}], current host is {current_os}",
                platforms.join(", ")
            ));
        }
    }
    if let Some(first_arg) = manifest.args.first()
        && (first_arg.ends_with(".py")
            || first_arg.ends_with(".mjs")
            || first_arg.ends_with(".js")
            || first_arg.ends_with(".sh"))
        && !Path::new(first_arg).is_absolute()
        && !source_dir.join(first_arg).exists()
    {
        warnings.push(format!("missing_entry_script: {first_arg}"));
    }
    if crate::plugin_supervisor::plugin_command_is_relative_path(&manifest.command)
        && !crate::plugin_supervisor::resolve_plugin_program(source_dir, &manifest.command)
            .is_file()
    {
        warnings.push(format!("missing_command: {}", manifest.command));
    }
    Ok(warnings)
}

fn validate_provides(kind: &str, provides: &mut PluginProvides) -> Result<(), RpcError> {
    if provides.display_aware && kind != "ingress" {
        return Err(invalid(
            "provides.display_aware",
            "display_in_non_ui_plugin",
            "only ingress plugins may declare display_aware=true; tool and provider plugins must stay display-agnostic",
        ));
    }
    if provides.tools.len() > MAX_PLUGIN_TOOLS {
        return Err(invalid(
            "provides.tools",
            "invalid_manifest_field",
            format!("provides.tools supports at most {MAX_PLUGIN_TOOLS} entries"),
        ));
    }
    let mut seen_tools = HashSet::new();
    for tool in &mut provides.tools {
        tool.name = tool.name.trim().to_string();
        if !valid_tool_decl_name(&tool.name) {
            return Err(invalid(
                "provides.tools",
                "invalid_tool_name",
                format!("invalid plugin tool name '{}'", tool.name),
            ));
        }
        if !seen_tools.insert(tool.name.clone()) {
            return Err(invalid(
                "provides.tools",
                "duplicate_tool_name",
                format!("duplicate plugin tool name '{}'", tool.name),
            ));
        }
        tool.description = tool.description.trim().to_string();
        if tool.description.is_empty()
            || tool.description.len() > 1024
            || has_control(&tool.description)
        {
            return Err(invalid(
                "provides.tools",
                "invalid_manifest_field",
                format!("invalid description for plugin tool '{}'", tool.name),
            ));
        }
        let Some(schema_obj) = tool.parameters.as_object() else {
            return Err(invalid(
                "provides.tools",
                "invalid_tool_schema",
                format!("parameters for tool '{}' must be a JSON object", tool.name),
            ));
        };
        if schema_obj.get("type").and_then(Value::as_str) != Some("object") {
            return Err(invalid(
                "provides.tools",
                "invalid_tool_schema",
                format!("parameters.type for tool '{}' must be 'object'", tool.name),
            ));
        }
        let schema_bytes = serde_json::to_vec(&tool.parameters)
            .map(|v| v.len())
            .unwrap_or(usize::MAX);
        if schema_bytes > MAX_TOOL_SCHEMA_BYTES {
            return Err(invalid(
                "provides.tools",
                "invalid_tool_schema",
                format!("parameters schema for tool '{}' exceeds 16 KiB", tool.name),
            ));
        }
        if !(MIN_TOOL_TIMEOUT_MS..=MAX_TOOL_TIMEOUT_MS).contains(&tool.timeout_ms) {
            return Err(invalid(
                "provides.tools",
                "invalid_manifest_field",
                format!(
                    "timeout_ms for tool '{}' must be between {MIN_TOOL_TIMEOUT_MS} and {MAX_TOOL_TIMEOUT_MS}",
                    tool.name
                ),
            ));
        }
    }
    if provides.media_types.len() > MAX_PLUGIN_MEDIA_TYPES {
        return Err(invalid(
            "provides.media_types",
            "invalid_manifest_field",
            format!("provides.media_types supports at most {MAX_PLUGIN_MEDIA_TYPES} entries"),
        ));
    }
    let mut seen_media = BTreeSet::new();
    let mut clean_media = Vec::with_capacity(provides.media_types.len());
    for raw in &provides.media_types {
        let entry = raw.trim().to_ascii_lowercase();
        if entry.is_empty()
            || entry.len() > 96
            || entry.chars().any(|c| c.is_whitespace() || c.is_control())
        {
            return Err(invalid(
                "provides.media_types",
                "invalid_manifest_field",
                "invalid media_type entry",
            ));
        }
        if seen_media.insert(entry.clone()) {
            clean_media.push(entry);
        }
    }
    provides.media_types = clean_media;

    if provides.providers.len() > MAX_PLUGIN_PROVIDERS {
        return Err(invalid(
            "provides.providers",
            "invalid_manifest_field",
            format!("provides.providers supports at most {MAX_PLUGIN_PROVIDERS} entries"),
        ));
    }
    for provider in &mut provides.providers {
        provider.id = provider.id.trim().to_string();
        validate_plugin_id(&provider.id)?;
        if !VALID_PROVIDER_PROTOCOLS.contains(&provider.protocol.as_str()) {
            return Err(invalid(
                "provides.providers",
                "invalid_manifest_field",
                format!("unsupported provider protocol '{}'", provider.protocol),
            ));
        }
        if let Some(levels) = &provider.thinking_levels {
            use crate::providers::catalog::{MAX_LEVELS, valid_id};
            let mut seen = HashSet::new();
            if levels.len() > MAX_LEVELS
                || levels.iter().any(|id| !valid_id(id) || !seen.insert(id))
            {
                return Err(invalid(
                    "provides.providers.thinking_levels",
                    "invalid_thinking_levels",
                    format!("expected at most {MAX_LEVELS} unique thinking level IDs"),
                ));
            }
        }
        if let Some(url) = provider.default_base_url.as_mut() {
            *url = url.trim().to_string();
            if url.is_empty() {
                provider.default_base_url = None;
            } else if url.len() > 512 || has_control(url) {
                return Err(invalid(
                    "provides.providers",
                    "invalid_manifest_field",
                    "invalid provider default_base_url",
                ));
            }
        }
    }
    if kind == "workspace" {
        if !provides.tools.is_empty() {
            return Err(invalid(
                "provides.tools",
                "invalid_manifest_field",
                "workspace plugins must not declare model tools; use a separate tool plugin",
            ));
        }
        let Some(ws) = provides.workspace.as_mut() else {
            return Err(invalid(
                "provides.workspace",
                "invalid_manifest_field",
                "workspace plugins must declare provides.workspace",
            ));
        };
        ws.id = ws.id.trim().to_string();
        validate_plugin_id(&ws.id)?;
        if ws.id == "local" {
            return Err(invalid(
                "provides.workspace.id",
                "invalid_manifest_field",
                "workspace backend id 'local' is reserved for Core",
            ));
        }
        if ws.protocol_version != wire::workspace::WORKSPACE_PROTOCOL_MAJOR {
            return Err(invalid(
                "provides.workspace.protocol_version",
                "unsupported_workspace_protocol",
                format!(
                    "unsupported workspace protocol version {}; expected {}",
                    ws.protocol_version,
                    wire::workspace::WORKSPACE_PROTOCOL_MAJOR
                ),
            ));
        }
        if ws.capabilities.is_empty() {
            return Err(invalid(
                "provides.workspace.capabilities",
                "invalid_manifest_field",
                "provides.workspace.capabilities must declare at least one capability",
            ));
        }
        let mut seen_caps = BTreeSet::new();
        let mut clean_caps = Vec::with_capacity(ws.capabilities.len());
        for cap in &ws.capabilities {
            let trimmed = cap.trim();
            if !wire::workspace::is_valid_capability(trimmed) {
                return Err(invalid(
                    "provides.workspace.capabilities",
                    "invalid_manifest_field",
                    format!("unsupported workspace capability '{trimmed}'"),
                ));
            }
            if seen_caps.insert(trimmed.to_string()) {
                clean_caps.push(trimmed.to_string());
            }
        }
        ws.capabilities = clean_caps;
    } else if provides.workspace.is_some() {
        return Err(invalid(
            "provides.workspace",
            "invalid_manifest_field",
            "only workspace plugins may declare provides.workspace",
        ));
    }
    Ok(())
}

fn check_workspace_backend_conflict(
    doc: &RegistryDocument,
    exclude_id: Option<&str>,
    manifest: &PluginManifest,
    will_be_enabled: bool,
) -> Result<(), RpcError> {
    if !will_be_enabled || manifest.kind != "workspace" {
        return Ok(());
    }
    let Some(ws) = &manifest.provides.workspace else {
        return Ok(());
    };
    if let Some(other) = doc.plugins.iter().find(|item| {
        item.enabled
            && Some(item.manifest.id.as_str()) != exclude_id
            && item.manifest.kind == "workspace"
            && item
                .manifest
                .provides
                .workspace
                .as_ref()
                .is_some_and(|declared| declared.id == ws.id)
    }) {
        return Err(RpcError::new(
            wire::CONFLICT,
            format!(
                "workspace backend '{}' is already provided by enabled plugin '{}'",
                ws.id, other.manifest.id
            ),
        )
        .with_data(json!({
            "code": "workspace_backend_already_enabled",
            "backend_id": ws.id,
            "plugin_id": other.manifest.id,
        })));
    }
    Ok(())
}

fn validate_config_schema(schema: &Value) -> Result<(), RpcError> {
    let Some(obj) = schema.as_object() else {
        return Err(invalid(
            "config_schema",
            "invalid_config_schema",
            "config_schema must be a JSON object",
        ));
    };
    if obj.get("type").and_then(Value::as_str) != Some("object") {
        return Err(invalid(
            "config_schema",
            "invalid_config_schema",
            "config_schema.type must be \"object\"",
        ));
    }
    let Some(props) = obj.get("properties").and_then(Value::as_object) else {
        return Err(invalid(
            "config_schema",
            "invalid_config_schema",
            "config_schema.properties must be an object",
        ));
    };
    if props.len() > MAX_SCHEMA_PROPERTIES {
        return Err(invalid(
            "config_schema",
            "invalid_config_schema",
            "config_schema defines too many properties",
        ));
    }
    for (key, prop) in props {
        if key.is_empty() || key.len() > 64 || has_control(key) {
            return Err(invalid(
                "config_schema",
                "invalid_config_schema",
                format!("invalid config property key '{key}'"),
            ));
        }
        let Some(pobj) = prop.as_object() else {
            return Err(invalid(
                "config_schema",
                "invalid_config_schema",
                format!("config property '{key}' must be an object"),
            ));
        };
        let Some(kind) = pobj.get("type").and_then(Value::as_str) else {
            return Err(invalid(
                "config_schema",
                "invalid_config_schema",
                format!("config property '{key}' missing string type"),
            ));
        };
        if !matches!(kind, "string" | "integer" | "number" | "boolean" | "array") {
            return Err(invalid(
                "config_schema",
                "invalid_config_schema",
                format!("unsupported type '{kind}' on config property '{key}'"),
            ));
        }
        if pobj.get("secret").and_then(Value::as_bool) == Some(true) && kind != "string" {
            return Err(invalid(
                "config_schema",
                "invalid_config_schema",
                format!("secret config property '{key}' must have type \"string\""),
            ));
        }
        if kind == "array"
            && let Some(items) = pobj.get("items")
            && items.get("type").and_then(Value::as_str) != Some("string")
        {
            return Err(invalid(
                "config_schema",
                "invalid_config_schema",
                format!("array property '{key}' only supports string items"),
            ));
        }
        if let Some(variants) = pobj.get("enum") {
            let Some(arr) = variants.as_array() else {
                return Err(invalid(
                    "config_schema",
                    "invalid_config_schema",
                    format!("enum on '{key}' must be an array"),
                ));
            };
            if arr.is_empty() || arr.len() > 64 {
                return Err(invalid(
                    "config_schema",
                    "invalid_config_schema",
                    format!("enum on '{key}' must contain 1..=64 items"),
                ));
            }
            for item in arr {
                validate_property_value(key, pobj, item, false)?;
            }
        }
        if let Some(default) = pobj.get("default") {
            validate_property_value(key, pobj, default, true)?;
        }
    }
    if let Some(required) = obj.get("required") {
        let Some(arr) = required.as_array() else {
            return Err(invalid(
                "config_schema",
                "invalid_config_schema",
                "config_schema.required must be an array",
            ));
        };
        for item in arr {
            let Some(name) = item.as_str() else {
                return Err(invalid(
                    "config_schema",
                    "invalid_config_schema",
                    "config_schema.required items must be strings",
                ));
            };
            if !props.contains_key(name) {
                return Err(invalid(
                    "config_schema",
                    "invalid_config_schema",
                    format!("required property '{name}' is not declared in properties"),
                ));
            }
        }
    }
    if let Some(additional) = obj.get("additionalProperties")
        && !additional.is_boolean()
    {
        return Err(invalid(
            "config_schema",
            "invalid_config_schema",
            "config_schema.additionalProperties must be boolean",
        ));
    }
    Ok(())
}

fn validate_property_value(
    key: &str,
    prop: &Map<String, Value>,
    value: &Value,
    check_enum: bool,
) -> Result<(), RpcError> {
    let kind = prop.get("type").and_then(Value::as_str).unwrap_or_default();
    match kind {
        "string" => {
            let Some(text) = value.as_str() else {
                return Err(invalid(
                    key,
                    "invalid_config_value",
                    format!("'{key}' must be a string"),
                ));
            };
            if text.contains('\0') {
                return Err(invalid(
                    key,
                    "invalid_config_value",
                    format!("'{key}' contains NUL"),
                ));
            }
            let len = text.chars().count();
            if let Some(min) = prop.get("minLength").and_then(Value::as_u64)
                && (len as u64) < min
            {
                return Err(invalid(
                    key,
                    "invalid_config_value",
                    format!("'{key}' length must be >= {min}"),
                ));
            }
            if let Some(max) = prop.get("maxLength").and_then(Value::as_u64)
                && (len as u64) > max
            {
                return Err(invalid(
                    key,
                    "invalid_config_value",
                    format!("'{key}' length must be <= {max}"),
                ));
            }
        }
        "integer" => {
            let Some(num) = value.as_i64() else {
                return Err(invalid(
                    key,
                    "invalid_config_value",
                    format!("'{key}' must be an integer"),
                ));
            };
            if let Some(min) = prop.get("minimum").and_then(Value::as_f64)
                && (num as f64) < min
            {
                return Err(invalid(
                    key,
                    "invalid_config_value",
                    format!("'{key}' must be >= {min}"),
                ));
            }
            if let Some(max) = prop.get("maximum").and_then(Value::as_f64)
                && (num as f64) > max
            {
                return Err(invalid(
                    key,
                    "invalid_config_value",
                    format!("'{key}' must be <= {max}"),
                ));
            }
        }
        "number" => {
            let Some(num) = value.as_f64().filter(|n| n.is_finite()) else {
                return Err(invalid(
                    key,
                    "invalid_config_value",
                    format!("'{key}' must be a finite number"),
                ));
            };
            if let Some(min) = prop.get("minimum").and_then(Value::as_f64)
                && num < min
            {
                return Err(invalid(
                    key,
                    "invalid_config_value",
                    format!("'{key}' must be >= {min}"),
                ));
            }
            if let Some(max) = prop.get("maximum").and_then(Value::as_f64)
                && num > max
            {
                return Err(invalid(
                    key,
                    "invalid_config_value",
                    format!("'{key}' must be <= {max}"),
                ));
            }
        }
        "boolean" => {
            if !value.is_boolean() {
                return Err(invalid(
                    key,
                    "invalid_config_value",
                    format!("'{key}' must be a boolean"),
                ));
            }
        }
        "array" => {
            let Some(items) = value.as_array() else {
                return Err(invalid(
                    key,
                    "invalid_config_value",
                    format!("'{key}' must be an array"),
                ));
            };
            if items.len() > MAX_ARRAY_ITEMS {
                return Err(invalid(
                    key,
                    "invalid_config_value",
                    format!("'{key}' exceeds {MAX_ARRAY_ITEMS} items"),
                ));
            }
            for item in items {
                let Some(text) = item.as_str() else {
                    return Err(invalid(
                        key,
                        "invalid_config_value",
                        format!("'{key}' items must be strings"),
                    ));
                };
                if text.len() > MAX_ARRAY_ITEM_BYTES || text.contains('\0') {
                    return Err(invalid(
                        key,
                        "invalid_config_value",
                        format!("'{key}' contains an oversized or invalid string item"),
                    ));
                }
            }
        }
        _ => {
            return Err(invalid(
                "config_schema",
                "invalid_config_schema",
                format!("unsupported config property type on '{key}'"),
            ));
        }
    }
    if check_enum
        && let Some(variants) = prop.get("enum").and_then(Value::as_array)
        && !variants.contains(value)
    {
        return Err(invalid(
            key,
            "invalid_config_value",
            format!("'{key}' must match one of the allowed enum values"),
        ));
    }
    Ok(())
}

fn secret_keys(schema: Option<&Value>) -> BTreeSet<String> {
    let mut keys = BTreeSet::new();
    if let Some(props) = schema
        .and_then(|s| s.get("properties"))
        .and_then(Value::as_object)
    {
        for (key, prop) in props {
            if prop.get("secret").and_then(Value::as_bool) == Some(true) {
                keys.insert(key.clone());
            }
        }
    }
    keys
}

fn merge_and_validate_config(
    schema: Option<&Value>,
    existing: &Map<String, Value>,
    incoming: Map<String, Value>,
    clear_secrets: &[String],
) -> Result<Map<String, Value>, RpcError> {
    let Some(schema) = schema else {
        // Without a schema, accept any bounded JSON object as raw plugin config.
        let mut out = incoming;
        for key in clear_secrets {
            out.remove(key);
        }
        return Ok(out);
    };
    let props = schema
        .get("properties")
        .and_then(Value::as_object)
        .ok_or_else(|| {
            invalid(
                "config_schema",
                "invalid_config_schema",
                "missing properties",
            )
        })?;
    let allow_extra = schema
        .get("additionalProperties")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let secrets = secret_keys(Some(schema));
    let clear_set: HashSet<&str> = clear_secrets.iter().map(String::as_str).collect();
    for key in &clear_set {
        if !secrets.contains(*key) {
            return Err(invalid(
                key,
                "invalid_config_value",
                format!("'{key}' is not a secret config property"),
            ));
        }
    }

    let mut out = Map::new();
    for (key, value) in incoming {
        if let Some(prop) = props.get(&key).and_then(Value::as_object) {
            if secrets.contains(&key) {
                if clear_set.contains(key.as_str()) {
                    continue;
                }
                if value.is_null() {
                    if let Some(prev) = existing.get(&key) {
                        out.insert(key, prev.clone());
                    }
                    continue;
                }
            } else if value.is_null() {
                // Omitting / null clears an optional non-secret property.
                continue;
            }
            validate_property_value(&key, prop, &value, true)?;
            out.insert(key, value);
        } else if allow_extra {
            if !value.is_null() {
                out.insert(key, value);
            }
        } else {
            return Err(invalid(
                &key,
                "unknown_config_property",
                format!("unknown config property '{key}'"),
            ));
        }
    }

    // Preserve previously saved secrets that the caller omitted (unless explicitly cleared).
    for key in &secrets {
        if !clear_set.contains(key.as_str())
            && !out.contains_key(key)
            && let Some(prev) = existing.get(key)
        {
            out.insert(key.clone(), prev.clone());
        }
    }

    if let Some(required) = schema.get("required").and_then(Value::as_array) {
        for req in required.iter().filter_map(Value::as_str) {
            let has_default = props.get(req).and_then(|p| p.get("default")).is_some();
            if !out.contains_key(req) && !has_default {
                return Err(invalid(
                    req,
                    "missing_required_config",
                    format!("missing required config property '{req}'"),
                ));
            }
        }
    }
    Ok(out)
}

fn check_existing_config_compatibility(
    schema: Option<&Value>,
    existing: &Map<String, Value>,
) -> Vec<String> {
    let Some(props) = schema
        .and_then(|s| s.get("properties"))
        .and_then(Value::as_object)
    else {
        return Vec::new();
    };
    let allow_extra = schema
        .and_then(|s| s.get("additionalProperties"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut warnings = Vec::new();
    for (key, value) in existing {
        if let Some(prop) = props.get(key).and_then(Value::as_object) {
            if validate_property_value(key, prop, value, true).is_err() {
                warnings.push(format!("config_incompatible:{key}"));
            }
        } else if !allow_extra {
            warnings.push(format!("config_unknown_key:{key}"));
        }
    }
    warnings
}

fn render_config_view(id: &str, schema: Option<&Value>, doc: &ConfigDocument) -> Value {
    let secrets = secret_keys(schema);
    let mut redacted = BTreeMap::new();
    let mut configured_secrets = Vec::new();
    for (key, value) in &doc.values {
        if secrets.contains(key) {
            redacted.insert(key.clone(), Value::Null);
            configured_secrets.push(key.clone());
        } else {
            redacted.insert(key.clone(), value.clone());
        }
    }
    let mut defaults = Map::new();
    if let Some(props) = schema
        .and_then(|s| s.get("properties"))
        .and_then(Value::as_object)
    {
        for (key, prop) in props {
            if let Some(default) = prop.get("default")
                && !secrets.contains(key)
            {
                defaults.insert(key.clone(), default.clone());
            }
        }
    }
    json!({
        "id": id,
        "revision": doc.revision,
        "schema": schema,
        "values": redacted,
        "defaults": defaults,
        "configured_secrets": configured_secrets,
        "updated_at": doc.updated_at,
    })
}

pub fn validate_plugin_id(id: &str) -> Result<(), RpcError> {
    let bytes = id.as_bytes();
    if bytes.is_empty()
        || bytes.len() > 64
        || id.contains("..")
        || !bytes[0].is_ascii_lowercase() && !bytes[0].is_ascii_digit()
        || !bytes.iter().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-')
        })
    {
        return Err(invalid(
            "id",
            "invalid_plugin_id",
            "plugin id must match ^[a-z0-9][a-z0-9._-]{0,63}$ without '..'",
        ));
    }
    Ok(())
}

fn valid_env_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 128
        && (bytes[0].is_ascii_alphabetic() || bytes[0] == b'_')
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || *b == b'_')
}

fn has_control(text: &str) -> bool {
    text.chars().any(char::is_control)
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

fn now_rfc3339() -> String {
    Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

fn parse_params<T: for<'de> Deserialize<'de>>(params: Value) -> Result<T, RpcError> {
    if !params.is_object() {
        return Err(RpcError::invalid_params("params must be an object"));
    }
    serde_json::from_value(params).map_err(|error| RpcError::invalid_params(error.to_string()))
}

fn check_revision(actual: u64, expected: Option<u64>, code: &'static str) -> Result<(), RpcError> {
    if let Some(expected) = expected
        && actual != expected
    {
        return Err(
            RpcError::new(wire::CONFLICT, "revision mismatch").with_data(json!({
                "code": code,
                "expected": expected,
                "actual": actual,
            })),
        );
    }
    Ok(())
}

fn invalid(field: &str, code: &str, message: impl Into<String>) -> RpcError {
    RpcError::invalid_params(message.into()).with_data(json!({"field": field, "code": code}))
}

fn not_found_error(id: &str) -> RpcError {
    RpcError::new(wire::CONFLICT, format!("plugin '{id}' is not installed"))
        .with_data(json!({"code": "plugin_not_found", "id": id}))
}

fn protected_error(id: &str) -> RpcError {
    RpcError::new(
        wire::CONFLICT,
        format!("built-in plugin '{id}' is protected"),
    )
    .with_data(json!({"code": "plugin_protected", "id": id}))
}

fn storage_error(code: &'static str) -> RpcError {
    RpcError::new(wire::STORAGE_ERROR, "plugin storage error").with_data(json!({"code": code}))
}

fn map_settings_file_error(error: settings_file::Error, prefix: &str) -> RpcError {
    if matches!(error, settings_file::Error::Oversized) {
        return RpcError::invalid_params("plugin data exceeds maximum supported size")
            .with_data(json!({"code": format!("{prefix}_oversized")}));
    }
    RpcError::new(wire::STORAGE_ERROR, "plugin data could not be persisted")
        .with_data(json!({"code": format!("{prefix}_{}", error.kind_without_durability())}))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EmptyParams {}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct IdParams {
    id: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct InspectParams {
    path: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct InstallParams {
    path: String,
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    expected_revision: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UninstallParams {
    id: String,
    confirm: bool,
    #[serde(default)]
    expected_revision: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ToggleParams {
    id: String,
    #[serde(default)]
    expected_revision: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateParams {
    id: String,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    expected_revision: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ConfigSetParams {
    id: String,
    values: Map<String, Value>,
    #[serde(default)]
    clear_secrets: Vec<String>,
    #[serde(default)]
    expected_revision: Option<u64>,
}

#[cfg(test)]
#[path = "../tests/unit/plugin_registry.rs"]
mod tests;

#[cfg(test)]
mod command_warning_tests {
    use super::*;
    use serde_json::json;
    use std::fs;
    use std::path::Path;

    fn warnings_for(source_dir: &Path, command: &str) -> Vec<String> {
        let value = json!({
            "id": "relative-command",
            "name": "Relative Command",
            "version": "0.1.0",
            "kind": "tool",
            "command": command,
        });
        let mut manifest: PluginManifest = serde_json::from_value(value).unwrap();
        validate_and_normalize_manifest(&mut manifest, source_dir).unwrap()
    }

    #[test]
    fn missing_command_checks_relative_paths_against_source_dir() {
        let root = tempfile::tempdir().unwrap();
        let source_dir = root.path().join("plugin");
        fs::create_dir_all(&source_dir).unwrap();
        for command in ["./x", "../x", ".\\x", "..\\x", "bin\\x", "bin/x"] {
            let target = source_dir.join(command);
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(&target, b"fixture").unwrap();
            let warnings = warnings_for(&source_dir, command);
            assert!(
                !warnings
                    .iter()
                    .any(|warning| warning.starts_with("missing_command:")),
                "command {command:?} should resolve in source_dir, got {warnings:?}"
            );
        }
        let warnings = warnings_for(&source_dir, "bin/missing");
        assert_eq!(warnings, vec!["missing_command: bin/missing"]);
        assert!(warnings_for(&source_dir, "missing-tool").is_empty());
    }

    #[cfg(windows)]
    #[test]
    fn windows_missing_command_accepts_exe_extension_fallback() {
        let root = tempfile::tempdir().unwrap();
        let source_dir = root.path().join("plugin");
        fs::create_dir_all(source_dir.join("bin")).unwrap();
        fs::write(source_dir.join("bin").join("tool.exe"), b"fixture").unwrap();
        assert!(warnings_for(&source_dir, "bin\\tool").is_empty());
        assert!(warnings_for(&source_dir, "bin/tool").is_empty());
        assert_eq!(
            warnings_for(&source_dir, "bin\\absent"),
            vec!["missing_command: bin\\absent"]
        );
    }
}
