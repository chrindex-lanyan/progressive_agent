//! Durable Harness settings overlay at `<data_dir>/harness-settings.json`.
//!
//! The file contains only the editable runtime, prompt and tool scopes: no
//! provider catalog, credential reference, data directory, workspace root or
//! ingress configuration is ever written here, and no value from it is echoed
//! in an error. A missing file means `source=config`; an unusable file is
//! reported with a static code and startup falls back to the validated
//! TOML/ENV values, leaving the file in place for inspection.
//!
//! Writes are strict JSON, bounded to 1 MiB, published atomically with mode
//! 0600 (temporary file + fsync + rename + directory fsync), and only a
//! complete file becomes visible. Reset removes the overlay and returns to the
//! startup baseline retained by the caller.

use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::prompts::PromptSettings;
use crate::runtime::RuntimeSettings;
use crate::tools::ToolSettings;

/// File name relative to the storage data directory. Clients receive the name,
/// never a resolved filesystem path.
pub const SETTINGS_FILE: &str = "harness-settings.json";
/// Fixed file schema version. Unknown versions are rejected, not guessed.
pub const SETTINGS_VERSION: u32 = 1;
/// Upper bound for the parsed file and for one atomic publication.
pub const MAX_SETTINGS_BYTES: usize = 1024 * 1024;
const TEMPORARY_PREFIX: &str = ".harness-settings.pending-";

/// Where the live effective settings came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HarnessSource {
    /// The durable settings file below the data directory.
    Settings,
    /// The TOML/ENV configuration loaded at startup (no valid overlay).
    Config,
}

impl HarnessSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Settings => "settings",
            Self::Config => "config",
        }
    }
}

/// Static, non-secret file diagnostics. The kind never contains a path, a
/// configured value or file content.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SettingsError {
    kind: &'static str,
}

impl SettingsError {
    const fn new(kind: &'static str) -> Self {
        Self { kind }
    }

    pub fn kind(self) -> &'static str {
        self.kind
    }

    /// Static warning code for `harness.settings.get`. Kind is one of a fixed
    /// set, so this never exposes configuration values.
    pub fn warning_code(self) -> String {
        format!("settings_file_{}", self.kind)
    }
}

impl fmt::Display for SettingsError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "harness settings file is {}", self.kind)
    }
}

impl std::error::Error for SettingsError {}

/// The three editable scopes. Every save is a full replacement; partial
/// patches are not accepted.
#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct EditableSettings {
    pub runtime: RuntimeSettings,
    pub prompts: PromptSettings,
    pub tools: ToolSettings,
}

/// Static field-level INVALID_PARAMS. The section and field names are fixed
/// contract identifiers and the code is a fixed identifier; no configured value
/// or file content is echoed.
fn field_error(
    section: &'static str,
    field: &'static str,
    code: &'static str,
    message: &'static str,
) -> crate::wire::RpcError {
    crate::wire::RpcError::invalid_params(message).with_data(serde_json::json!({
        "section": section,
        "field": field,
        "code": code,
    }))
}

fn range_error(section: &'static str, field: &'static str) -> crate::wire::RpcError {
    field_error(
        section,
        field,
        "out_of_range",
        "harness settings value is outside supported bounds",
    )
}

