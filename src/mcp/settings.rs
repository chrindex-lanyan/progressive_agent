//! MCP server configuration, validation, and atomic overlay persistence.
//!
//! Startup TOML (`[mcp.servers.<id>]`) provides the immutable baseline; online
//! changes persist to `<data_dir>/mcp-servers.json` (0600, revision CAS).
//! Direct HTTP bearer tokens are stored in separate 0600 files under
//! `<data_dir>/mcp-keys/` and never echoed back through settings APIs.
use crate::wire::{CONFLICT, RpcError, STORAGE_ERROR};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;
use url::Url;

pub const MAX_MCP_SERVERS: usize = 32;
pub const DEFAULT_MCP_TIMEOUT_MS: u64 = 30_000;
pub const MIN_MCP_TIMEOUT_MS: u64 = 1_000;
pub const MAX_MCP_TIMEOUT_MS: u64 = 300_000;

const OVERLAY_VERSION: u32 = 1;
const OVERLAY_FILE: &str = "mcp-servers.json";
const KEYS_DIR: &str = "mcp-keys";
const MAX_OVERLAY_BYTES: u64 = 1024 * 1024;
const MAX_SERVER_ID_LEN: usize = 48;
pub(super) const MAX_DISPLAY_NAME_CHARS: usize = 80;
const MAX_COMMAND_BYTES: usize = 4_096;
const MAX_ARGS: usize = 64;
const MAX_ARG_BYTES: usize = 4_096;
const MAX_ENV_ENTRIES: usize = 64;
const MAX_ENV_VALUE_BYTES: usize = 4_096;
const MAX_HEADERS: usize = 32;
const MAX_HEADER_NAME_BYTES: usize = 128;
const MAX_HEADER_VALUE_BYTES: usize = 4_096;
const MAX_URL_BYTES: usize = 2_048;
const MAX_SECRET_BYTES: usize = 8_192;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpTransportKind {
    #[default]
    Stdio,
    Http,
}

impl McpTransportKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Stdio => "stdio",
            Self::Http => "http",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum McpSettingsSource {
    Toml,
    Overlay,
}

impl McpSettingsSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Toml => "toml",
            Self::Overlay => "settings",
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct McpSettings {
    pub servers: BTreeMap<String, McpServerConfig>,
}

impl McpSettings {
    pub fn validate(&self) -> Result<(), String> {
        if self.servers.len() > MAX_MCP_SERVERS {
            return Err(format!(
                "mcp.servers cannot exceed {MAX_MCP_SERVERS} entries"
            ));
        }
        for (id, server) in &self.servers {
            server.validate(id)?;
        }
        Ok(())
    }