impl EditableSettings {
    /// Field-level validation used by the save RPC. Each failure carries only a
    /// static section/field/code triple and a generic message.
    pub fn validate_rpc(&self) -> Result<(), crate::wire::RpcError> {
        macro_rules! ranged {
            ($condition:expr, $section:expr, $field:expr) => {
                if !$condition {
                    return Err(range_error($section, $field));
                }
            };
        }
        let runtime = &self.runtime;
        runtime.cumulative.validate().map_err(|_| {
            field_error(
                "runtime",
                "cumulative",
                "invalid_budget",
                "invalid cumulative budget or model prices",
            )
        })?;
        ranged!(runtime.max_steps <= 10_000, "runtime", "max_steps");
        ranged!(
            runtime.max_tool_calls <= 100_000,
            "runtime",
            "max_tool_calls"
        );
        ranged!(runtime.max_requests <= 100_000, "runtime", "max_requests");
        ranged!(
            (1..=604_800).contains(&runtime.max_turn_seconds),
            "runtime",
            "max_turn_seconds"
        );
        ranged!(
            runtime
                .context_budget_tokens
                .is_none_or(|value| (1..=16_777_216).contains(&value)),
            "runtime",
            "context_budget_tokens"
        );
        ranged!(
            (1..=100).contains(&runtime.empty_reply_limit),
            "runtime",
            "empty_reply_limit"
        );
        ranged!(
            runtime.model_retry_limit <= 10,
            "runtime",
            "model_retry_limit"
        );
        ranged!(
            (1..=2_592_000).contains(&runtime.approval_timeout_seconds),
            "runtime",
            "approval_timeout_seconds"
        );

        runtime
            .context_policy
            .validate()
            .map_err(|_| range_error("runtime", "context_policy.inspection_reasoning_bytes"))?;
        ranged!(
            (1..=100).contains(&runtime.tool_failure_help_threshold),
            "runtime",
            "tool_failure_help_threshold"
        );
        if let Some(field) = runtime.reminder_settings().invalid_threshold() {
            return Err(range_error("runtime", field));
        }
        let compaction = &runtime.compaction;
        ranged!(
            (2..=64).contains(&compaction.l1_keep_recent_messages),
            "runtime",
            "compaction.l1_keep_recent_messages"
        );
        ranged!(
            (512..=16_777_216).contains(&compaction.l1_min_result_bytes),
            "runtime",
            "compaction.l1_min_result_bytes"
        );
        ranged!(
            (256..=65_536).contains(&compaction.l1_preview_bytes),
            "runtime",
            "compaction.l1_preview_bytes"
        );
        ranged!(
            (50..=90).contains(&compaction.l1_head_ratio_pct),
            "runtime",
            "compaction.l1_head_ratio_pct"
        );
        ranged!(
            (1..=crate::compaction::MAX_TRANSFORMS).contains(&compaction.l1_max_transforms),
            "runtime",
            "compaction.l1_max_transforms"
        );
        ranged!(
            (1..=1_048_576).contains(&compaction.l1_min_savings_bytes),
            "runtime",
            "compaction.l1_min_savings_bytes"
        );
        if compaction.l1_preview_bytes > compaction.l1_min_result_bytes {
            return Err(field_error(
                "runtime",
                "compaction.l1_preview_bytes",
                "cross_field",
                "compaction.l1_preview_bytes must not exceed compaction.l1_min_result_bytes",
            ));
        }

        runtime.skills.validate().map_err(|_| {
            field_error(
                "runtime",
                "skills",
                "invalid",
                "invalid skill sources or disabled identities",
            )
        })?;

        for (field, prompt) in [
            ("global", self.prompts.global.as_ref()),
            ("workspace", self.prompts.workspace.as_ref()),
        ] {
            if prompt.is_some_and(|prompt| prompt.len() > 128 * 1024) {
                return Err(field_error(
                    "prompts",
                    field,
                    "too_large",
                    "harness prompt exceeds the supported size",
                ));
            }
        }

        self.tools.validate().map_err(|error| {
            field_error("tools", error.field(), error.reason(), error.message())
        })?;
        Ok(())
    }

    /// Structural and range validation for file/startup paths that only need a
    /// generic static failure. The save RPC uses validate_rpc for field data.
    pub fn validate(&self) -> Result<(), &'static str> {
        self.validate_rpc()
            .map_err(|_| "harness settings are outside supported bounds")
    }
}

/// Sections whose effective value differs from the startup baseline. Used by
/// the settings UI to show overridden badges without exposing file details.
pub fn overridden_sections(
    baseline: &EditableSettings,
    current: &EditableSettings,
) -> Vec<&'static str> {
    let mut sections = Vec::new();
    if serde_json::to_value(&baseline.runtime).ok() != serde_json::to_value(&current.runtime).ok() {
        sections.push("runtime");
    }
    if serde_json::to_value(&baseline.prompts).ok() != serde_json::to_value(&current.prompts).ok() {
        sections.push("prompts");
    }
    if !same_tools(&baseline.tools, &current.tools) {
        sections.push("tools");
    }
    sections
}

/// Machine-readable schema for the editable settings. It is static and
/// credential-free: descriptions mention units and cross-field rules but never
/// a configured value. GUI clients can render bounds without duplicating
/// validator constants.
pub fn schema() -> Value {
    let integer = |min: u64, max: u64, unit: &str, description: &str| {
        serde_json::json!({
            "type": "integer",
            "min": min,
            "max": max,
            "unit": unit,
            "description": description,
        })
    };
    let boolean =
        |description: &str| serde_json::json!({"type": "boolean", "description": description});
    let mut schema = serde_json::json!({
        "version": 1,
        "sections": ["runtime", "prompts", "tools"],
        "fields": {
            "runtime.max_steps": integer(0, 10_000, "steps", "Maximum admitted steps in one turn; 0 means no count cap for interactive runs."),
            "runtime.max_tool_calls": integer(0, 100_000, "calls", "Maximum tool calls in one turn; 0 means no count cap for interactive runs."),
            "runtime.max_requests": integer(0, 100_000, "requests", "Maximum provider requests in one turn; 0 means no count cap for interactive runs."),
            "runtime.cumulative.max_requests": {"type":"integer","nullable":true,"min":1,"max":1_000_000_000,"unit":"requests","description":"Session lifetime admissions including retries, summaries, approvals and members; null disables the cap."},
            "runtime.cumulative.max_tokens": {"type":"integer","nullable":true,"min":1,"max":1_000_000_000_000u64,"unit":"tokens","description":"Session lifetime token accounting with request byte plus output reservations; null disables the cap."},
            "runtime.cumulative.prices": {"type":"array","max_items":64,"description":"User supplied per-million input/output/cache prices with model selection, version and currency; frozen at admission, never a billing guarantee."},
            "runtime.max_turn_seconds": integer(1, 604_800, "seconds", "Wall-clock budget for one turn."),
            "runtime.context_budget_tokens": {"type":"integer","nullable":true,"min":1,"max":16_777_216,"unit":"tokens","description":"Optional operator input cap; null follows the selected model window and never enlarges it."},
            "runtime.empty_reply_limit": integer(1, 100, "replies", "Consecutive empty model replies tolerated before failing the turn."),
            "runtime.model_retry_limit": integer(0, 10, "retries", "Retries after a retryable model failure: transport, rate_limit, server, or HTTP 429/5xx. In-stream SSE error events use the same classification, so rate_limit/overloaded retry inside a healthy HTTP 200 stream. Incomplete, cancelled, protocol, configuration and policy failures are never retried."),
            "runtime.approval_timeout_seconds": integer(1, 2_592_000, "seconds", "Deadline for a human approval."),
            "runtime.skills.extra_dirs": {"type":"object","max_items":8,"description":"Named additional read-only Skills roots. Save absolute paths; aliases keep identities stable."},
            "runtime.skills.disabled": {"type":"array","description":"Source-qualified skill identities disabled for new steps."},
            "runtime.compaction.enabled": boolean("Enable context compaction for new steps (default on). Soft pressure estimates one token per four request bytes plus framing and uses min(80% of model context, window minus reserved output and 65,536 tokens, operator input cap). Compaction also starts at 90% of the conservative hard limit, even when no positive soft threshold exists. The hard limit remains unchanged."),
            "runtime.compaction.l1_enabled": boolean("Enable L1 result truncation when compaction is enabled."),
            "runtime.compaction.l2_enabled": boolean("Enable automatic and manual L2 summary compaction when compaction is enabled; false never calls the summary model."),
            "runtime.compaction.l1_keep_recent_messages": integer(2, 64, "messages", "Recent messages never compacted."),
            "runtime.compaction.l1_min_result_bytes": integer(512, 16_777_216, "bytes", "Minimum tool result size eligible for L1 compaction."),
            "runtime.compaction.l1_preview_bytes": integer(256, 65_536, "bytes", "Visible preview bytes kept around a compacted result; must not exceed l1_min_result_bytes."),
            "runtime.compaction.l1_head_ratio_pct": integer(50, 90, "percent", "Share of the preview kept from the head of a compacted result."),
            "runtime.compaction.l1_max_transforms": integer(1, 64, "items", "Maximum L1 transformations per request."),
            "runtime.compaction.l1_min_savings_bytes": integer(1, 1_048_576, "bytes", "Minimum byte savings for a transformation to be accepted."),
            "prompts.global": {
                "type": ["string", "null"],
                "max_bytes": 131_072,
                "nullable": true,
                "null_means": "builtin_default",
                "empty_string_means": "explicit_empty_override",
                "description": "Global system prompt overlay; null uses the built-in default, empty string is an intentional empty prompt.",
            },
            "prompts.workspace": {
                "type": ["string", "null"],
                "max_bytes": 131_072,
                "nullable": true,
                "null_means": "inherit_global",
                "empty_string_means": "explicit_empty_override",
                "description": "Workspace system prompt overlay; null falls through to global, empty string is an intentional empty prompt.",
            },
            "tools.timeout_ms": integer(1, 300_000, "milliseconds", "Per-executor command timeout."),
            "tools.preview_bytes": integer(1, 16_777_216, "bytes", "Preview size returned for a tool result; must not exceed max_output_bytes."),
            "tools.max_output_bytes": integer(1, 16_777_216, "bytes", "Maximum captured tool output."),
            "tools.max_file_bytes": integer(1, 67_108_864, "bytes", "Maximum file size a tool may read."),
            "tools.document_python": {
                "type": ["string", "null"], "must_be_absolute": true, "max_bytes": 4096,
                "description": "Optional absolute Python executable for the document plugin; preserve a virtualenv executable path. Null uses the discovered system Python. No dependency installation occurs.",
            },
            "tools.executors": {
                "type": "object",
                "max_entries": 64,
                "key_type": "executor_name",
                "description": "Named command executors; each requires an absolute program and a small allowlisted environment.",
            },
            "tools.executors.*.program": {
                "type": "string",
                "must_be_absolute": true,
                "description": "Absolute executable path; empty, relative and NUL-containing paths are rejected.",
            },
            "tools.executors.*.env_allowlist": {
                "type": "array",
                "items": "environment_variable_name",
                "max_items": 64,
                "description": "Safe inherited environment names; credential-like names and loader/debug variables are rejected.",
            },
        },
        "cross_field": [
            {
                "fields": ["runtime.compaction.l1_preview_bytes", "runtime.compaction.l1_min_result_bytes"],
                "rule": "less_or_equal",
                "code": "cross_field",
            },
            {
                "fields": ["tools.preview_bytes", "tools.max_output_bytes"],
                "rule": "less_or_equal",
                "code": "cross_field",
            },
        ],
    });
    schema["fields"]["runtime.context_policy.scenario"] = serde_json::json!({"type":"string","enum":["off","coding","document"],"description":"Opt-in scenario guidance frozen at the next step; never changes protocol state or tool permissions."});
    schema["fields"]["runtime.context_policy.explain_read_scope"] = boolean(
        "Ask the model to explain the sufficiency of local reads or necessity of whole-document reads.",
    );
    schema["fields"]["runtime.context_policy.inspection_reasoning_bytes"] = serde_json::json!({"type":"integer","nullable":true,"min":1024,"max":16_777_216,"unit":"UTF-8 bytes","description":"Optional canonical reasoning_content byte threshold; advisory only, never truncates or infers task complexity. Null disables it."});
    schema["fields"]["runtime.kb_wrapup_reminder"] = boolean(
        "Opt in to an additional KB checkpoint after qualifying interactive turns; disabled by default.",
    );
    schema["fields"]["runtime.tool_failure_help_threshold"] = integer(
        1,
        100,
        "failures",
        "Consecutive tool-layer failures before a help reminder; another reminder requires this many additional failures. Completed tools reset the streak; denials/cancellations are neutral.",
    );
    schema["fields"]["runtime.clock_notice_enabled"] = boolean(
        "Attach current time only at due main request boundaries; does not disable get_system_time.",
    );
    schema["fields"]["runtime.progress_reminder_enabled"] = boolean(
        "Inject due progress checkpoints at main request boundaries; does not disable progress tools or change saved reports.",
    );
    for (field, range, unit, description) in [
        (
            "runtime.clock_notice_interval_minutes",
            crate::context::REMINDER_MINUTES_RANGE,
            "minutes",
            "Minimum time between clock notices at main request boundaries. Never wakes a session.",
        ),
        (
            "runtime.progress_reminder_rounds",
            crate::progress::REMINDER_ROUNDS_RANGE,
            "rounds",
            "Started main runs since the last delivered progress reminder. Any threshold resets all three counts on delivery.",
        ),
        (
            "runtime.progress_reminder_steps",
            crate::progress::REMINDER_STEPS_RANGE,
            "steps",
            "Completed main model steps since the last delivered progress reminder, excluding progress-only maintenance.",
        ),
        (
            "runtime.progress_reminder_minutes",
            crate::context::REMINDER_MINUTES_RANGE,
            "minutes",
            "Elapsed time since the last delivered progress reminder. Checked at a main request boundary without waking the session.",
        ),
    ] {
        schema["fields"][field] = integer(*range.start(), *range.end(), unit, description);
    }
    schema
}