    pub fn bearer_token_file_paths(&self) -> Vec<PathBuf> {
        self.servers
            .values()
            .filter_map(|cfg| cfg.bearer_token_file.clone())
            .collect()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct McpServerConfig {
    /// Operator-facing only. Tool names and credentials use the server ID.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    /// Transport type (`stdio` or `http`). If omitted, inferred from `url` vs `command`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transport: Option<McpTransportKind>,
    pub enabled: bool,
    /// Executable path or program name for `stdio` transport.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    /// Arguments for `stdio` transport.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    /// Optional working directory for `stdio` transport.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// Extra environment variables for `stdio` transport.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    /// Endpoint URL for `http` transport (Streamable HTTP, with legacy HTTP+SSE fallback).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// Additional HTTP headers (excluding managed bearer token).
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
    /// Environment variable name holding a Bearer token for `http` transport.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bearer_token_env: Option<String>,
    /// Path to a 0600 file holding a Bearer token for `http` transport.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bearer_token_file: Option<PathBuf>,
    /// Per-request timeout in milliseconds (default 30_000, range 1_000..=300_000).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
}

impl Default for McpServerConfig {
    fn default() -> Self {
        Self {
            display_name: None,
            transport: None,
            enabled: true,
            command: None,
            args: Vec::new(),
            cwd: None,
            env: BTreeMap::new(),
            url: None,
            headers: BTreeMap::new(),
            bearer_token_env: None,
            bearer_token_file: None,
            timeout_ms: None,
        }
    }
}

impl McpServerConfig {
    pub fn resolved_transport(&self) -> McpTransportKind {
        if let Some(kind) = self.transport {
            kind
        } else if self.url.as_deref().is_some_and(|u| !u.trim().is_empty()) {
            McpTransportKind::Http
        } else {
            McpTransportKind::Stdio
        }
    }

    pub fn effective_timeout(&self) -> Duration {
        Duration::from_millis(self.timeout_ms.unwrap_or(DEFAULT_MCP_TIMEOUT_MS))
    }

    pub(super) fn same_connection(&self, other: &Self) -> bool {
        // The editor writes resolved values even when the TOML used implicit defaults.
        let normalized = |cfg: &Self| Self {
            display_name: None,
            transport: Some(cfg.resolved_transport()),
            timeout_ms: Some(cfg.timeout_ms.unwrap_or(DEFAULT_MCP_TIMEOUT_MS)),
            ..cfg.clone()
        };
        self == other || normalized(self) == normalized(other)
    }

    pub fn validate(&self, id: &str) -> Result<(), String> {
        validate_server_id(id)?;
        if self
            .display_name
            .as_deref()
            .is_some_and(|name| has_ctrl(name) || name.chars().count() > MAX_DISPLAY_NAME_CHARS)
        {
            return Err(format!("mcp server '{id}': invalid display_name"));
        }
        if let Some(ms) = self.timeout_ms
            && !(MIN_MCP_TIMEOUT_MS..=MAX_MCP_TIMEOUT_MS).contains(&ms)
        {
            return Err(format!(
                "mcp server '{id}': timeout_ms must be between {MIN_MCP_TIMEOUT_MS} and {MAX_MCP_TIMEOUT_MS}"
            ));
        }
        match self.resolved_transport() {
            McpTransportKind::Stdio => {
                let cmd = self
                    .command
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        format!("mcp server '{id}': stdio transport requires command")
                    })?;
                if cmd.len() > MAX_COMMAND_BYTES || has_ctrl(cmd) {
                    return Err(format!("mcp server '{id}': invalid command"));
                }
                if self.args.len() > MAX_ARGS {
                    return Err(format!(
                        "mcp server '{id}': args cannot exceed {MAX_ARGS} items"
                    ));
                }
                for arg in &self.args {
                    if arg.len() > MAX_ARG_BYTES || arg.contains('\0') {
                        return Err(format!("mcp server '{id}': invalid argument"));
                    }
                }
                if let Some(cwd) = self.cwd.as_deref() {
                    let trimmed = cwd.trim();
                    if trimmed.is_empty() || trimmed.len() > MAX_COMMAND_BYTES || has_ctrl(trimmed)
                    {
                        return Err(format!("mcp server '{id}': invalid cwd"));
                    }
                }
                if self.env.len() > MAX_ENV_ENTRIES {
                    return Err(format!(
                        "mcp server '{id}': env cannot exceed {MAX_ENV_ENTRIES} entries"
                    ));
                }
                for (k, v) in &self.env {
                    if !is_valid_env_name(k) {
                        return Err(format!(
                            "mcp server '{id}': invalid env variable name '{k}'"
                        ));
                    }
                    if v.len() > MAX_ENV_VALUE_BYTES || v.contains('\0') {
                        return Err(format!("mcp server '{id}': invalid env value for '{k}'"));
                    }
                }
            }
            McpTransportKind::Http => {
                let raw_url = self
                    .url
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| format!("mcp server '{id}': http transport requires url"))?;
                if raw_url.len() > MAX_URL_BYTES || has_ctrl(raw_url) {
                    return Err(format!("mcp server '{id}': invalid url"));
                }
                let parsed =
                    Url::parse(raw_url).map_err(|_| format!("mcp server '{id}': malformed url"))?;
                if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
                    return Err(format!(
                        "mcp server '{id}': url must use http:// or https:// with a valid host"
                    ));
                }
                if self.headers.len() > MAX_HEADERS {
                    return Err(format!(
                        "mcp server '{id}': headers cannot exceed {MAX_HEADERS} entries"
                    ));
                }
                for (name, val) in &self.headers {
                    if name.is_empty()
                        || name.len() > MAX_HEADER_NAME_BYTES
                        || !name
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
                    {
                        return Err(format!(
                            "mcp server '{id}': invalid HTTP header name '{name}'"
                        ));
                    }
                    if val.len() > MAX_HEADER_VALUE_BYTES || has_ctrl(val) {
                        return Err(format!(
                            "mcp server '{id}': invalid HTTP header value for '{name}'"
                        ));
                    }
                }
                if let Some(env_name) = self.bearer_token_env.as_deref()
                    && !is_valid_env_name(env_name)
                {
                    return Err(format!(
                        "mcp server '{id}': invalid bearer_token_env '{env_name}'"
                    ));
                }
                if let Some(path) = self.bearer_token_file.as_deref() {
                    let s = path
                        .to_str()
                        .ok_or_else(|| format!("mcp server '{id}': non-UTF-8 bearer_token_file"))?;
                    if !path.is_absolute() || s.len() > MAX_COMMAND_BYTES || has_ctrl(s) {
                        return Err(format!(
                            "mcp server '{id}': bearer_token_file must be an absolute path"
                        ));
                    }
                }
            }
        }
        Ok(())
    }

    /// Resolve optional Bearer token for HTTP transport without logging or caching plaintext.
    pub fn resolve_bearer_token(&self) -> Result<Option<String>, String> {
        if let Some(env_name) = self.bearer_token_env.as_deref().filter(|s| !s.is_empty()) {
            let value = std::env::var(env_name)
                .map_err(|_| format!("environment variable '{env_name}' is not set"))?;
            let trimmed = value.trim();
            if trimmed.is_empty() {
                return Err(format!("environment variable '{env_name}' is empty"));
            }
            if trimmed.len() > MAX_SECRET_BYTES || has_ctrl(trimmed) {
                return Err(format!(
                    "environment variable '{env_name}' contains an invalid token"
                ));
            }
            return Ok(Some(trimmed.to_owned()));
        }
        if let Some(path) = self.bearer_token_file.as_deref() {
            let raw = read_private_token_file(path)?;
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Ok(None);
            }
            if has_ctrl(trimmed) {
                return Err("configured bearer token file contains invalid characters".to_owned());
            }
            return Ok(Some(trimmed.to_owned()));
        }
        Ok(None)
    }

    pub fn bearer_token_source(&self) -> &'static str {
        if self
            .bearer_token_env
            .as_deref()
            .is_some_and(|s| !s.is_empty())
        {
            "env"
        } else if self.bearer_token_file.is_some() {
            "file"
        } else {
            "none"
        }
    }

    pub fn to_public_json(&self, id: &str) -> Value {
        let transport = self.resolved_transport();
        let token_source = self.bearer_token_source();
        json!({
            "id": id,
            "display_name": self.display_name,
            "transport": transport.as_str(),
            "enabled": self.enabled,
            "command": self.command,
            "args": self.args,
            "cwd": self.cwd,
            "env": self.env,
            "url": self.url,
            "headers": self.headers,
            "bearer_token_env": self.bearer_token_env,
            "bearer_token_source": token_source,
            "has_bearer_token": token_source != "none",
            "timeout_ms": self.timeout_ms.unwrap_or(DEFAULT_MCP_TIMEOUT_MS),
        })
    }
}