/// The strict on-disk envelope. `version` and `revision` are the only fields
/// outside the editable scopes.
#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct HarnessSettingsFile {
    pub version: u32,
    pub revision: u64,
    #[serde(deserialize_with = "read_stored_runtime")]
    pub runtime: RuntimeSettings,
    pub prompts: PromptSettings,
    pub tools: ToolSettings,
}

// Older v1 files persisted these approval fields. Consume their historical
// shapes only on disk; neither field reaches the live runtime or save RPC.
fn read_stored_runtime<'de, D>(deserializer: D) -> Result<RuntimeSettings, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct RetiredModel {
        #[serde(flatten)]
        _selection: crate::journal::ModelSelection,
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct StoredRuntime {
        #[serde(flatten)]
        current: RuntimeSettings,
        #[serde(default, rename = "auto_approve")]
        _auto_approve: bool,
        #[serde(rename = "approval_model")]
        _approval_model: Option<RetiredModel>,
    }
    Ok(StoredRuntime::deserialize(deserializer)?.current)
}

impl HarnessSettingsFile {
    pub fn editable(&self) -> EditableSettings {
        let mut runtime = self.runtime.clone();
        runtime.team_enabled_by_default = false;
        EditableSettings {
            runtime,
            prompts: self.prompts.clone(),
            tools: self.tools.clone(),
        }
    }