/// Write-only input item accepted by `mcp.settings.save` and `mcp.server.refresh` (draft).
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct McpServerSaveInput {
    pub id: String,
    /// Omission preserves the existing label for older clients. Empty clears it.
    pub display_name: Option<String>,
    pub transport: Option<McpTransportKind>,
    pub enabled: Option<bool>,
    pub command: Option<String>,
    pub args: Option<Vec<String>>,
    pub cwd: Option<String>,
    pub env: Option<BTreeMap<String, String>>,
    pub url: Option<String>,
    pub headers: Option<BTreeMap<String, String>>,
    pub bearer_token_env: Option<String>,
    /// Write-only plaintext token stored as a managed 0600 file on save.
    pub bearer_token: Option<String>,
    pub clear_bearer_token: Option<bool>,
    pub timeout_ms: Option<u64>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SavedOverlay {
    version: u32,
    revision: u64,
    servers: BTreeMap<String, McpServerConfig>,
}

pub struct McpSettingsStore {
    data_dir: PathBuf,
    base: McpSettings,
    effective: McpSettings,
    source: McpSettingsSource,
    revision: u64,
    warning: Option<String>,
}

impl McpSettingsStore {
    pub fn load(data_dir: PathBuf, base: McpSettings) -> Self {
        let abs_data_dir = if data_dir.is_absolute() {
            data_dir
        } else {
            std::env::current_dir()
                .map(|cwd| cwd.join(&data_dir))
                .unwrap_or(data_dir)
        };
        let mut store = Self {
            data_dir: abs_data_dir,
            effective: base.clone(),
            base,
            source: McpSettingsSource::Toml,
            revision: 0,
            warning: None,
        };
        store.reload_from_disk();
        store
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    pub fn effective(&self) -> &McpSettings {
        &self.effective
    }

    pub fn source(&self) -> McpSettingsSource {
        self.source
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn warning(&self) -> Option<&str> {
        self.warning.as_deref()
    }

    fn overlay_path(&self) -> PathBuf {
        self.data_dir.join(OVERLAY_FILE)
    }

    fn keys_dir(&self) -> PathBuf {
        self.data_dir.join(KEYS_DIR)
    }

    fn managed_key_path(&self, id: &str, revision: u64) -> PathBuf {
        self.keys_dir().join(format!("{id}-r{revision}.key"))
    }

    pub fn reload_from_disk(&mut self) {
        let path = self.overlay_path();
        if !path.exists() {
            self.effective = self.base.clone();
            self.source = McpSettingsSource::Toml;
            self.revision = 0;
            self.warning = None;
            return;
        }
        match read_overlay(&path) {
            Ok(saved) => {
                self.effective = McpSettings {
                    servers: saved.servers,
                };
                self.source = McpSettingsSource::Overlay;
                self.revision = saved.revision;
                self.warning = None;
            }
            Err(err) => {
                self.effective = self.base.clone();
                self.source = McpSettingsSource::Toml;
                self.revision = 0;
                self.warning = Some(format!(
                    "Ignored invalid {OVERLAY_FILE}; falling back to startup config ({err})"
                ));
            }
        }
    }

    /// Build a validated `McpServerConfig` from a save/draft input without modifying disk.
    pub fn build_draft_config(
        &self,
        input: &McpServerSaveInput,
    ) -> Result<(String, McpServerConfig, Option<String>), RpcError> {
        let id = input.id.trim().to_owned();
        validate_server_id(&id).map_err(RpcError::invalid_params)?;
        let prev = self.effective.servers.get(&id);
        let transport = input.transport.or_else(|| {
            if input.url.as_deref().is_some_and(|s| !s.trim().is_empty()) {
                Some(McpTransportKind::Http)
            } else {
                Some(McpTransportKind::Stdio)
            }
        });
        let enabled = input.enabled.unwrap_or(true);
        let timeout_ms = input.timeout_ms.filter(|&ms| ms != DEFAULT_MCP_TIMEOUT_MS);

        let mut cfg = McpServerConfig {
            display_name: match input.display_name.as_deref() {
                Some(value) => clean_opt(Some(value)),
                None => prev.and_then(|server| server.display_name.clone()),
            },
            transport,
            enabled,
            timeout_ms,
            ..McpServerConfig::default()
        };
        let mut inline_secret: Option<String> = None;

        match cfg.resolved_transport() {
            McpTransportKind::Stdio => {
                cfg.command = clean_opt(input.command.as_deref());
                cfg.args = input.args.clone().unwrap_or_default();
                cfg.cwd = clean_opt(input.cwd.as_deref());
                cfg.env = input.env.clone().unwrap_or_default();
            }
            McpTransportKind::Http => {
                cfg.url = clean_opt(input.url.as_deref());
                cfg.headers = input.headers.clone().unwrap_or_default();
                let env_name = clean_opt(input.bearer_token_env.as_deref());
                let raw_secret = clean_opt(input.bearer_token.as_deref());
                let clear = input.clear_bearer_token.unwrap_or(false);
                if let Some(secret) = raw_secret {
                    if secret.len() > MAX_SECRET_BYTES || has_ctrl(&secret) {
                        return Err(RpcError::invalid_params(format!(
                            "mcp server '{id}': invalid bearer_token"
                        )));
                    }
                    cfg.bearer_token_env = None;
                    inline_secret = Some(secret);
                } else if let Some(env_name) = env_name {
                    cfg.bearer_token_env = Some(env_name);
                    cfg.bearer_token_file = None;
                } else if clear {
                    cfg.bearer_token_env = None;
                    cfg.bearer_token_file = None;
                } else if let Some(prev_cfg) = prev {
                    cfg.bearer_token_file = prev_cfg.bearer_token_file.clone();
                }
            }
        }
        cfg.validate(&id).map_err(RpcError::invalid_params)?;
        Ok((id, cfg, inline_secret))
    }

    pub fn save(
        &mut self,
        expected_revision: u64,
        inputs: Vec<McpServerSaveInput>,
    ) -> Result<(), RpcError> {
        if expected_revision != self.revision {
            return Err(RpcError::new(
                CONFLICT,
                format!(
                    "mcp settings revision mismatch: expected {expected_revision}, current {}",
                    self.revision
                ),
            )
            .with_data(json!({
                "code": "mcp_settings_revision_mismatch",
                "current_revision": self.revision,
            })));
        }
        if inputs.len() > MAX_MCP_SERVERS {
            return Err(RpcError::invalid_params(format!(
                "mcp servers cannot exceed {MAX_MCP_SERVERS} entries"
            )));
        }

        let next_revision = self.revision.saturating_add(1);
        let mut servers = BTreeMap::new();
        let mut pending_secrets: Vec<(PathBuf, String)> = Vec::new();
        for input in &inputs {
            let (id, mut cfg, secret) = self.build_draft_config(input)?;
            if servers.contains_key(&id) {
                return Err(RpcError::invalid_params(format!(
                    "duplicate mcp server id '{id}'"
                )));
            }
            if let Some(token) = secret {
                let key_path = self.managed_key_path(&id, next_revision);
                cfg.bearer_token_file = Some(key_path.clone());
                pending_secrets.push((key_path, token));
            }
            servers.insert(id, cfg);
        }

        // Write any new managed bearer token files atomically with 0600 before saving overlay.
        if !pending_secrets.is_empty() {
            ensure_private_dir(&self.data_dir)?;
            let keys_dir = self.keys_dir();
            ensure_private_dir(&keys_dir)?;
            for (key_path, token) in &pending_secrets {
                write_private_file(key_path, token.as_bytes())?;
            }
        }
        let overlay = SavedOverlay {
            version: OVERLAY_VERSION,
            revision: next_revision,
            servers: servers.clone(),
        };
        let bytes = serde_json::to_vec_pretty(&overlay).map_err(|err| {
            RpcError::new(STORAGE_ERROR, format!("serialize mcp settings: {err}"))
        })?;
        ensure_private_dir(&self.data_dir)?;
        write_private_file(&self.overlay_path(), &bytes)?;

        self.effective = McpSettings { servers };
        self.source = McpSettingsSource::Overlay;
        self.revision = next_revision;
        self.warning = None;
        self.prune_unused_managed_keys();
        Ok(())
    }

    pub fn reset(&mut self, expected_revision: u64) -> Result<(), RpcError> {
        if expected_revision != self.revision {
            return Err(RpcError::new(
                CONFLICT,
                format!(
                    "mcp settings revision mismatch: expected {expected_revision}, current {}",
                    self.revision
                ),
            )
            .with_data(json!({
                "code": "mcp_settings_revision_mismatch",
                "current_revision": self.revision,
            })));
        }
        let path = self.overlay_path();
        if path.exists() {
            fs::remove_file(&path).map_err(|err| {
                RpcError::new(STORAGE_ERROR, format!("remove mcp overlay failed: {err}"))
            })?;
        }
        self.effective = self.base.clone();
        self.source = McpSettingsSource::Toml;
        self.revision = 0;
        self.warning = None;
        self.prune_unused_managed_keys();
        Ok(())
    }

    fn prune_unused_managed_keys(&self) {
        let keys_dir = self.keys_dir();
        let Ok(entries) = fs::read_dir(&keys_dir) else {
            return;
        };
        let referenced: BTreeSet<PathBuf> = self
            .effective
            .servers
            .values()
            .filter_map(|s| s.bearer_token_file.clone())
            .collect();
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) == Some("key")
                && !referenced.contains(&path)
            {
                let _ = fs::remove_file(&path);
            }
        }
    }
}

pub fn validate_server_id(id: &str) -> Result<(), String> {
    if id.is_empty() || id.len() > MAX_SERVER_ID_LEN {
        return Err(format!(
            "mcp server id must be 1..={MAX_SERVER_ID_LEN} characters"
        ));
    }
    if id.contains("__") {
        return Err("mcp server id cannot contain '__'".to_owned());
    }
    if !id
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(format!(
            "mcp server id '{id}' may only contain ASCII letters, digits, '-' and '_'"
        ));
    }
    Ok(())
}