    pub fn validate(&self) -> Result<(), &'static str> {
        if self.version != SETTINGS_VERSION {
            return Err("unsupported settings version");
        }
        self.editable().validate()
    }
}

/// True when two tool settings describe the same effective values. Executor
/// env_allowlist is a set for UI/canonical comparison: the WebUI sorts it before
/// diffing, so the backend also ignores ordering here (duplicates still count).
pub fn same_tools(left: &ToolSettings, right: &ToolSettings) -> bool {
    if left.timeout_ms != right.timeout_ms
        || left.preview_bytes != right.preview_bytes
        || left.max_output_bytes != right.max_output_bytes
        || left.max_file_bytes != right.max_file_bytes
        || left.document_python != right.document_python
        || left.executors.len() != right.executors.len()
    {
        return false;
    }
    for ((left_name, left_executor), (right_name, right_executor)) in
        left.executors.iter().zip(right.executors.iter())
    {
        if left_name != right_name
            || left_executor.program != right_executor.program
            || left_executor.env_allowlist.len() != right_executor.env_allowlist.len()
        {
            return false;
        }
        let mut left_env = left_executor.env_allowlist.clone();
        let mut right_env = right_executor.env_allowlist.clone();
        left_env.sort_unstable();
        right_env.sort_unstable();
        if left_env != right_env {
            return false;
        }
    }
    true
}

/// Read-only host facts shown by the settings API. These values are explicitly
/// returned by design; they are never part of an error message.
#[derive(Clone, Debug)]
pub struct HarnessReadOnly {
    pub data_dir: String,
    pub workspace_dir: String,
    pub max_clients: usize,
    pub ingress_name: String,
}

impl HarnessReadOnly {
    pub fn to_value(&self) -> Value {
        serde_json::json!({
            "data_dir": self.data_dir,
            "workspace_dir": self.workspace_dir,
            "max_clients": self.max_clients,
            "ingress": {"name": self.ingress_name},
        })
    }
}

/// Startup description of the live harness settings. The caller passes the
/// exact ToolSettings it used to build the process ToolHost, so
/// restart_required compares saved values with what is actually live.
#[derive(Clone)]
pub struct HarnessStartup {
    pub owner: HarnessSettings,
    pub base: EditableSettings,
    pub live_tools: ToolSettings,
    pub effective_tools: ToolSettings,
    pub source: HarnessSource,
    pub revision: u64,
    pub warning: Option<String>,
    pub read_only: HarnessReadOnly,
}

/// Durable overlay owner plus the validated startup baseline a reset restores.
#[derive(Clone)]
pub struct HarnessSettings {
    data_dir: PathBuf,
    base: EditableSettings,
}

impl HarnessSettings {
    pub fn new(data_dir: impl Into<PathBuf>, base: EditableSettings) -> Self {
        Self {
            data_dir: data_dir.into(),
            base,
        }
    }

    /// `<data_dir>/harness-settings.json`.
    pub fn path(&self) -> PathBuf {
        self.data_dir.join(SETTINGS_FILE)
    }

    /// TOML/ENV-derived values retained for reset.
    pub fn base(&self) -> &EditableSettings {
        &self.base
    }

    /// Load the validated durable overlay, or fall back to the configured
    /// baseline while keeping any rejected file intact for inspection.
    pub fn startup(&self) -> (EditableSettings, HarnessSource, u64, Option<String>) {
        match self.load() {
            Ok(Some(file)) => (
                file.editable(),
                HarnessSource::Settings,
                file.revision,
                None,
            ),
            Ok(None) => (self.base.clone(), HarnessSource::Config, 0, None),
            Err(error) => {
                log::warn!(
                    "harness settings file is unusable ({}); using configured values",
                    error.kind()
                );
                (
                    self.base.clone(),
                    HarnessSource::Config,
                    0,
                    Some(error.warning_code()),
                )
            }
        }
    }