fn is_valid_env_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == b'_') || name.len() > 256 {
        return false;
    }
    bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn has_ctrl(s: &str) -> bool {
    s.bytes().any(|b| b < 0x20 || b == 0x7f)
}

fn clean_opt(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn read_overlay(path: &Path) -> Result<SavedOverlay, String> {
    let meta = fs::metadata(path).map_err(|e| e.to_string())?;
    if !meta.is_file() || meta.len() > MAX_OVERLAY_BYTES {
        return Err("overlay file is not a regular file or exceeds size limit".to_owned());
    }
    let bytes = fs::read(path).map_err(|e| e.to_string())?;
    let saved: SavedOverlay = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
    if saved.version != OVERLAY_VERSION {
        return Err(format!("unsupported overlay version {}", saved.version));
    }
    let settings = McpSettings {
        servers: saved.servers.clone(),
    };
    settings.validate()?;
    Ok(saved)
}

fn ensure_private_dir(path: &Path) -> Result<(), RpcError> {
    fs::create_dir_all(path)
        .map_err(|err| RpcError::new(STORAGE_ERROR, format!("create directory failed: {err}")))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

fn write_private_file(path: &Path, bytes: &[u8]) -> Result<(), RpcError> {
    let parent = path
        .parent()
        .ok_or_else(|| RpcError::new(STORAGE_ERROR, "invalid target path"))?;
    let tmp_name = format!(
        ".{}.{}.tmp",
        path.file_name().and_then(|n| n.to_str()).unwrap_or("mcp"),
        uuid::Uuid::new_v4()
    );
    let tmp_path = parent.join(tmp_name);
    #[cfg(windows)]
    let mut file = crate::platform::create_private_file(&tmp_path, false)
        .map_err(|err| RpcError::new(STORAGE_ERROR, format!("create temp file failed: {err}")))?;
    #[cfg(not(windows))]
    let mut file = {
        let mut opts = fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        opts.open(&tmp_path).map_err(|err| {
            RpcError::new(STORAGE_ERROR, format!("create temp file failed: {err}"))
        })?
    };
    let write_res = file.write_all(bytes).and_then(|_| file.sync_all());
    drop(file);
    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(RpcError::new(
            STORAGE_ERROR,
            format!("write mcp file failed: {err}"),
        ));
    }
    if let Err(err) = crate::platform::replace_file(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(RpcError::new(
            STORAGE_ERROR,
            format!("commit mcp file failed: {err}"),
        ));
    }
    Ok(())
}

fn read_private_token_file(path: &Path) -> Result<String, String> {
    use std::io::Read;
    if let Ok(sym_meta) = fs::symlink_metadata(path)
        && crate::platform::is_reparse_point(&sym_meta)
    {
        return Err("configured bearer token file must not be a symlink".to_owned());
    }
    let file = crate::platform::open_no_follow_read(path)
        .map_err(|_| "configured bearer token file cannot be read".to_owned())?;
    let meta = file
        .metadata()
        .map_err(|_| "configured bearer token file cannot be read".to_owned())?;
    if !meta.is_file()
        || crate::platform::is_reparse_point(&meta)
        || meta.len() > MAX_SECRET_BYTES as u64
    {
        return Err("configured bearer token file is invalid or too large".to_owned());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = meta.permissions().mode() & 0o777;
        if mode != 0o600 {
            return Err("configured bearer token file must have 0600 permissions".to_owned());
        }
    }
    #[cfg(windows)]
    {
        if crate::platform::file_hard_link_count(&file).ok() != Some(1) {
            return Err("configured bearer token file must not be multiply linked".to_owned());
        }
        if crate::platform::verify_private_handle_security(&file, false).is_err() {
            return Err(
                "configured bearer token file must have private Windows ACL permissions".to_owned(),
            );
        }
    }
    let mut buf = Vec::new();
    file.take((MAX_SECRET_BYTES as u64) + 1)
        .read_to_end(&mut buf)
        .map_err(|_| "configured bearer token file cannot be read".to_owned())?;
    if buf.len() > MAX_SECRET_BYTES {
        return Err("configured bearer token file is invalid or too large".to_owned());
    }
    String::from_utf8(buf)
        .map_err(|_| "configured bearer token file contains invalid UTF-8".to_owned())
}