    /// Reads and fully validates the overlay. `Ok(None)` means the file is
    /// absent; any other error means startup must use the configured fallback
    /// and keep the rejected file untouched.
    pub fn load(&self) -> Result<Option<HarnessSettingsFile>, SettingsError> {
        let path = self.path();
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err(SettingsError::new("unreadable")),
        };
        check_private_file(&metadata)?;
        let length = usize::try_from(metadata.len()).unwrap_or(usize::MAX);
        if length > MAX_SETTINGS_BYTES {
            return Err(SettingsError::new("oversized"));
        }
        let bytes = fs::read(&path).map_err(|_| SettingsError::new("unreadable"))?;
        if bytes.len() > MAX_SETTINGS_BYTES {
            return Err(SettingsError::new("oversized"));
        }
        let file: HarnessSettingsFile =
            serde_json::from_slice(&bytes).map_err(|_| SettingsError::new("invalid"))?;
        file.validate().map_err(|_| SettingsError::new("invalid"))?;
        Ok(Some(file))
    }

    /// Validates, then atomically publishes a new revision. The previous file
    /// stays intact until the rename, so a crash or failed write never leaves a
    /// truncated settings file behind.
    pub fn save(&self, file: &HarnessSettingsFile) -> Result<(), SettingsError> {
        file.validate().map_err(|_| SettingsError::new("invalid"))?;
        let bytes = serde_json::to_vec_pretty(file).map_err(|_| SettingsError::new("invalid"))?;
        if bytes.len() > MAX_SETTINGS_BYTES {
            return Err(SettingsError::new("oversized"));
        }
        ensure_private_dir(&self.data_dir)?;
        let temporary = self
            .data_dir
            .join(format!("{TEMPORARY_PREFIX}{}", Uuid::new_v4()));
        let target = self.path();
        let result = write_private(&temporary, &bytes)
            .and_then(|()| {
                fs::rename(&temporary, &target).map_err(|_| SettingsError::new("write_failed"))
            })
            .and_then(|()| sync_dir(&self.data_dir));
        if result.is_err() {
            let _ = fs::remove_file(&temporary);
        }
        result
    }

    /// Removes the overlay. Idempotent: a missing file already means "use the
    /// configured baseline".
    pub fn reset(&self) -> Result<(), SettingsError> {
        match fs::remove_file(self.path()) {
            Ok(()) => sync_dir(&self.data_dir),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(_) => Err(SettingsError::new("write_failed")),
        }
    }
}

fn write_private(path: &Path, bytes: &[u8]) -> Result<(), SettingsError> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(path)
        .map_err(|_| SettingsError::new("write_failed"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(0o600))
            .map_err(|_| SettingsError::new("write_failed"))?;
    }
    file.write_all(bytes)
        .map_err(|_| SettingsError::new("write_failed"))?;
    file.sync_all()
        .map_err(|_| SettingsError::new("write_failed"))?;
    Ok(())
}

fn check_private_file(metadata: &fs::Metadata) -> Result<(), SettingsError> {
    if !metadata.is_file() || metadata.file_type().is_symlink() {
        return Err(SettingsError::new("insecure"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if metadata.nlink() != 1 || metadata.mode() & 0o077 != 0 {
            return Err(SettingsError::new("insecure"));
        }
    }
    Ok(())
}

fn ensure_private_dir(path: &Path) -> Result<(), SettingsError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            if !metadata.is_dir() || metadata.file_type().is_symlink() {
                return Err(SettingsError::new("insecure"));
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                if metadata.mode() & 0o077 != 0 {
                    return Err(SettingsError::new("insecure"));
                }
            }
            Ok(())
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let mut builder = fs::DirBuilder::new();
            builder.recursive(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            builder
                .create(path)
                .map_err(|_| SettingsError::new("write_failed"))
        }
        Err(_) => Err(SettingsError::new("unreadable")),
    }
}

fn sync_dir(path: &Path) -> Result<(), SettingsError> {
    #[cfg(unix)]
    {
        File::open(path)
            .and_then(|directory| directory.sync_all())
            .map_err(|_| SettingsError::new("write_failed"))
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Ok(())
    }
}

#[cfg(test)]
#[path = "../tests/unit/harness_settings.rs"]
mod tests;
