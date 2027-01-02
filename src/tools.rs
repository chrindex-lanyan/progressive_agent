//! M1 tools. Core owns intent, approval, one-shot admission and asset persistence.
//!
//! Linux workspace file access uses cap-std. Eligible registered commands use
//! Ask only with verified OS isolation; host plans are marked Manual and
//! disclose service-account access. Read-only sessions never use a host plan.
//! Conditional writes cover cooperating in-process hosts, not external
//! editors. Unsupported platforms fail closed rather than weaken these contracts.
#![forbid(unsafe_code)]

pub(crate) use pa_plugin_protocol::workspace::{
    FsGlobKind as GlobKind, FsSearchOutput as SearchOutput,
};
use pa_plugin_protocol::workspace::{
    MAX_GLOB_MATCHES, MAX_SEARCH_BYTES, MAX_SEARCH_FILES, MAX_SEARCH_MATCHES,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ExecutorSpec {
    pub program: PathBuf,
    #[serde(default)]
    pub env_allowlist: Vec<String>,
}

pub(crate) const MAX_TIMEOUT_MS: u64 = 300_000;
pub(crate) use pa_plugin_protocol::workspace::MAX_JOB_TIMEOUT_MS;

/// A single PA-managed Markdown file. Only the session blackboard has
/// automatic write permission in read-only mode.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum NoteFile {
    Blackboard,
    Workspace,
}

impl NoteFile {
    fn supports(name: &str) -> bool {
        matches!(
            name,
            "file.read" | "file.write" | "file.edit" | "file.search"
        )
    }

    fn allows(self, name: &str, args: &Value) -> bool {
        Self::supports(name) && args["path"].as_str() == Some(self.file_name())
    }

    pub(crate) fn for_tool(name: &str, args: &Value) -> Option<Self> {
        if !Self::supports(name) {
            return None;
        }
        let path = args["path"].as_str()?;
        if crate::blackboard::is_virtual_path(path) {
            Some(Self::Blackboard)
        } else if crate::workspace_note::is_virtual_path(path) {
            Some(Self::Workspace)
        } else {
            None
        }
    }

    pub(crate) fn path(self) -> &'static str {
        match self {
            Self::Blackboard => crate::blackboard::VIRTUAL_PATH,
            Self::Workspace => crate::workspace_note::VIRTUAL_PATH,
        }
    }

    pub(crate) fn file_name(self) -> &'static str {
        match self {
            Self::Blackboard => crate::blackboard::FILE_NAME,
            Self::Workspace => crate::workspace_note::FILE_NAME,
        }
    }

    pub(crate) fn max_bytes(self) -> usize {
        match self {
            Self::Blackboard => crate::blackboard::MAX_BOARD_TEXT_BYTES,
            Self::Workspace => crate::workspace_note::MAX_BYTES,
        }
    }
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct ToolSettings {
    pub executors: BTreeMap<String, ExecutorSpec>,
    /// Optional absolute Python executable for the preset document plugin.
    /// A virtualenv executable must retain its path (not its symlink target).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub document_python: Option<PathBuf>,
    pub timeout_ms: u64,
    pub preview_bytes: usize,
    pub max_output_bytes: usize,
    pub max_file_bytes: usize,
}

impl Default for ToolSettings {
    fn default() -> Self {
        Self {
            executors: BTreeMap::new(),
            document_python: None,
            timeout_ms: pa_plugin_protocol::workspace::DEFAULT_JOB_TIMEOUT_MS,
            preview_bytes: 65_536,
            max_output_bytes: 1_048_576,
            max_file_bytes: 8_388_608,
        }
    }
}

/// Static, field-level validation failure for tool settings. The same enum is
/// used by startup configuration, the online harness settings save and
/// ToolHost construction, so a GUI save can never store a value the next
/// process would reject.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolSettingsError {
    Timeout,
    PreviewZero,
    Output,
    PreviewOrder,
    File,
    ExecutorCount,
    ExecutorName,
    ProgramEmpty,
    ProgramNul,
    ProgramRelative,
    EnvCount,
    EnvName,
    EnvUnsafe,
    DocumentPython,
}

impl ToolSettingsError {
    /// Existing ToolError code kept stable for tool startup callers.
    pub fn code(self) -> &'static str {
        match self {
            Self::Timeout | Self::PreviewZero | Self::Output | Self::PreviewOrder | Self::File => {
                "invalid_tool_settings"
            }
            Self::EnvUnsafe => "unsafe_environment_allowlist",
            Self::DocumentPython => "invalid_document_python",
            _ => "invalid_executor_config",
        }
    }

    /// Stable field path for settings API errors. It never repeats a configured
    /// executor name, program or environment variable value.
    pub fn field(self) -> &'static str {
        match self {
            Self::Timeout => "timeout_ms",
            Self::PreviewZero | Self::PreviewOrder => "preview_bytes",
            Self::Output => "max_output_bytes",
            Self::File => "max_file_bytes",
            Self::ExecutorCount | Self::ExecutorName => "executors",
            Self::ProgramEmpty | Self::ProgramNul | Self::ProgramRelative => "executors.*.program",
            Self::EnvCount | Self::EnvName | Self::EnvUnsafe => "executors.*.env_allowlist",
            Self::DocumentPython => "document_python",
        }
    }

    /// Stable machine code for settings API errors.
    pub fn reason(self) -> &'static str {
        match self {
            Self::Timeout | Self::PreviewZero | Self::Output | Self::File => "out_of_range",
            Self::PreviewOrder => "cross_field",
            Self::ExecutorCount | Self::EnvCount => "too_many",
            Self::ExecutorName | Self::EnvName => "invalid_name",
            Self::ProgramEmpty | Self::ProgramNul | Self::ProgramRelative => "invalid_program",
            Self::EnvUnsafe => "unsafe_environment",
            Self::DocumentPython => "invalid_program",
        }
    }

    /// Field-level static message. It never repeats a configured name, program
    /// or environment variable value.
    pub fn message(self) -> &'static str {
        match self {
            Self::Timeout => "tools.timeout_ms must be within supported bounds",
            Self::PreviewZero => "tools.preview_bytes must be greater than zero",
            Self::Output => "tools.max_output_bytes must be within supported bounds",
            Self::PreviewOrder => "tools.preview_bytes must not exceed tools.max_output_bytes",
            Self::File => "tools.max_file_bytes must be within supported bounds",
            Self::ExecutorCount => "tools.executors must not contain too many entries",
            Self::ExecutorName => "tools.executors entry has an invalid name",
            Self::ProgramEmpty => "tools.executors program must not be empty",
            Self::ProgramNul => "tools.executors program must not contain NUL",
            Self::ProgramRelative => "tools.executors program must be an absolute path",
            Self::EnvCount => "tools.executors env_allowlist has too many entries",
            Self::EnvName => {
                "tools.executors env_allowlist entry is not a valid environment variable name"
            }
            Self::EnvUnsafe => {
                "tools.executors env_allowlist contains a forbidden environment variable name"
            }
            Self::DocumentPython => {
                "tools.document_python must be an absolute executable path without NUL"
            }
        }
    }
}

/// Pure startup-equivalent validation shared by config, harness save and
/// ToolHost::new. It never constructs a ToolHost or touches the filesystem.
impl ToolSettings {
    pub fn validate(&self) -> Result<(), ToolSettingsError> {
        const MAX_OUTPUT_BYTES: usize = 16 * 1024 * 1024;
        const MAX_FILE_BYTES: usize = 64 * 1024 * 1024;
        const MAX_EXECUTORS: usize = 64;
        const MAX_ENTRY_NAME: usize = 128;

        if self.document_python.as_ref().is_some_and(|path| {
            !path.is_absolute()
                || path.as_os_str().as_encoded_bytes().contains(&0)
                || path.as_os_str().as_encoded_bytes().len() > 4096
        }) {
            return Err(ToolSettingsError::DocumentPython);
        }

        if self.timeout_ms == 0 || self.timeout_ms > MAX_TIMEOUT_MS {
            return Err(ToolSettingsError::Timeout);
        }
        if self.preview_bytes == 0 {
            return Err(ToolSettingsError::PreviewZero);
        }
        if self.max_output_bytes == 0 || self.max_output_bytes > MAX_OUTPUT_BYTES {
            return Err(ToolSettingsError::Output);
        }
        if self.preview_bytes > self.max_output_bytes {
            return Err(ToolSettingsError::PreviewOrder);
        }
        if self.max_file_bytes == 0 || self.max_file_bytes > MAX_FILE_BYTES {
            return Err(ToolSettingsError::File);
        }
        if self.executors.len() > MAX_EXECUTORS {
            return Err(ToolSettingsError::ExecutorCount);
        }
        for (name, executor) in &self.executors {
            if name.is_empty()
                || name.len() > MAX_ENTRY_NAME
                || !name
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"_- .".contains(&byte))
            {
                return Err(ToolSettingsError::ExecutorName);
            }
            let program = executor.program.as_os_str().as_encoded_bytes();
            if program.is_empty() {
                return Err(ToolSettingsError::ProgramEmpty);
            }
            if program.contains(&0) {
                return Err(ToolSettingsError::ProgramNul);
            }
            if !executor.program.is_absolute() {
                return Err(ToolSettingsError::ProgramRelative);
            }
            if executor.env_allowlist.len() > 64 {
                return Err(ToolSettingsError::EnvCount);
            }
            for variable in &executor.env_allowlist {
                if variable.len() > MAX_ENTRY_NAME {
                    return Err(ToolSettingsError::EnvName);
                }
                if !safe_inherited_environment_name(variable) {
                    return Err(ToolSettingsError::EnvUnsafe);
                }
            }
        }
        Ok(())
    }
}

fn is_inherited_only_baseline_env(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "PATH"
            | "CARGO_HOME"
            | "RUSTUP_HOME"
            | "GOPATH"
            | "USERPROFILE"
            | "APPDATA"
            | "LOCALAPPDATA"
            | "HOMEDRIVE"
            | "HOMEPATH"
            | "PROGRAMFILES"
            | "PROGRAMFILES(X86)"
            | "PROGRAMDATA"
            | "SYSTEMROOT"
            | "WINDIR"
            | "SYSTEMDRIVE"
            | "PATHEXT"
    )
}

/// Environment names a command executor may inherit. The policy is shared with
/// the runtime freeze path so startup validation and execution cannot drift.
pub(crate) fn safe_inherited_environment_name(name: &str) -> bool {
    is_inherited_only_baseline_env(name) || safe_environment_name(name)
}

pub(crate) fn safe_environment_name(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    !name.is_empty()
        && name.len() <= 128
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        && !name.as_bytes()[0].is_ascii_digit()
        && !is_inherited_only_baseline_env(name)
        && ![
            "TOKEN",
            "SECRET",
            "PASSWORD",
            "CREDENTIAL",
            "API_KEY",
            "PRIVATE_KEY",
            "AUTH",
            "PROVIDER",
            "DEBUG",
            "LD_",
            "DYLD_",
            "PYTHON",
            "PERL",
            "RUBY",
            "NODE_",
            "BASH",
            "SHELLOPTS",
            "BASHOPTS",
            "GIT_",
            "JAVA",
            "CLASSPATH",
            "RUSTC_WRAPPER",
            "GCONV",
            "LOCPATH",
            "SSLKEYLOGFILE",
            "AWS_",
            "AZURE_",
            "GOOGLE_",
            "KUBE",
            "DOCKER_",
            "XDG_",
            "PIP_",
            "GEM_",
            "DOTNET",
            "MONO_",
            "BUNDLE_",
            "NPM_",
        ]
        .iter()
        .any(|v| upper.contains(v))
        && ![
            "ENV",
            "IFS",
            "PATH",
            "HOME",
            "ZDOTDIR",
            "CDPATH",
            "FPATH",
            "PROMPT_COMMAND",
            "PS4",
            "COMSPEC",
        ]
        .contains(&upper.as_str())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum InstructionScopeKind {
    Read,
    Write,
    Cwd,
}

/// A resolved workspace directory whose AGENTS.md chain belongs to a later
/// request. These are observations from prepared plans, never permissions.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
pub struct InstructionScope {
    pub kind: InstructionScopeKind,
    pub dir: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Risk {
    Allow,
    Ask,
    Manual,
}

/// Authority proved by the prepared command, shared by foreground and
/// background execution. A missing proof never waives manual approval.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CommandAuthority {
    Sandbox {
        reason: &'static str,
        project_files: bool,
        nested_git: bool,
    },
    /// Explicit networking inside an otherwise ordinary workspace sandbox.
    Network,
    /// Only a local host plan accepted by the full-access policy.
    FullAccess,
}

/// Codes are static, non-sensitive identifiers. Never wrap raw I/O/serde errors:
/// those can contain paths, command arguments or secret contents.
pub struct ToolError {
    pub code: &'static str,
    pub format_error: bool,
    // Only static guidance and the zero-based position, never argv or paths.
    command_preflight: Option<(usize, &'static str)>,
}
impl ToolError {
    pub fn new(code: &'static str, format_error: bool) -> Self {
        Self {
            code,
            format_error,
            command_preflight: None,
        }
    }

    pub(crate) fn with_command_preflight(mut self, ordinal: usize, hint: &'static str) -> Self {
        self.command_preflight = Some((ordinal, hint));
        self
    }

    pub(crate) fn rejection_result(&self) -> Value {
        let mut result = json!({"code":self.code,"format_error":self.format_error});
        if self.code == "mutually_exclusive_arguments" {
            result["fields"] = json!(["command", "args"]);
        }
        if let Some((ordinal, hint)) = self.command_preflight {
            result["preflight"] = json!({"ordinal":ordinal,"hint":hint});
        }
        result
    }
}
impl fmt::Display for ToolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "tool error: {}", self.code)
    }
}
impl fmt::Debug for ToolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ToolError")
            .field("code", &self.code)
            .field("format_error", &self.format_error)
            .finish()
    }
}
impl std::error::Error for ToolError {}

pub struct Artifact {
    pub sha256: String,
    pub bytes: Vec<u8>,
    pub media_type: String,
}
impl fmt::Debug for Artifact {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Artifact")
            .field("sha256", &self.sha256)
            .field("bytes", &self.bytes.len())
            .field("media_type", &self.media_type)
            .finish()
    }
}
pub struct ToolOutcome {
    pub status: String,
    pub result: Value,
    pub effect: String,
    pub artifacts: Vec<Artifact>,
}

impl ToolOutcome {
    /// Keep labels out of the process protocol. The approved order identifies
    /// both finished scripts and those skipped after an earlier failure.
    pub(crate) fn with_script_ids(mut self, arguments: &Value) -> Self {
        let scripts = &arguments["scripts"];
        for key in ["scripts", "not_started"] {
            if let Some(rows) = self.result.get_mut(key).and_then(Value::as_array_mut) {
                for row in rows {
                    if let Some(index) = row["ordinal"].as_u64()
                        && let Some(id) = scripts[index as usize].get("id")
                    {
                        row["id"] = id.clone();
                    }
                }
            }
        }
        self
    }
}

/// Called only after the supervisor has confirmed a normal process outcome.
pub(crate) fn continue_after_exit(enabled: bool, exit_code: Option<i32>) -> bool {
    enabled && exit_code.is_some_and(|code| code != 0)
}

/// Reaching the end of a batch does not mean that every script succeeded.
/// Keep the last nonzero exit even if later scripts completed successfully.
pub(crate) fn completed_batch(scripts: Vec<Value>) -> Value {
    let failed = scripts
        .iter()
        .rev()
        .find_map(|row| row["exit_code"].as_i64().filter(|code| *code != 0));
    let mut result = json!({
        "business_success": failed.is_none(),
        "output_complete": scripts_output_complete(&scripts),
    });
    if let Some(code) = failed {
        result["exit_code"] = json!(code);
    }
    result["scripts"] = Value::Array(scripts);
    result
}

// Command receipts may exceed storage limits after JSON escaping, even
// within the capture quota. Preserve process evidence and attachment handles.
pub(crate) fn trim_command_output(result: &mut Value) {
    const KEEP_BYTES: usize = 2048;
    let Some(scripts) = result["scripts"].as_array_mut() else {
        return;
    };
    let mut lost_output = false;
    for script in scripts {
        for (stream, flag) in [
            ("stdout", "stdout_truncated"),
            ("stderr", "stderr_truncated"),
        ] {
            let output = &mut script[stream];
            let Some(text) = output.as_str().or_else(|| output["preview"].as_str()) else {
                continue;
            };
            if text.len() <= KEEP_BYTES {
                continue;
            }
            let (short, _) = preview_head_tail(text, KEEP_BYTES);
            if output.is_string() {
                // SSH returns inline text with no backing output attachment.
                *output = Value::String(short);
            } else {
                output["preview"] = Value::String(short);
                output["preview_truncated"] = json!(true);
                if output["artifact"].is_object() {
                    continue;
                }
                output["complete"] = json!(false);
            }
            script[flag] = json!(true);
            lost_output = true;
        }
    }
    if lost_output {
        result["output_complete"] = json!(false);
    }
}

/// Annotate the original model-facing receipt. An uncertain command interrupts
/// its batch so the model can inspect the workspace before choosing more work.
pub(crate) fn annotate_command_result(
    name: &str,
    status: &str,
    effect: &str,
    result: &mut Value,
) -> bool {
    if !result.is_object() {
        return false;
    }
    // A foreground command can finish after handoff. The outer job.read
    // timeout only limits polling, so inspect the actual script receipt.
    let receipt = match name {
        "command.execute" => &*result,
        "job.read" => &result["job"]["result"],
        _ => return false,
    };
    let code = receipt["code"].as_str();
    if matches!(
        code,
        Some("output_persistence_failed" | "artifact_persistence_failed")
    ) {
        return false;
    }
    let uncertain = name == "command.execute"
        && (effect == "unknown" || matches!(status, "unknown" | "outcome_unknown"));
    let scripts = receipt["scripts"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    // A previous successful script is not a receipt for a lost SSH call.
    // The legacy masked-host scope binds the host root, including /tmp.
    let reaped = scripts.last().filter(|row| row["reaped"] == true);
    let interrupted = reaped.filter(|row| row["timed_out"] == true || row["cancelled"] == true);
    let hint = if interrupted.is_some_and(|row| {
        row["execution_boundary"].as_str().is_some_and(|boundary| {
            boundary.starts_with("bubblewrap_") && boundary != "bubblewrap_masked_host"
        })
    }) {
        "The command process was reaped. Each workspace sandbox script gets a fresh /tmp. Check persistent changes before retrying. Clean up only confirmed leftovers from this attempt."
    } else if name == "job.read" {
        return false;
    } else if uncertain {
        if result["reaped"] == true
            || interrupted.is_some()
            || reaped.is_some_and(|row| row["code"].is_string())
        {
            "The command process was reaped. Check for partial changes and verify outputs before retrying. Clean up only artifacts known to belong to this attempt."
        } else {
            "The command may still be running or have made partial changes. Check processes, logs and target state before retrying. Clean up only confirmed leftovers from this attempt. Ask the user if an irreversible action is uncertain."
        }
    } else if result["hint"].is_string() {
        // Keep a specific failure diagnosis. The truncation flags remain
        // visible, and an uncertain effect always takes priority above.
        return false;
    } else if scripts
        .iter()
        .any(|row| row["stdout_truncated"] == true || row["stderr_truncated"] == true)
    {
        "Output was truncated. Check exit status and relevant logs. Avoid rerunning a side-effecting command just to recover output."
    } else if scripts.iter().any(|row| {
        ["stdout", "stderr"].iter().any(|stream| {
            let value = &row[*stream];
            value["preview_truncated"] == true
                && value["complete"] == true
                && value["artifact"].is_object()
        })
    }) {
        "Only a preview is shown. The complete stream is available in the referenced artifact."
    } else {
        return false;
    };
    result["hint"] = json!(hint);
    uncertain
}

pub type StartFn = Box<dyn FnOnce() -> Result<(), ToolError> + Send + 'static>;

/// Noninteractive background stdout/stderr chunks. `true` selects stdout.
/// Returning an error requests normal supervised termination and reaping.
pub type OutputFn = Box<dyn FnMut(bool, &[u8]) -> Result<(), ToolError> + Send + 'static>;

pub(crate) fn not_started_rows(first: usize, total: usize, code: &str) -> Vec<Value> {
    (first..total)
        .map(|ordinal| json!({"ordinal":ordinal,"status":"not_started","code":code}))
        .collect()
}

pub(crate) fn scripts_output_complete(scripts: &[Value]) -> bool {
    scripts
        .iter()
        .all(|s| s["stdout_truncated"] != true && s["stderr_truncated"] != true)
}

// Only report facts known to the launcher. An arbitrary non-zero exit
// (including a failed test) is not evidence of a sandbox denial.
fn command_permission_hint(code: &str) -> Option<&'static str> {
    Some(match code {
        "workspace_sandbox_unavailable" => {
            "Local Bubblewrap workspace isolation is unavailable. Check the sandbox setup and workspace paths."
        }
        "workspace_sandbox_command_not_supported"
        | "read_only_command_requires_verified_sandbox" => {
            "This command cannot run in the requested local filesystem sandbox. Network approval does not change file access."
        }
        "read_only_host_escalation_denied" => "Read-only mode does not permit host execution.",
        "command_escalation_unsupported" => {
            "Local Windows commands use a Job Object and host permissions. Omit escalate and justification."
        }
        "remote_host_escalation_unsupported" => {
            "SSH workspaces do not support masked host execution."
        }
        "host_once_requires_interactive_session" => {
            "One-time host execution requires an interactive session with human approval."
        }
        "host_once_requires_single_command" => {
            "Request one foreground command via command_execute. No batch or background job."
        }
        "host_once_env_unsupported" => {
            "Omit env for one-time host execution. The workspace host supplies the account environment."
        }
        "host_once_spawn_failed" => {
            "The workspace host could not start the approved command. Check its executor, directory and account permissions."
        }
        "bwrap_required" | "bwrap_spawn_failed" => {
            "Check Bubblewrap on the SSH host. Sandboxed commands need a working Bubblewrap installation."
        }
        "spawn_permission_denied" => {
            "The operating system denied process startup. Check the service account and executable permissions."
        }
        "spawn_program_not_found" => {
            "The launcher or its interpreter was not found. Check the configured executable path."
        }
        "escalation_justification_required" | "invalid_escalation_justification" => {
            "Include a short justification with each explicit escalation request."
        }
        "unexpected_escalation_justification" => "Omit justification unless requesting escalation.",
        _ => return None,
    })
}

pub(crate) fn add_command_permission_hint(result: &mut Value) {
    if result.get("hint").is_none()
        && let Some(hint) = result["code"].as_str().and_then(command_permission_hint)
    {
        result["hint"] = json!(hint);
    }
}

#[test]
fn command_feedback_distinguishes_execution_boundaries_from_normal_failures() {
    for (code, expected) in [
        ("read_only_host_escalation_denied", "Read-only"),
        ("remote_host_escalation_unsupported", "SSH"),
        ("workspace_sandbox_unavailable", "Bubblewrap"),
        ("command_escalation_unsupported", "Windows"),
        ("spawn_permission_denied", "operating system"),
        ("spawn_program_not_found", "interpreter"),
    ] {
        assert!(command_permission_hint(code).unwrap().contains(expected));
    }
    assert!(command_permission_hint("timeout").is_none());
    assert!(command_permission_hint("approval_denied").is_none());
}

#[cfg(any(all(target_os = "linux", not(target_env = "uclibc")), windows))]
fn command_not_started(
    error: ToolError,
    results: Vec<Value>,
    artifacts: Vec<Artifact>,
    ordinal: usize,
    total: usize,
) -> ToolOutcome {
    ToolOutcome {
        status: if error.code == "cancelled" {
            "cancelled"
        } else {
            "failed"
        }
        .into(),
        // Refusing a later spawn cannot erase earlier confirmed effects.
        effect: if results.is_empty() {
            "none"
        } else {
            "confirmed"
        }
        .into(),
        artifacts,
        result: json!({
            "code": error.code, "format_error": error.format_error, "business_success": false,
            "scripts": results, "not_started": not_started_rows(ordinal, total, error.code),
            "output_complete": scripts_output_complete(&results),
        }),
    }
}

#[cfg(any(all(target_os = "linux", not(target_env = "uclibc")), windows))]
fn command_stream_result(
    stream: pa_plugin_protocol::workspace::BoundedOutput,
    preview_limit: usize,
    finished: bool,
    artifacts: &mut Vec<Artifact>,
) -> (Value, bool) {
    let (bytes, truncated) = stream.finish();
    let digest = hash(&bytes);
    let len = bytes.len();
    #[cfg(windows)]
    let (text, encoding) = crate::platform::decode_command_output(&bytes);
    #[cfg(not(windows))]
    let (text, encoding) = {
        let text = String::from_utf8_lossy(&bytes);
        let encoding = if matches!(text, std::borrow::Cow::Borrowed(_)) {
            "utf-8"
        } else {
            "lossy-utf-8"
        };
        (text, encoding)
    };
    let (preview, preview_truncated) = preview_head_tail(&text, preview_limit);
    let mut value = json!({
        "preview": preview, "bytes": len, "sha256": digest, "complete": finished && !truncated,
        "preview_truncated": preview_truncated, "encoding": encoding,
    });
    if len > preview_limit || encoding != "utf-8" || preview_truncated {
        let media_type = if encoding == "utf-8" {
            "text/plain; charset=utf-8"
        } else {
            "application/octet-stream"
        };
        value["artifact"] = json!({"sha256": digest, "bytes": len, "media_type": media_type});
        artifacts.push(Artifact {
            sha256: digest,
            bytes,
            media_type: media_type.into(),
        });
    }
    (value, truncated)
}

fn hash(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}
fn err(code: &'static str) -> ToolError {
    ToolError::new(code, false)
}
fn spawn_error(error: std::io::Error) -> ToolError {
    err(match error.kind() {
        std::io::ErrorKind::PermissionDenied => "spawn_permission_denied",
        std::io::ErrorKind::NotFound => "spawn_program_not_found",
        _ => "spawn_failed",
    })
}
fn format_err(code: &'static str) -> ToolError {
    ToolError::new(code, true)
}
fn failure(error: ToolError, effect: &str) -> ToolOutcome {
    ToolOutcome {
        status: if effect == "unknown" {
            "unknown"
        } else {
            "failed"
        }
        .into(),
        result: json!({"code": error.code, "format_error": error.format_error}),
        effect: effect.into(),
        artifacts: Vec::new(),
    }
}
fn cancelled(effect: &str) -> ToolOutcome {
    ToolOutcome {
        status: "cancelled".into(),
        result: json!({"code":"cancelled"}),
        effect: effect.into(),
        artifacts: Vec::new(),
    }
}

pub(crate) const SYSTEM_TIME_TOOL: &str = "get_system_time";
pub(crate) const GIT_DIFF_TOOL: &str = "git_diff";

const NAMES: [&str; 12] = [
    SYSTEM_TIME_TOOL,
    "file.read",
    "file.write",
    "file.list",
    "file.glob",
    "file.search",
    "file.edit",
    GIT_DIFF_TOOL,
    "command.execute",
    "job.start",
    "job.read",
    "help",
];
pub(crate) const MAX_LIST_ENTRIES: usize = 256;
pub(crate) const MAX_LIST_SCAN: usize = 10_000;
pub(crate) const MAX_GLOB_ENTRIES: usize = 256;
const MAX_SEARCH_ENTRIES: usize = 10_000;
const MAX_SEARCH_DEPTH: usize = 64;
pub(crate) const MAX_SEARCH_OFFSET: usize = 10_000;
pub(crate) const MAX_SEARCH_QUERY_BYTES: usize = 1_024;
pub(crate) const MAX_SEARCH_PATTERN_BYTES: usize = 1_024;
const MAX_SEARCH_LINE_BYTES: usize = 1_024;
pub(crate) const MAX_SEARCH_CONTEXT: usize = 3;
pub(crate) const MAX_SEARCH_EXCLUDES: usize = 8;
pub(crate) const SEARCH_LIMIT: usize = 100;
pub(crate) const SEARCH_DEFAULT_LIMIT: usize = 20;
pub(crate) const GLOB_DEFAULT_LIMIT: usize = 100;
pub(crate) const SEARCH_DEFAULT_CONTEXT: usize = 2;
pub(crate) const MAX_EDITS: usize = 64;
pub(crate) const MAX_ENV: usize = 64;
pub(crate) const MAX_ENV_BYTES: usize = 32_768;
pub(crate) const MAX_PATH: usize = 4096;
pub(crate) const MAX_SCRIPTS: usize = pa_plugin_protocol::workspace::MAX_PROC_BATCH;
const MAX_SCRIPT_ID_CHARS: usize = 64;
pub(crate) const MAX_ARGS: usize = 128;
pub(crate) const MAX_ARG: usize = 16_384;
pub(crate) const MAX_ARG_BYTES: usize = 131_072;

// Missing is optional; explicit null is not. This matches the published schemas.
fn present<'de, D, T>(d: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(d).map(Some)
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReadArgs {
    pub(crate) path: String,
    #[serde(default, deserialize_with = "present")]
    pub(crate) offset: Option<usize>,
    #[serde(default, deserialize_with = "present")]
    pub(crate) limit: Option<usize>,
    #[serde(default, deserialize_with = "present")]
    pub(crate) start_line: Option<usize>,
    #[serde(default, deserialize_with = "present")]
    pub(crate) end_line: Option<usize>,
    #[serde(default)]
    pub(crate) metadata_only: bool,
}

impl ReadArgs {
    pub(crate) fn validate_range(&self, max: usize) -> Result<(), ToolError> {
        let bytes = self.offset.is_some() || self.limit.is_some();
        let lines = self.line_mode();
        let valid_line = |n| (1..=max).contains(&n);
        if (bytes && lines)
            || (self.metadata_only && (bytes || lines))
            || self.start_line.is_some_and(|n| !valid_line(n))
            || self
                .end_line
                .is_some_and(|n| !valid_line(n) || n < self.start_line.unwrap_or(1))
            || self.offset.unwrap_or(0) > max
            || self.limit.is_some_and(|n| n == 0 || n > max)
        {
            return Err(format_err("invalid_range"));
        }
        Ok(())
    }

    fn line_mode(&self) -> bool {
        self.start_line.is_some() || self.end_line.is_some()
    }

    /// Local backends supply the same verified bytes after their OS-specific checks.
    #[cfg(any(all(target_os = "linux", not(target_env = "uclibc")), windows))]
    fn text_result(&self, bytes: &[u8], preview_bytes: usize) -> Result<ToolOutcome, ToolError> {
        let text = std::str::from_utf8(bytes).map_err(|_| err("not_utf8"))?;
        let mut result = json!({"sha256":hash(bytes),"size":bytes.len(),"encoding":"utf-8"});
        let mut artifacts = Vec::new();
        if self.metadata_only {
            result["line_count"] = json!(text.lines().count());
        } else {
            let (offset, selected, preview) = if self.line_mode() {
                let first = self.start_line.unwrap_or(1);
                let page = pa_plugin_protocol::workspace::text_line_page(
                    text,
                    first,
                    self.end_line.unwrap_or(usize::MAX),
                    preview_bytes,
                )
                .ok_or_else(|| format_err("invalid_range"))?;
                result["line_count"] = json!(page.lines);
                set_visible_lines(
                    &mut result,
                    first,
                    page.end_line,
                    page.visible.len() < page.selected.len(),
                );
                (page.offset, page.selected, page.visible)
            } else {
                let offset = self.offset.unwrap_or(0);
                let rest = text
                    .get(offset..)
                    .ok_or_else(|| format_err("invalid_range"))?;
                let selected = &rest[..rest.floor_char_boundary(self.limit.unwrap_or(rest.len()))];
                if selected.is_empty() && !rest.is_empty() {
                    return Err(format_err("limit_too_small_for_utf8"));
                }
                (
                    offset,
                    selected,
                    &selected[..selected.floor_char_boundary(preview_bytes)],
                )
            };
            // The byte span and attachment describe the original selection.
            // Cursors always follow what was actually visible to the model.
            result["offset"] = json!(offset);
            result["end"] = json!(offset + selected.len());
            result["selected_bytes"] = json!(selected.len());
            result["preview"] = json!(preview);
            result["preview_truncated"] = json!(preview.len() < selected.len());
            if preview.len() < selected.len() {
                if !preview.is_empty() {
                    result["next_offset"] = json!(offset + preview.len());
                }
                let asset = Artifact {
                    sha256: hash(selected.as_bytes()),
                    bytes: selected.as_bytes().to_vec(),
                    media_type: "text/plain; charset=utf-8".into(),
                };
                result["artifact"] = json!({"sha256":asset.sha256,"bytes":asset.bytes.len(),"media_type":asset.media_type});
                artifacts.push(asset);
            }
        }
        Ok(ToolOutcome {
            status: "completed".into(),
            result,
            effect: "none".into(),
            artifacts,
        })
    }
}

pub(crate) fn set_visible_lines(result: &mut Value, first: usize, last: usize, truncated: bool) {
    result["start_line"] = json!(first);
    // A fragment of an oversized first line can only be resumed by byte offset.
    result["end_line"] = json!((!truncated || last >= first).then_some(last));
    if truncated && last >= first {
        result["next_line"] = json!(last + 1);
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct WriteArgs {
    pub(crate) path: String,
    pub(crate) content: String,
    #[serde(default, deserialize_with = "present")]
    pub(crate) expected_sha256: Option<String>,
    #[serde(default)]
    pub(crate) create_new: bool,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ScriptArgs {
    #[serde(default, deserialize_with = "present")]
    pub(crate) id: Option<String>,
    #[serde(default)]
    pub(crate) continue_on_error: bool,
    pub(crate) executor: String,
    pub(crate) args: Vec<String>,
    #[serde(default, deserialize_with = "present")]
    pub(crate) cwd: Option<String>,
    #[serde(default, deserialize_with = "present")]
    pub(crate) timeout_ms: Option<u64>,
    #[serde(default, deserialize_with = "present")]
    pub(crate) env: Option<BTreeMap<String, String>>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ListArgs {
    #[serde(default, deserialize_with = "present")]
    pub(crate) path: Option<String>,
    #[serde(default, deserialize_with = "present")]
    pub(crate) offset: Option<usize>,
    #[serde(default, deserialize_with = "present")]
    pub(crate) limit: Option<usize>,
    // A failed workspace read may use the admitted listing path for names only.
    #[serde(skip)]
    missing: Option<String>,
}

#[cfg(any(windows, all(target_os = "linux", not(target_env = "uclibc"))))]
impl ListArgs {
    fn for_missing_file(arguments: &Value) -> Option<Self> {
        let path = Path::new(arguments["path"].as_str()?);
        let name = path.file_name()?.to_str()?;
        if path.is_absolute() || name.starts_with('.') {
            return None;
        }
        Some(Self {
            path: path
                .parent()?
                .to_str()
                .filter(|p| !p.is_empty())
                .map(str::to_owned),
            offset: None,
            limit: None,
            missing: Some(name.into()),
        })
    }
}

#[cfg(any(windows, all(target_os = "linux", not(target_env = "uclibc"))))]
fn missing_file_result(name: &str, entries: Vec<(String, &str, u64)>) -> ToolOutcome {
    let files = entries
        .into_iter()
        .filter_map(|(file, kind, _)| (kind == "file").then_some(file));
    let names = pa_plugin_protocol::workspace::similar_file_names(name, files);
    let mut outcome = failure(err("not_found"), "none");
    if !names.is_empty() {
        outcome.result["same_directory_candidates"] = json!(names);
    }
    outcome
}

#[derive(Clone, Copy, Deserialize, Serialize, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum CaseMode {
    Sensitive,
    Insensitive,
}
#[derive(Clone, Copy, Deserialize, Serialize, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SearchMode {
    Literal,
    Regex,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct GlobArgs {
    pub(crate) pattern: String,
    #[serde(default, deserialize_with = "present")]
    pub(crate) path: Option<String>,
    #[serde(default, deserialize_with = "present")]
    pub(crate) kind: Option<GlobKind>,
    #[serde(default, deserialize_with = "present")]
    pub(crate) offset: Option<usize>,
    #[serde(default, deserialize_with = "present")]
    pub(crate) limit: Option<usize>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SearchArgs {
    pub(crate) query: String,
    #[serde(default, deserialize_with = "present")]
    pub(crate) mode: Option<SearchMode>,
    #[serde(default, deserialize_with = "present")]
    pub(crate) path: Option<String>,
    #[serde(default, deserialize_with = "present")]
    pub(crate) glob: Option<String>,
    #[serde(default, deserialize_with = "present")]
    pub(crate) context_lines: Option<usize>,
    #[serde(default, deserialize_with = "present")]
    pub(crate) case_mode: Option<CaseMode>,
    #[serde(default, deserialize_with = "present")]
    pub(crate) exclude_globs: Option<Vec<String>>,
    #[serde(default, deserialize_with = "present")]
    pub(crate) output: Option<SearchOutput>,
    #[serde(default, deserialize_with = "present")]
    pub(crate) offset: Option<usize>,
    #[serde(default, deserialize_with = "present")]
    pub(crate) limit: Option<usize>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct EditArgs {
    pub(crate) path: String,
    pub(crate) expected_sha256: String,
    pub(crate) edits: Vec<Edit>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Edit {
    pub(crate) old: String,
    pub(crate) new: String,
}

impl EditArgs {
    pub(crate) fn parse(arguments: &Value, max_bytes: usize) -> Result<Self, ToolError> {
        if arguments.get("expected_sha256").is_none()
            && arguments["path"].is_string()
            && arguments["edits"].is_array()
        {
            return Err(format_err("file_version_unavailable"));
        }
        let args: Self = decode(arguments)?;
        if args.expected_sha256.len() != 64
            || !args
                .expected_sha256
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err(format_err("invalid_sha256"));
        }
        if !(1..=MAX_EDITS).contains(&args.edits.len()) {
            return Err(format_err("invalid_edits"));
        }
        let mut total = 0usize;
        for edit in &args.edits {
            if edit.old.is_empty() {
                return Err(format_err("empty_edit_old"));
            }
            total = total
                .saturating_add(edit.old.len())
                .saturating_add(edit.new.len());
            if total > max_bytes {
                return Err(format_err("content_too_large"));
            }
        }
        Ok(args)
    }
}

pub(crate) const EDIT_MATCH_HINT: &str = "No edits applied. Use file_read, then file_edit. Each old must match exactly once after earlier edits.";
pub(crate) const FILE_CONFLICT_HINT: &str = "Use file_read to recheck the file before retrying. Group remaining edits in one file_edit. For file_write updates copy the latest sha256 to expected_sha256.";

pub(crate) enum EditMismatch {
    Missing,
    NotUnique,
}

// Forward and reverse search also catch overlapping matches, e.g. "aa" in "aaa".
pub(crate) fn unique_edit_offset(text: &str, old: &str) -> Result<usize, EditMismatch> {
    let first = text.find(old).ok_or(EditMismatch::Missing)?;
    if text.rfind(old) != Some(first) {
        return Err(EditMismatch::NotUnique);
    }
    Ok(first)
}

#[cfg(any(all(target_os = "linux", not(target_env = "uclibc")), windows))]
pub(crate) fn local_edit_offset(text: &str, old: &str) -> Result<usize, &'static str> {
    unique_edit_offset(text, old).map_err(|error| match error {
        EditMismatch::Missing => "edit_match_missing",
        EditMismatch::NotUnique => "edit_match_not_unique",
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum CommandEscalation {
    Network,
    Host,
    HostOnce,
}

impl CommandEscalation {
    pub(crate) const fn risk_reason(self) -> &'static str {
        match self {
            Self::Network => "command_escalated_network",
            Self::Host => "command_escalated_host",
            Self::HostOnce => "command_escalated_host_once",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct CommandEscalationPlan {
    pub(crate) scope: CommandEscalation,
    pub(crate) justification: String,
}

pub(crate) const MAX_ESCALATION_JUSTIFICATION_CHARS: usize = 240;

pub(crate) fn validate_command_escalation(
    escalate: Option<CommandEscalation>,
    justification: Option<String>,
) -> Result<Option<CommandEscalationPlan>, ToolError> {
    match (escalate, justification) {
        (None, None) => Ok(None),
        (Some(_), None) => Err(format_err("escalation_justification_required")),
        (None, Some(_)) => Err(format_err("unexpected_escalation_justification")),
        (Some(scope), Some(text)) => {
            let trimmed = text.trim();
            let valid = !trimmed.is_empty()
                && text.chars().count() <= MAX_ESCALATION_JUSTIFICATION_CHARS
                && !text.chars().any(|c| {
                    c.is_control()
                        || matches!(
                            c,
                            '\u{061c}'
                                | '\u{200b}'..='\u{200f}'
                                | '\u{202a}'..='\u{202e}'
                                | '\u{2060}'..='\u{206f}'
                                | '\u{feff}'
                        )
                });
            if !valid {
                return Err(format_err("invalid_escalation_justification"));
            }
            Ok(Some(CommandEscalationPlan {
                scope,
                justification: trimmed.to_owned(),
            }))
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CommandArgs {
    pub(crate) scripts: Vec<ScriptArgs>,
    // Existing callers and frozen records may not have a presentation label.
    #[serde(default, deserialize_with = "present")]
    pub(crate) description: Option<String>,
    #[serde(default, deserialize_with = "present")]
    pub(crate) timeout_ms: Option<u64>,
    #[serde(default, deserialize_with = "present")]
    pub(crate) escalate: Option<CommandEscalation>,
    #[serde(default, deserialize_with = "present")]
    pub(crate) justification: Option<String>,
}

impl CommandArgs {
    pub(crate) fn parse(arguments: &mut Value) -> Result<Self, ToolError> {
        // Normalization moves top-level argv into scripts. Check the original
        // objects first so mixed forms cannot be confused with a valid batch.
        let mixed = |item: &Value| item.get("command").is_some() && item.get("args").is_some();
        if mixed(arguments)
            || arguments["scripts"]
                .as_array()
                .is_some_and(|s| s.iter().any(mixed))
        {
            return Err(format_err("mutually_exclusive_arguments"));
        }
        normalize_command_args(arguments);
        decode(arguments)
    }

    /// A sole foreground script can specify its deadline at either level.
    /// Keep the original arguments intact for approval and history.
    pub(crate) fn batch_timeout_ms(
        &self,
        foreground: bool,
        default_ms: u64,
    ) -> Result<u64, ToolError> {
        let limit = if foreground {
            MAX_TIMEOUT_MS
        } else {
            MAX_JOB_TIMEOUT_MS
        };
        let batch = self.timeout_ms.unwrap_or(default_ms);
        if !(1..=MAX_SCRIPTS).contains(&self.scripts.len()) || !(1..=limit).contains(&batch) {
            return Err(format_err("invalid_batch"));
        }
        if self.scripts.iter().any(|script| {
            script.id.as_ref().is_some_and(|id| {
                id.trim().is_empty()
                    || id.chars().count() > MAX_SCRIPT_ID_CHARS
                    || id.chars().any(char::is_control)
            })
        }) {
            return Err(format_err("invalid_script_id"));
        }
        if self
            .scripts
            .iter()
            .any(|s| s.timeout_ms.is_some_and(|ms| !(1..=limit).contains(&ms)))
        {
            return Err(format_err("invalid_item_timeout"));
        }
        match (foreground, self.timeout_ms, self.scripts.as_slice()) {
            (true, None, [script]) => Ok(script.timeout_ms.unwrap_or(batch)),
            _ => Ok(batch),
        }
    }

    pub(crate) fn validate_host_once(
        &self,
        name: &str,
        mode: Option<crate::permission::PermissionMode>,
    ) -> Result<(), ToolError> {
        use crate::permission::PermissionMode;
        if self.escalate != Some(CommandEscalation::HostOnce) {
            return Ok(());
        }
        if !matches!(
            mode,
            Some(PermissionMode::WorkspaceWrite | PermissionMode::DangerFullAccess)
        ) {
            return Err(ToolError::new("read_only_host_escalation_denied", false));
        }
        let ("command.execute", [script]) = (name, self.scripts.as_slice()) else {
            return Err(format_err("host_once_requires_single_command"));
        };
        if script.env.as_ref().is_some_and(|env| !env.is_empty()) {
            return Err(format_err("host_once_env_unsupported"));
        }
        Ok(())
    }
}

/// A restricted caller must never be offered more than this backend exposes.
pub(crate) fn restrict_command_escalation(definition: &mut Value, allowed: impl Fn(&str) -> bool) {
    let Some(fields) = definition["function"]["parameters"]["properties"].as_object_mut() else {
        return;
    };
    let offered = |scope: &str| {
        fields
            .get("escalate")
            .and_then(|field| field["enum"].as_array())
            .is_some_and(|scopes| scopes.iter().any(|value| value == scope))
            && allowed(scope)
    };
    let schema = match (offered("network"), offered("host_once")) {
        (true, true) => host_once_schema(false),
        (true, false) => json!({
            "type":"string", "enum":["network"],
            "description":"Request sandbox network access with a brief justification."
        }),
        (false, true) => json!({
            "type":"string", "enum":["host_once"], "description":HOST_ONCE_DESCRIPTION
        }),
        (false, false) => {
            fields.remove("escalate");
            fields.remove("justification");
            return;
        }
    };
    fields.insert("escalate".into(), schema);
}

const HOST_ONCE_DESCRIPTION: &str = "host_once: ask a human to run one foreground command outside the sandbox on the workspace host, without env overrides. Give justification.";

pub(crate) fn host_once_schema(masked_host: bool) -> Value {
    let (scopes, host) = if masked_host {
        (
            json!(["network", "host", "host_once"]),
            " host: masked host access.",
        )
    } else {
        (json!(["network", "host_once"]), "")
    };
    json!({
        "type":"string", "enum": scopes,
        "description":format!("network: sandbox networking.{host} {HOST_ONCE_DESCRIPTION}")
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HelpArgs {
    #[serde(default, deserialize_with = "present")]
    names: Option<Vec<String>>,
}
pub(crate) fn decode<T: serde::de::DeserializeOwned>(v: &Value) -> Result<T, ToolError> {
    serde_json::from_value(v.clone()).map_err(|_| format_err("invalid_arguments"))
}
const SINGLE_COMMAND_FIELDS: [&str; 4] = ["executor", "args", "cwd", "env"];
const COMMAND_SHELLS: [&str; 3] = ["bash", "sh", "zsh"];

/// Only explicit shell text becomes "-c". Literal argv (including script paths)
/// is never reinterpreted. Mixed forms remain invalid for the strict decoder.
fn normalize_shell_text(args: &mut serde_json::Map<String, Value>) {
    if !args.contains_key("args")
        && args
            .get("executor")
            .and_then(Value::as_str)
            .is_some_and(|name| COMMAND_SHELLS.contains(&name))
        && args
            .get("command")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty())
        && let Some(command) = args.remove("command")
    {
        args.insert("args".into(), json!(["-c", command]));
    }
}

pub(crate) fn normalize_command_args(arguments: &mut Value) {
    let Some(args) = arguments.as_object_mut() else {
        return;
    };
    if let Some(batch) = args.get_mut("scripts") {
        if let Some(items) = batch.as_array_mut() {
            for script in items.iter_mut().filter_map(Value::as_object_mut) {
                normalize_shell_text(script);
            }
        }
        return;
    }
    normalize_shell_text(args);
    if args.contains_key("executor") && !args.contains_key("command") {
        args.entry("args").or_insert_with(|| json!([]));
    }
    let script = SINGLE_COMMAND_FIELDS
        .into_iter()
        .filter_map(|key| args.remove(key).map(|value| (key.to_owned(), value)))
        .collect();
    args.insert("scripts".into(), Value::Array(vec![Value::Object(script)]));
}

/// Keep platform limits and the registered executor list identical in both
/// forms. Do not inject optional cwd/env defaults alongside a scripts batch.
pub(crate) fn add_single_command_fields(command: &mut Value) {
    let foreground = command["function"]["name"] == "command.execute";
    let parameters = &mut command["function"]["parameters"];
    parameters["required"] = json!(["description"]);
    let props = &mut parameters["properties"];
    if foreground {
        props["scripts"]["description"] = json!(
            "A shell can mask earlier failures. Use scripts for separate exit codes. Stops on failure by default."
        );
    }
    if props["scripts"]["maxItems"] != 1 {
        let fields = &mut props["scripts"]["items"]["properties"];
        fields["id"] = json!({"type":"string","minLength":1,"maxLength":MAX_SCRIPT_ID_CHARS});
        fields["continue_on_error"] = json!({"type":"boolean","description":"Nonzero exit only."});
    }
    props["scripts"]["items"]["properties"]["timeout_ms"]["description"] = json!(if foreground {
        "Per script. Sets the total only for one script with no top-level timeout_ms."
    } else {
        "May shorten job."
    });
    let executors = props["scripts"]["items"]["properties"]["executor"]["enum"].as_array();
    let shells = COMMAND_SHELLS
        .into_iter()
        .filter(|name| executors.is_none_or(|names| names.iter().any(|v| v == name)))
        .collect::<Vec<_>>();
    if !shells.is_empty() {
        let script = &mut props["scripts"]["items"];
        script["required"] = json!(["executor"]);
        script["properties"]["command"] =
            json!({"type":"string","minLength":1,"maxLength":MAX_ARG});
        script["properties"]["args"]["description"] = json!("Literal argv. Omit command.");
        props["command"] = script["properties"]["command"].clone();
        let posix = if shells.contains(&"sh") {
            " Assume POSIX sh."
        } else {
            ""
        };
        props["command"]["description"] = json!(format!(
            "{} code. Adds -c.{posix} Omit args.",
            shells.join("/")
        ));
    }
    for field in SINGLE_COMMAND_FIELDS {
        let mut schema = props["scripts"]["items"]["properties"][field].clone();
        if let Some(object) = schema.as_object_mut() {
            object.remove("default");
        }
        props[field] = schema;
    }
    props["args"]["description"] = json!(format!(
        "Literal argv, no NUL. Batch max {MAX_ARG_BYTES} bytes incl. executors."
    ));
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct JobReadArgs {
    pub(crate) job_id: Uuid,
    #[serde(default, deserialize_with = "present")]
    pub(crate) after_seq: Option<u64>,
    #[serde(default, deserialize_with = "present")]
    pub(crate) limit: Option<usize>,
    #[serde(default, deserialize_with = "present")]
    pub(crate) timeout_ms: Option<u64>,
    #[serde(default)]
    pub(crate) inspect_process: bool,
}

// Result budgets may shrink. Never move a cursor, extend execution time,
// or reinterpret a zero result limit as a request to read data.
pub(crate) fn cap_read_args(name: &str, args: &mut Value) -> Value {
    let mut effective = Value::Null;
    let mut cap = |value: &mut Value, key: &str, max: usize| {
        if value[key].as_u64().is_some_and(|n| n > max as u64) {
            value[key] = json!(max);
            effective[key] = json!(max);
        }
    };
    match name {
        "file.search" => {
            cap(args, "limit", SEARCH_LIMIT);
            let context = if matches!(args["output"].as_str(), Some("files" | "count")) {
                0
            } else {
                MAX_SEARCH_CONTEXT
            };
            cap(args, "context_lines", context);
        }
        "context.search" | "context.event.get" => {
            for &(key, max) in crate::recall::argument_limits(name) {
                cap(args, key, max);
            }
        }
        "file.list" => cap(args, "limit", MAX_LIST_ENTRIES),
        "file.glob" => cap(args, "limit", MAX_GLOB_ENTRIES),
        "job.read" => {
            cap(args, "limit", 32);
            cap(args, "timeout_ms", 30_000);
        }
        _ => {}
    }
    effective
}

impl JobReadArgs {
    pub(crate) fn parse(args: &Value) -> Result<Self, ToolError> {
        let parsed: Self = decode(args)?;
        if parsed.job_id.is_nil()
            || parsed.limit.is_some_and(|n| !(1..=32).contains(&n))
            || parsed.timeout_ms.unwrap_or(0) > 30_000
        {
            return Err(format_err("invalid_range"));
        }
        Ok(parsed)
    }
}

pub(crate) fn job_read_definition(remote: bool) -> Value {
    let inspection = if remote {
        "Unavailable over SSH. Leave false."
    } else {
        "Local process leaders only."
    };
    json!({"type":"function","function":{"name":"job.read",
    "description":"job_id=job.id. after_seq=output.next_seq. timeout_ms waits for exit, 0 reads now.",
    "parameters":{"type":"object","additionalProperties":false,"required":["job_id"],"properties":{
        "job_id":{"type":"string","format":"uuid"},
        "inspect_process":{"type":"boolean","default":false,"description":inspection},
        "after_seq":{"type":"integer","minimum":0,"default":0},
        "limit":{"type":"integer","minimum":1,"maximum":32,"default":8},
        "timeout_ms":{"type":"integer","minimum":0,"maximum":30000,"default":0}
    }}}})
}

pub(crate) fn append_help(definitions: &mut Vec<Value>) {
    let mut names = definitions
        .iter()
        .filter_map(|t| t["function"]["name"].as_str())
        .collect::<Vec<_>>();
    names.push("help");
    definitions.push(json!({"type":"function","function":{"name":"help","description":"List visible tools or pass exact names for full schemas.",
        "parameters":{"type":"object","additionalProperties":false,"properties":{
            "names":{"type":"array","maxItems":names.len(),"items":{"type":"string","enum":names}}}}}}));
}

// Both backends accept the same arguments but have different byte limits.
pub(crate) fn file_definitions(read_max: usize, write_max: usize) -> [Value; 6] {
    let path = json!({"type":"string","minLength":1,"maxLength":MAX_PATH});
    let mut directory_path = path.clone();
    directory_path["default"] = json!(".");
    [
        json!({"type":"function","function":{"name":"file.read",
            "description":"Read UTF-8 by bytes, inclusive 1-based lines or metadata_only. If truncated, use start_line=next_line with the requested end_line or offset=next_offset with limit=end-next_offset if end is given.",
            "parameters":{"type":"object","additionalProperties":false,"required":["path"],"properties":{
                "path":path,"offset":{"type":"integer","minimum":0,"maximum":read_max,"description":"UTF-8 byte boundary, default 0. Omit line ranges."},
                "limit":{"type":"integer","minimum":1,"maximum":read_max,"description":"Maximum bytes. Must fit the first character."},
                "start_line":{"type":"integer","minimum":1,"maximum":read_max,"description":"First line, default 1."},
                "end_line":{"type":"integer","minimum":1,"maximum":read_max,"description":"Last line, default EOF."},
                "metadata_only":{"type":"boolean","description":"Return only size, line count, encoding and SHA-256. Do not combine with a range."}}}}}),
        json!({"type":"function","function":{"name":"file.write",
            "description":"Write a whole UTF-8 file (content limit in bytes). Creates by default. To replace, pass expected_sha256 from the latest read or change instead of create_new.",
            "parameters":{"type":"object","additionalProperties":false,"required":["path","content"],"properties":{
                "path":path,"content":{"type":"string","maxLength":write_max},
                "expected_sha256":{"type":"string","pattern":"^[0-9a-f]{64}$"},
                "create_new":{"type":"boolean"}}}}}),
        json!({"type":"function","function":{"name":"file.list",
            "description":"List a workspace directory by name. Omit path for the root.",
            "parameters":{"type":"object","additionalProperties":false,"properties":{
                "path":directory_path,"offset":{"type":"integer","minimum":0,"maximum":MAX_LIST_SCAN,"default":0},
                "limit":{"type":"integer","minimum":1,"maximum":MAX_LIST_ENTRIES,"default":100}}}}}),
        json!({"type":"function","function":{"name":"file.glob",
            "description":"Find workspace paths by glob. Use **/*.rs for recursive matches.",
            "parameters":{"type":"object","additionalProperties":false,"required":["pattern"],"properties":{
                "pattern":{"type":"string","minLength":1,"maxLength":MAX_SEARCH_PATTERN_BYTES,"description":"Slash-separated: * within a component, ? one scalar, ** whole components."},
                "path":directory_path,
                "kind":{"type":"string","enum":["file","directory"],"default":"file"},
                "offset":{"type":"integer","minimum":0,"maximum":MAX_SEARCH_OFFSET,"default":0},
                "limit":{"type":"integer","minimum":1,"maximum":MAX_GLOB_ENTRIES,"default":GLOB_DEFAULT_LIMIT}}}}}),
        json!({"type":"function","function":{"name":"file.search",
            "description":"Search a file or directory with a single-line literal or regex. Omit path for root. Context applies only to matches.",
            "parameters":{"type":"object","additionalProperties":false,"required":["query"],"properties":{
                "query":{"type":"string","minLength":1,"maxLength":MAX_SEARCH_QUERY_BYTES,"description":"Literal text or regex source; no CR, LF or NUL."},
                "mode":{"type":"string","enum":["literal","regex"],"default":"literal"},
                "path":directory_path,
                "glob":{"type":"string","minLength":1,"maxLength":MAX_SEARCH_PATTERN_BYTES,"description":"File filter relative to path. See file_glob syntax."},
                "context_lines":{"type":"integer","minimum":0,"maximum":MAX_SEARCH_CONTEXT,"default":SEARCH_DEFAULT_CONTEXT,"description":"Lines before and after each match, capped at 3."},
                "case_mode":{"type":"string","enum":["sensitive","insensitive"],"default":"sensitive"},
                "exclude_globs":{"type":"array","maxItems":MAX_SEARCH_EXCLUDES,"uniqueItems":true,"items":{"type":"string","minLength":1,"maxLength":MAX_SEARCH_PATTERN_BYTES}},
                "output":{"type":"string","enum":["matches","files","count"],"default":"matches"},
                "offset":{"type":"integer","minimum":0,"maximum":MAX_SEARCH_OFFSET,"default":0},
                "limit":{"type":"integer","minimum":1,"maximum":SEARCH_LIMIT,"default":SEARCH_DEFAULT_LIMIT}}}}}),
        json!({"type":"function","function":{"name":"file.edit",
            "description":"After file_read, group changes to each file in one call. Each old must match exactly once in order. Omit expected_sha256 to reuse the visible version.",
            "parameters":{"type":"object","additionalProperties":false,"required":["path","edits"],"properties":{
                "path":path,"expected_sha256":{"type":"string","pattern":"^[0-9a-f]{64}$","description":"Optional explicit file version."},
                "edits":{"type":"array","minItems":1,"maxItems":MAX_EDITS,"items":{"type":"object","additionalProperties":false,"required":["old","new"],"properties":{
                    "old":{"type":"string","minLength":1,"maxLength":write_max},
                    "new":{"type":"string","maxLength":write_max}}},"description":"Combined old/new bytes and each result must fit the file limit."}}}}}),
    ]
}

pub(crate) const WINDOWS_EXECUTOR_DESCRIPTION: &str = "Windows host executable.";

const LOCAL_COMMAND_DESCRIPTION: &str = if cfg!(windows) {
    "Local Windows host, Job Object, no OS sandbox. Use PA_SCRATCH for temporary files across commands. Use one executor or a scripts batch. Never mix forms. Use a workspace-relative cwd and paths relative to it. A timeout may leave side effects."
} else {
    "Local Linux. Use one executor or a scripts batch. Never mix forms. Sandbox: fresh /tmp per script. Workspace-write: $PA_SCRATCH persists across commands. Bash (-c/-lc): read-only uses a filtered project view. Workspace-write provides a writable project mount. Use cwd=. for Git branches and commits. If root checks fail, a clean explicit child cwd may be mounted alone without the root .git. Sensitive files require approval. Unverified Bash fails without host fallback. Root or cwd is mounted at /workspace, offline by default. Set cwd to a workspace-relative directory and use paths relative to that cwd; do not cd to a host absolute path. Native file tools take workspace-relative paths. Unknown shell shapes are not auto-approved by workspace rules. A timeout may leave side effects."
};

pub(crate) const FOREGROUND_JOB_HINT: &str =
    " After the 10-second foreground wait, job_accepted means the same command continues.";

#[cfg(test)]
pub(crate) fn definitions_for(s: &ToolSettings) -> Vec<Value> {
    definitions_with_sources(s, &BTreeMap::new())
}

fn definitions_with_sources(
    s: &ToolSettings,
    sources: &BTreeMap<String, &'static str>,
) -> Vec<Value> {
    // The startup probe covers only the built-in interpreter candidates. A
    // configured path or a program inside a shell has no such evidence.
    let detected: Vec<_> = sources
        .iter()
        .filter_map(|(name, source)| (*source == "detected").then_some(name.as_str()))
        .collect();
    let origin = if s.executors.is_empty() {
        "No registered executors.".to_owned()
    } else if detected.is_empty() {
        "Configured executors only.".to_owned()
    } else {
        let other = if detected.len() < s.executors.len() {
            " Other executors are configured."
        } else {
            ""
        };
        format!("Detected {} at startup.{other}", detected.join(", "))
    };
    let command_description = format!("{origin} {LOCAL_COMMAND_DESCRIPTION}{FOREGROUND_JOB_HINT}");
    let job_description = if cfg!(windows) {
        "Local Windows host, Job Object, command_execute policy, no OS sandbox or stdin. Use workspace-relative paths or PA_SCRATCH for experiments. For browser preview bind 127.0.0.1. Unread completion can wake the session."
    } else {
        "Local Linux, command_execute policy. Bash /workspace. Sandbox loopback is private. For browser preview use 127.0.0.1, escalate=\"network\" + justification. Unread jobs can wake you."
    };
    let path = json!({"type":"string","minLength":1,"maxLength":MAX_PATH});
    let mut directory_path = path.clone();
    directory_path["default"] = json!(".");
    let mut executors: Vec<String> = s
        .executors
        .iter()
        .flat_map(|(name, spec)| [name.clone(), spec.program.to_string_lossy().into_owned()])
        .collect();
    executors.sort();
    executors.dedup();
    let mut command_props = json!({
        "description":{"type":"string","minLength":1,"maxLength":80,"description":"Short user-facing title describing the purpose in the user's language, e.g. Find AAAA in source files. Do not copy the command or include secrets."},
        "scripts":{"type":"array","minItems":1,"maxItems":MAX_SCRIPTS,"items":{"type":"object","additionalProperties":false,"required":["executor","args"],"properties":{
            "executor":{"type":"string","enum":executors},
            "args":{"type":"array","maxItems":MAX_ARGS,"items":{"type":"string","maxLength":MAX_ARG}},
            "cwd":directory_path,
            "timeout_ms":{"type":"integer","minimum":1,"maximum":s.timeout_ms.max(MAX_TIMEOUT_MS)},
            "env":{"type":"object","default":{},"maxProperties":MAX_ENV,
                "propertyNames":{"type":"string","maxLength":128,"pattern":"^[A-Za-z_][A-Za-z0-9_]*$"},"additionalProperties":{"type":"string","maxLength":MAX_ARG},"description":"Allowlisted keys only."}}}},
        "timeout_ms":{"type":"integer","minimum":1,"maximum":s.timeout_ms.max(MAX_TIMEOUT_MS),"default":s.timeout_ms,"description":"Total limit. For long builds set top-level timeout_ms, e.g. 180000."}
    });
    if !cfg!(windows)
        && let Some(props) = command_props.as_object_mut()
    {
        props.insert(
            "escalate".into(),
            json!({
                "type": "string",
                "enum": ["network", "host"],
                "description": "Sandbox network or masked host."
            }),
        );
        props.insert(
            "justification".into(),
            json!({
                "type": "string",
                "minLength": 1,
                "maxLength": MAX_ESCALATION_JUSTIFICATION_CHARS,
                "description": "Required with escalate."
            }),
        );
    }
    if cfg!(windows) {
        command_props["scripts"]["items"]["properties"]["executor"]["description"] =
            json!(WINDOWS_EXECUTOR_DESCRIPTION);
    }
    let mut definitions = vec![
        json!({"type":"function","function":{"name":SYSTEM_TIME_TOOL,
            "description":"Read the current system time on the harness host, in RFC3339 UTC and host-local time with its UTC offset. Takes no arguments.",
            "parameters":{"type":"object","additionalProperties":false,"properties":{}}}}),
    ];
    definitions.extend(file_definitions(s.max_file_bytes, s.max_file_bytes));
    definitions.push(git_diff::definition());
    let mut command = json!({"type":"function","function":{"name":"command.execute",
        "description":command_description,
        "parameters":{"type":"object","additionalProperties":false,"required":["description","scripts"],"properties":command_props}}});
    let mut background = command.clone();
    if cfg!(all(target_os = "linux", not(target_env = "uclibc"))) {
        command["function"]["parameters"]["properties"]["escalate"] = host_once_schema(true);
    }
    add_single_command_fields(&mut command);
    definitions.push(command);
    let job_max_timeout = s.timeout_ms.max(MAX_JOB_TIMEOUT_MS);
    background["function"]["name"] = json!("job.start");
    background["function"]["description"] = json!(job_description);
    background["function"]["parameters"]["properties"]["timeout_ms"] = json!({
        "type": "integer",
        "minimum": 1,
        "maximum": job_max_timeout,
        "default": s.timeout_ms
    });
    background["function"]["parameters"]["properties"]["scripts"]["items"]["properties"]["timeout_ms"]
        ["maximum"] = json!(job_max_timeout);
    add_single_command_fields(&mut background);
    // The same limits are declared by the single command fields. Keep the
    // batch form compact, including for providers without schema references.
    let nested =
        &mut background["function"]["parameters"]["properties"]["scripts"]["items"]["properties"];
    nested["executor"] = json!({"type":"string"});
    nested["env"] = json!({"type":"object","additionalProperties":{"type":"string"}});
    nested["args"] = json!({"type":"array","items":{"type":"string"}});
    definitions.push(background);
    definitions.push(job_read_definition(false));
    append_help(&mut definitions);
    definitions
}

fn brief_help_description(text: &str) -> String {
    let mut out: String = text.chars().take(240).collect();
    if text.chars().nth(240).is_some() {
        out.push_str("...");
    }
    out
}

/// A bounded no-argument help index. Full schemas remain available through
/// named help so the index does not repeat every tool's parameters.
pub(crate) fn help_index(definitions: &[Value]) -> Value {
    let tools = definitions
        .iter()
        .filter_map(|definition| {
            let function = definition.get("function")?;
            let name = function.get("name")?.as_str()?;
            let description = function
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let required = function
                .pointer("/parameters/required")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            Some(json!({
                "name": name,
                "description": brief_help_description(description),
                "required": required,
            }))
        })
        .collect::<Vec<_>>();
    json!({
        "index": true,
        "tools": tools,
        "hint": "Call help with names to read a complete schema.",
    })
}

// A command and its background continuation retain the same directory until
// the last user releases it. Allocation happens only on the execution path.
#[derive(Default)]
pub(crate) struct Scratch(std::sync::OnceLock<tempfile::TempDir>);

#[cfg(all(
    test,
    any(windows, all(target_os = "linux", not(target_env = "uclibc")))
))]
#[path = "../tests/unit/tools/scratch.rs"]
mod scratch_tests;

#[cfg(any(all(target_os = "linux", not(target_env = "uclibc")), windows))]
impl Scratch {
    fn path(&self) -> Result<&Path, ToolError> {
        if let Some(dir) = self.0.get() {
            return Ok(dir.path());
        }
        let mut builder = tempfile::Builder::new();
        builder.prefix("pa-scratch-");
        #[cfg(target_os = "linux")]
        let dir = {
            use std::os::unix::fs::PermissionsExt;
            builder
                .permissions(std::fs::Permissions::from_mode(0o700))
                .tempdir_in("/tmp")
        };
        #[cfg(windows)]
        let dir = builder.tempdir();
        let dir = dir.map_err(|_| err("scratch_unavailable"))?;
        Ok(self.0.get_or_init(|| dir).path())
    }
}

#[cfg(all(target_os = "linux", not(target_env = "uclibc")))]
mod backend;
pub(crate) mod git_diff;
mod process_observation;
#[cfg(windows)]
mod windows_backend;
pub(crate) use process_observation::ProcessTracker;
#[cfg(any(all(target_os = "linux", not(target_env = "uclibc")), windows))]
pub(crate) mod discovery;

pub(crate) fn executor_discovery_response(executors: &[Value], _local: bool) -> Value {
    #[cfg(windows)]
    if _local {
        let status =
            discovery::windows_python_status(executors, std::env::var_os("PATH").as_deref());
        return json!({"executors": executors, "python_status": status});
    }
    json!({"executors": executors})
}

#[cfg(any(all(target_os = "linux", not(target_env = "uclibc")), windows))]
pub(crate) const EXECUTOR_DISCOVERY_SUPPORTED: bool = true;
#[cfg(not(any(all(target_os = "linux", not(target_env = "uclibc")), windows)))]
pub(crate) const EXECUTOR_DISCOVERY_SUPPORTED: bool = false;

#[cfg(all(target_os = "linux", not(target_env = "uclibc")))]
pub(crate) use backend::CredentialProtection;
#[cfg(all(target_os = "linux", not(target_env = "uclibc")))]
pub(crate) use backend::secret_component;
#[cfg(all(target_os = "linux", not(target_env = "uclibc")))]
pub use backend::{PreparedTool, ToolHost};

#[cfg(windows)]
pub(crate) use windows_backend::CredentialProtection;
#[cfg(windows)]
pub use windows_backend::{PreparedTool, ToolHost};

#[cfg(not(all(target_os = "linux", not(target_env = "uclibc"))))]
pub(crate) fn secret_component(value: &str) -> bool {
    let s = value.to_ascii_lowercase();
    s == ".env"
        || s.starts_with(".env.")
        || s == ".ssh"
        || s == ".gnupg"
        || s == ".aws"
        || s == ".azure"
        || s == ".kube"
        || s == ".netrc"
        || s == ".npmrc"
        || s == ".pypirc"
        || s == ".git-credentials"
        || s == "credentials"
        || s.starts_with("credentials.")
        || s == "secrets"
        || s.starts_with("secrets.")
        || s == "id_rsa"
        || s.starts_with("id_rsa.")
        || s.starts_with("id_ed25519")
        || s.starts_with("id_ecdsa")
        || s.starts_with("id_dsa")
        || s.ends_with(".pem")
        || s.ends_with(".key")
        || s.ends_with(".p12")
        || s.ends_with(".pfx")
        || s.ends_with(".keystore")
        || s == ".git"
        || s.starts_with(".progressive-agent-tmp-")
}

#[cfg(not(any(all(target_os = "linux", not(target_env = "uclibc")), windows)))]
#[derive(Clone, Default)]
pub(crate) struct CredentialProtection;

impl ToolHost {
    pub(crate) fn stage_catalog_credentials(
        &self,
        catalog: &crate::providers::catalog::ProviderCatalog,
    ) -> Result<CredentialProtection, crate::wire::RpcError> {
        self.stage_credential_protection(catalog.credential_file_paths())
            .map_err(|error| {
                crate::wire::RpcError::invalid_params(
                    "provider credential reference cannot be protected",
                )
                .with_data(json!({"field": "api_key_file", "code": error.code}))
            })
    }
}

#[cfg(not(any(all(target_os = "linux", not(target_env = "uclibc")), windows)))]
mod unsupported {
    use super::*;
    pub struct ToolHost;
    pub struct PreparedTool {
        pub call_id: Uuid,
        pub name: String,
        pub arguments: Value,
        pub instruction_scopes: Vec<InstructionScope>,
        pub risk: Risk,
        pub risk_reasons: Vec<String>,
        pub summary: String,
        pub digest: String,
        _plan: (),
    }
    impl fmt::Debug for PreparedTool {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("PreparedTool { redacted }")
        }
    }
    impl PreparedTool {
        pub(crate) fn bind_scratch(&mut self, _: std::sync::Arc<Scratch>) {}

        pub(crate) fn allows_full_access_host_command(&self) -> bool {
            false
        }

        pub(crate) fn command_authority(&self) -> Option<CommandAuthority> {
            self.allows_full_access_host_command()
                .then_some(CommandAuthority::FullAccess)
        }

        pub(crate) fn confined_builtin_mutation_reason(&self) -> Option<&'static str> {
            None
        }
    }
    impl ToolHost {
        pub fn new(_: &Path, _: ToolSettings) -> Result<Self, ToolError> {
            Err(err("unsupported_platform"))
        }
        pub(crate) fn approval_command_execution_boundaries(
            &self,
            _: &PreparedTool,
        ) -> Option<Vec<&'static str>> {
            None
        }
        pub(crate) fn approval_command_cwds(&self, _: &PreparedTool) -> Option<Vec<PathBuf>> {
            None
        }
        pub(crate) fn approval_command_escalation(
            &self,
            _: &PreparedTool,
        ) -> Option<CommandEscalationPlan> {
            None
        }
        pub(crate) fn approval_command_network_access(
            &self,
            _: &PreparedTool,
        ) -> Option<Vec<bool>> {
            None
        }
        pub fn protect(&mut self, _: &Path) -> Result<(), ToolError> {
            Err(err("unsupported_platform"))
        }
        pub fn protect_credentials<'a>(
            &self,
            _: impl IntoIterator<Item = &'a Path>,
        ) -> Result<(), ToolError> {
            // No workspace file/command capability exists on this backend.
            Ok(())
        }
        #[doc(hidden)]
        pub fn reserve_workbench_credentials(
            &self,
            _: &[(PathBuf, PathBuf)],
        ) -> Result<(), ToolError> {
            Ok(())
        }
        pub(crate) fn stage_credential_protection<'a>(
            &self,
            _: impl IntoIterator<Item = &'a Path>,
        ) -> Result<CredentialProtection, ToolError> {
            Ok(CredentialProtection)
        }
        pub(crate) fn publish_credential_protection(&self, _: CredentialProtection) {}
        pub(crate) fn retain_uncertain_credential_protection(&self, _: CredentialProtection) {}
        pub(crate) fn expand_home_path(raw: &str) -> PathBuf {
            PathBuf::from(raw)
        }
        pub(crate) fn outside_workspace(&self, _: &Path) -> bool {
            false
        }
        pub(crate) fn selected_home_dir_reader(
            &self,
            _: &Path,
            _: &[PathBuf],
        ) -> Result<Self, ToolError> {
            Err(err("unsupported_platform"))
        }
        pub(crate) fn selected_file_reader(&self, _: &Path) -> Result<Self, ToolError> {
            Err(err("unsupported_platform"))
        }
        pub(crate) fn note_host(_: &Path, _: NoteFile) -> Result<Self, ToolError> {
            Err(err("unsupported_platform"))
        }
        pub fn workspace_root(&self) -> &Path {
            Path::new("")
        }
        pub fn location(&self) -> crate::workspace_backend::WorkspaceLocation {
            crate::workspace_backend::WorkspaceLocation::local(PathBuf::new())
        }
        pub(crate) fn local_os_sandbox_available(&self) -> bool {
            false
        }
        pub(crate) fn read_image_source(
            &self,
            _: &crate::images::ImageSource,
        ) -> Result<Vec<u8>, ToolError> {
            Err(ToolError::new("unsupported_platform", false))
        }
        pub fn context_info(&self) -> Value {
            json!({"workspace_root":null,"display":null,"location":self.location().wire_location(),"os":std::env::consts::OS,
                "arch":std::env::consts::ARCH,"backend":"unsupported","supported":false,
                "executors":[],"os_sandbox":false,
                "limitations":["ToolHost construction and all tool execution fail closed on this platform"]})
        }
        pub fn definitions(&self) -> Vec<Value> {
            Vec::new()
        }
        pub fn executor_info(&self) -> Vec<Value> {
            Vec::new()
        }
        pub fn prepare(&self, _: Uuid, _: &str, _: Value) -> Result<PreparedTool, ToolError> {
            Err(err("unsupported_platform"))
        }
        pub(crate) fn prepare_with_limits(
            &self,
            call_id: Uuid,
            name: &str,
            arguments: Value,
            _: &CancellationToken,
            _: std::time::Instant,
        ) -> Result<PreparedTool, ToolError> {
            self.prepare(call_id, name, arguments)
        }
        pub(crate) fn prepare_with_mode(
            &self,
            call_id: Uuid,
            name: &str,
            arguments: Value,
            _: crate::permission::PermissionMode,
            _: &CancellationToken,
            _: std::time::Instant,
        ) -> Result<PreparedTool, ToolError> {
            self.prepare(call_id, name, arguments)
        }
        pub async fn execute_background(
            &self,
            prepared: PreparedTool,
            cancel: CancellationToken,
            start: StartFn,
            revoked: std::sync::Arc<std::sync::atomic::AtomicBool>,
            output: OutputFn,
        ) -> ToolOutcome {
            self.execute_background_observed(
                prepared,
                cancel,
                start,
                revoked,
                output,
                std::sync::Arc::new(ProcessTracker::new()),
            )
            .await
        }

        pub(crate) async fn execute_background_observed(
            &self,
            _: PreparedTool,
            _: CancellationToken,
            _: StartFn,
            _: std::sync::Arc<std::sync::atomic::AtomicBool>,
            _: OutputFn,
            _: std::sync::Arc<ProcessTracker>,
        ) -> ToolOutcome {
            failure(err("unsupported_platform"), "none")
        }
        pub(crate) async fn execute_observed(
            &self,
            _: PreparedTool,
            _: CancellationToken,
            _: StartFn,
            _: Option<std::time::Instant>,
            _: std::sync::Arc<std::sync::atomic::AtomicBool>,
            _: (OutputFn, std::sync::Arc<ProcessTracker>),
        ) -> ToolOutcome {
            failure(err("unsupported_platform"), "none")
        }
        pub async fn execute(
            &self,
            _: PreparedTool,
            _: CancellationToken,
            _: StartFn,
        ) -> ToolOutcome {
            failure(err("unsupported_platform"), "none")
        }
        pub async fn execute_with_deadline(
            &self,
            _: PreparedTool,
            _: CancellationToken,
            _: StartFn,
            _: std::time::Instant,
        ) -> ToolOutcome {
            failure(err("unsupported_platform"), "none")
        }
        pub async fn execute_with_deadline_and_revocation(
            &self,
            _: PreparedTool,
            _: CancellationToken,
            _: StartFn,
            _: std::time::Instant,
            _: std::sync::Arc<std::sync::atomic::AtomicBool>,
        ) -> ToolOutcome {
            failure(err("unsupported_platform"), "none")
        }
    }
}
#[cfg(not(any(all(target_os = "linux", not(target_env = "uclibc")), windows)))]
pub use unsupported::{PreparedTool, ToolHost};

#[cfg(all(test, target_os = "linux", not(target_env = "uclibc")))]
#[path = "../tests/unit/tools/tests.rs"]
mod tests;

#[cfg(all(
    test,
    any(windows, all(target_os = "linux", not(target_env = "uclibc")))
))]
#[path = "../tests/unit/tools/batch.rs"]
mod batch_tests;

#[cfg(all(
    test,
    any(all(target_os = "linux", not(target_env = "uclibc")), windows)
))]
#[test]
fn workspace_note_host_is_limited_to_one_file_and_keeps_workspace_write_policy() {
    let dir = tempfile::tempdir().unwrap();
    let note = NoteFile::Workspace;
    let path = note.file_name();
    std::fs::write(dir.path().join(path), "note").unwrap();
    let host = ToolHost::note_host(dir.path(), note).unwrap();
    let prepare = |name, args| host.prepare(Uuid::new_v4(), name, args);
    let write = |text: &str| {
        prepare(
            "file.write",
            json!({"path":path, "content":text, "expected_sha256":crate::blackboard::sha256_hex(b"note")}),
        )
    };
    assert_eq!(write("updated").unwrap().risk, Risk::Ask);
    assert_eq!(
        write(&"x".repeat(note.max_bytes() + 1)).unwrap_err().code,
        "content_too_large"
    );
    assert_eq!(write("bad\0").unwrap_err().code, "invalid_content");
    for (name, args) in [
        ("file.read", json!({"path":"other.md"})),
        ("file.search", json!({"path":".", "query":"secret"})),
        ("file.list", json!({"path":"."})),
    ] {
        assert_eq!(prepare(name, args).unwrap_err().code, "outside_workspace");
    }
}

/// Build a bounded inline preview for command output.
/// When `text` exceeds `limit` and `limit >= 256`, keeps ~40% head and ~60% tail
/// separated by an omission marker so compiler errors, stack traces, and test
/// summaries at the bottom remain visible without reading the full artifact.
/// For tiny limits (`limit < 256`), keeps a plain UTF-8 prefix.
pub(crate) fn preview_head_tail(text: &str, limit: usize) -> (String, bool) {
    if text.len() <= limit {
        return (text.to_owned(), false);
    }
    if limit < 256 {
        let mut end = limit.min(text.len());
        while end > 0 && !text.is_char_boundary(end) {
            end -= 1;
        }
        return (text[..end].to_owned(), true);
    }
    const MARKER_RESERVE: usize = 80;
    let body_budget = limit.saturating_sub(MARKER_RESERVE);
    let head_budget = body_budget * 2 / 5;
    let tail_budget = body_budget.saturating_sub(head_budget);

    let mut head_end = head_budget.min(text.len());
    while head_end > 0 && !text.is_char_boundary(head_end) {
        head_end -= 1;
    }
    let mut tail_start = text.len().saturating_sub(tail_budget);
    while tail_start < text.len() && !text.is_char_boundary(tail_start) {
        tail_start += 1;
    }
    if tail_start <= head_end {
        let mut end = limit.min(text.len());
        while end > 0 && !text.is_char_boundary(end) {
            end -= 1;
        }
        return (text[..end].to_owned(), true);
    }
    let omitted = tail_start.saturating_sub(head_end);
    let marker = format!("\n... [{omitted} bytes omitted] ...\n");
    let mut out =
        String::with_capacity((head_end + marker.len() + (text.len() - tail_start)).min(limit));
    out.push_str(&text[..head_end]);
    out.push_str(&marker);
    out.push_str(&text[tail_start..]);
    (out, true)
}

#[cfg(test)]
mod preview_head_tail_tests {
    use super::preview_head_tail;

    #[cfg(any(all(target_os = "linux", not(target_env = "uclibc")), windows))]
    #[test]
    fn file_read_distinguishes_byte_limits_from_preview_budgets_and_eof() {
        let bytes = "x界".as_bytes();
        let read = |offset: usize, limit: usize, budget| {
            super::decode::<super::ReadArgs>(
                &serde_json::json!({"path":"f","offset":offset,"limit":limit}),
            )
            .unwrap()
            .text_result(bytes, budget)
        };
        assert!(matches!(read(1, 2, 4), Err(error) if error.code == "limit_too_small_for_utf8"));
        let page = read(1, 3, 1).unwrap();
        assert_eq!(page.result["preview_truncated"], true);
        assert!(page.result.get("next_offset").is_none());
        assert_eq!(page.artifacts[0].bytes, &bytes[1..]);
        let eof = read(bytes.len(), 1, 1).unwrap();
        assert_eq!(eof.result["preview"], "");
        assert_eq!(eof.result["preview_truncated"], false);
        assert!(eof.artifacts.is_empty());
    }

    #[cfg(any(all(target_os = "linux", not(target_env = "uclibc")), windows))]
    #[test]
    fn file_read_line_pages_keep_the_selection_and_resume_inside_long_lines() {
        let bytes = "head\na\r\n界\nlast".as_bytes();
        let page = |first, budget| {
            super::decode::<super::ReadArgs>(&serde_json::json!({"path":"f", "start_line":first}))
                .unwrap()
                .text_result(bytes, budget)
                .unwrap()
        };
        let first = page(2, 6);
        assert_eq!(first.result["preview"], "a\r\n");
        assert_eq!(first.result["end_line"], 2);
        assert_eq!(first.result["next_line"], 3);
        assert_eq!(first.result["end"], bytes.len());
        assert_eq!(first.artifacts[0].bytes, &bytes[5..]);

        let long = page(3, 3);
        assert_eq!(long.result["preview"], "界");
        assert!(long.result["end_line"].is_null());
        assert!(long.result.get("next_line").is_none());
        assert_eq!(long.result["next_offset"], 11);
        assert_eq!(long.result["sha256"], first.result["sha256"]);
        let rest = page(4, 4);
        assert_eq!(rest.result["preview"], "last");
        assert_eq!(rest.result["end_line"], 4);
        assert!(rest.result.get("next_line").is_none());
        assert!(rest.artifacts.is_empty());
    }

    #[test]
    fn command_timeout_hint_uses_the_interrupted_scripts_actual_boundary() {
        use serde_json::json;
        for (boundary, effect, private_tmp) in [
            ("bubblewrap_workspace_repositories", "unknown", true),
            ("bubblewrap_read_only_workspace_view", "none", true),
            ("bubblewrap_masked_host", "unknown", false),
            ("host_no_os_sandbox", "unknown", false),
        ] {
            let mut result = json!({"code":"timeout","scripts":[{
                "execution_boundary":boundary,"timed_out":true,"reaped":true
            }]});
            assert_eq!(
                super::annotate_command_result("command.execute", "failed", effect, &mut result),
                effect == "unknown"
            );
            let hint = result["hint"].as_str().unwrap();
            assert!(hint.contains("was reaped"));
            assert_eq!(hint.contains("fresh /tmp"), private_tmp);
        }

        let mut job = json!({"timed_out":true,"job":{"status":"running"}});
        assert!(!super::annotate_command_result(
            "job.read",
            "completed",
            "read",
            &mut job
        ));
        assert!(job.get("hint").is_none());
        job = json!({"timed_out":false,"job":{"status":"cancelled","result":{"scripts":[{
            "execution_boundary":"bubblewrap_writable_workspace","cancelled":true,"reaped":true
        }]}}});
        assert!(!super::annotate_command_result(
            "job.read",
            "completed",
            "read",
            &mut job
        ));
        assert!(job["hint"].as_str().unwrap().contains("fresh /tmp"));

        // A lost SSH receipt may leave only a previous script's successful result.
        let mut lost = json!({"code":"plugin_disconnected","scripts":[{
            "execution_boundary":"bubblewrap_writable_workspace","reaped":true,"exit_code":0
        }]});
        assert!(super::annotate_command_result(
            "command.execute",
            "failed",
            "unknown",
            &mut lost
        ));
        let hint = lost["hint"].as_str().unwrap();
        assert!(hint.contains("may still be running") && !hint.contains("/tmp"));
    }

    #[test]
    fn mixed_command_arguments_are_diagnosed_per_script_before_normalization() {
        use serde_json::json;
        for mut call in [
            json!({"executor":"sh","command":"pwd","args":[]}),
            json!({"command":"git status","args":["git","status"]}),
            json!({"scripts":[{"executor":"sh","command":"pwd"},{"executor":"sh","command":"pwd","args":null}]}),
        ] {
            let original = call.clone();
            let error = super::CommandArgs::parse(&mut call).err().unwrap();
            assert_eq!(call, original);
            assert_eq!(
                error.rejection_result(),
                json!({
                    "code":"mutually_exclusive_arguments","format_error":true,"fields":["command","args"]
                })
            );
        }
        let mut batch = json!({"scripts":[
            {"executor":"sh","command":"false; pwd"},
            {"executor":"sh","args":["-c","pwd"]}
        ]});
        let parsed = super::CommandArgs::parse(&mut batch).unwrap();
        assert_eq!(parsed.scripts[0].args, ["-c", "false; pwd"]);
        assert_eq!(parsed.scripts[1].args, ["-c", "pwd"]);
    }

    #[test]
    fn command_guidance_reflects_local_registered_shells() {
        let mut settings = super::ToolSettings::default();
        for name in ["python3", "bash", "sh"] {
            settings.executors.insert(
                name.into(),
                super::ExecutorSpec {
                    program: format!("/bin/{name}").into(),
                    env_allowlist: Vec::new(),
                },
            );
            for tool in super::definitions_for(&settings) {
                let f = &tool["function"];
                if !matches!(f["name"].as_str(), Some("command.execute" | "job.start")) {
                    continue;
                }
                let host = if cfg!(windows) {
                    "Local Windows"
                } else {
                    "Local Linux"
                };
                assert!(f["description"].as_str().unwrap().contains(host));
                let props = &f["parameters"]["properties"];
                let argv = props["args"]["description"].as_str().unwrap();
                assert!(argv.contains("131072 bytes"));
                let command = props["command"]["description"].as_str().unwrap_or_default();
                assert_eq!(command.is_empty(), name == "python3");
                assert_eq!(command.contains("Adds -c"), name != "python3");
                assert_eq!(command.contains("POSIX sh"), name == "sh");
                assert!(!command.contains("zsh"));
                if f["name"] == "command.execute" {
                    let batch = props["scripts"]["description"].as_str().unwrap();
                    assert!(
                        batch.contains("separate exit codes") && batch.contains("Stops on failure")
                    );
                }
            }
        }
    }

    #[test]
    fn shell_command_is_explicit_and_never_rewrites_literal_argv() {
        use serde_json::json;
        let mut single = json!({"executor":"bash","command":"echo 'hello world'","timeout_ms":999});
        super::normalize_command_args(&mut single);
        assert_eq!(
            single,
            json!({"scripts":[{"executor":"bash","args":["-c","echo 'hello world'"]}],"timeout_ms":999})
        );
        for original in [
            json!(["run.sh", "x"]),
            json!(["-lc", "pwd"]),
            json!(["pwd"]),
        ] {
            let mut args = json!({"executor":"bash","args":original});
            super::normalize_command_args(&mut args);
            assert_eq!(args["scripts"][0]["args"], original);
        }
        for mut args in [
            json!({"executor":"bash","args":[],"command":"pwd"}),
            json!({"executor":"git","command":"status"}),
            json!({"executor":"bash","command":" "}),
            json!({"scripts":[],"command":"pwd"}),
        ] {
            super::normalize_command_args(&mut args);
            assert!(super::decode::<super::CommandArgs>(&args).is_err());
        }
    }

    #[test]
    fn shell_batches_keep_argv_literal_and_reject_ambiguous_forms() {
        use serde_json::json;
        let mut batch = json!({"scripts":[
            {"executor":"bash","command":"echo hello","timeout_ms":1250},
            {"executor":"sh","args":["-c","pwd"]},
            {"executor":"bash","args":["run script","x"]},
            {"executor":"zsh","command":"pwd"}
        ]});
        super::normalize_command_args(&mut batch);
        let args = super::decode::<super::CommandArgs>(&batch).unwrap();
        assert_eq!(args.scripts[0].args, ["-c", "echo hello"]);
        assert_eq!(args.scripts[0].timeout_ms, Some(1250));
        assert_eq!(args.scripts[1].args, ["-c", "pwd"]);
        assert_eq!(args.scripts[2].args, ["run script", "x"]);
        assert_eq!(args.scripts[3].args, ["-c", "pwd"]);
        for script in [
            json!({"executor":"bash","command":"pwd","args":["-c","date"]}),
            json!({"executor":"python3","command":"pwd"}),
            json!({"executor":"bash","command":" "}),
        ] {
            let mut invalid = json!({"scripts":[script]});
            super::normalize_command_args(&mut invalid);
            assert!(super::decode::<super::CommandArgs>(&invalid).is_err());
        }
    }

    #[test]
    fn edit_version_and_text_errors_are_distinct() {
        use serde_json::json;
        let mut args = json!({"path":"file","edits":[{"old":"abc","new":"d"}]});
        let error = |args: &serde_json::Value| super::EditArgs::parse(args, 4).err().unwrap().code;
        assert_eq!(error(&args), "file_version_unavailable");
        args["expected_sha256"] = json!("stale");
        assert_eq!(error(&args), "invalid_sha256");
        args["expected_sha256"] = json!("a".repeat(64));
        assert!(super::EditArgs::parse(&args, 4).is_ok());
        args["edits"][0]["old"] = json!("abcd");
        assert_eq!(error(&args), "content_too_large");
        args["edits"][0]["old"] = json!("");
        assert_eq!(error(&args), "empty_edit_old");
    }

    #[test]
    fn read_limits_only_shrink_and_never_move_cursors_or_execution_deadlines() {
        use serde_json::json;
        for (name, max) in [
            ("file.list", 256),
            ("file.glob", 256),
            ("file.search", 100),
            ("job.read", 32),
        ] {
            let mut args = json!({"limit":9999,"offset":10001,"timeout_ms":60000});
            super::cap_read_args(name, &mut args);
            assert_eq!(args["limit"], max);
            assert_eq!(args["offset"], 10001);
            assert_eq!(
                args["timeout_ms"],
                if name == "job.read" { 30000 } else { 60000 }
            );
        }
        for name in ["command.execute", "job.start"] {
            let mut args = json!({"timeout_ms":60000});
            super::cap_read_args(name, &mut args);
            assert_eq!(args["timeout_ms"], 60000);
        }
    }

    #[cfg(any(target_os = "linux", windows))]
    #[tokio::test]
    async fn search_document_is_confined_to_that_file_and_preserves_paging() {
        use serde_json::json;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir(root.join("设计文档")).unwrap();
        let path = "设计文档/协议.md";
        std::fs::write(root.join(path), "before\nneedle1\nneedle2\n").unwrap();
        std::fs::write(root.join("设计文档/other.md"), "needle3").unwrap();
        let host = super::ToolHost::new(root, super::ToolSettings::default()).unwrap();
        for (output, expected) in [("matches", 2), ("count", 1), ("files", 1)] {
            let prepared=host.prepare(uuid::Uuid::new_v4(),"file.search",json!({"path":path,"query":"needle","output":output,"context_lines":6,"limit":150})).unwrap();
            let out = host
                .execute(
                    prepared,
                    tokio_util::sync::CancellationToken::new(),
                    Box::new(|| Ok(())),
                )
                .await;
            assert_eq!(out.status, "completed", "{}", out.result);
            let key = if output == "matches" {
                "matches"
            } else {
                "files"
            };
            let rows = out.result[key].as_array().unwrap();
            assert_eq!(rows.len(), expected, "{}", out.result);
            assert!(
                rows.iter().all(|row| if output == "files" {
                    row == path
                } else {
                    row["path"] == path
                }),
                "{}",
                out.result
            );
        }
        let absent = host
            .prepare(
                uuid::Uuid::new_v4(),
                "file.search",
                json!({"path":"absent.md","query":"needle"}),
            )
            .unwrap();
        let outcome = host
            .execute(
                absent,
                tokio_util::sync::CancellationToken::new(),
                Box::new(|| Ok(())),
            )
            .await;
        assert_eq!(outcome.result["code"], "not_found");
        assert!(outcome.result.get("same_directory_candidates").is_none());
    }

    #[cfg(any(target_os = "linux", windows))]
    #[tokio::test]
    async fn missing_file_suggestions_keep_matches_at_the_scan_limit() {
        let dir = tempfile::tempdir().unwrap();
        // Every entry is a close match, regardless of directory iteration order.
        for i in 0..=pa_plugin_protocol::workspace::SUGGESTION_SCAN_LIMIT {
            std::fs::write(dir.path().join(format!("module_{i:03}.rs")), "").unwrap();
        }
        let host = super::ToolHost::new(dir.path(), super::ToolSettings::default()).unwrap();
        let plan = host
            .prepare(
                uuid::Uuid::new_v4(),
                "file.read",
                serde_json::json!({"path":"module_xyz.rs"}),
            )
            .unwrap();
        let outcome = host
            .execute(
                plan,
                tokio_util::sync::CancellationToken::new(),
                Box::new(|| Ok(())),
            )
            .await;
        assert_eq!(outcome.result["code"], "not_found");
        assert_eq!(
            outcome.result["same_directory_candidates"]
                .as_array()
                .map(Vec::len),
            Some(3)
        );
    }

    #[cfg(any(target_os = "linux", windows))]
    #[tokio::test]
    async fn missing_file_suggestions_require_admission_and_never_redirect_writes() {
        use serde_json::json;
        use tokio_util::sync::CancellationToken;
        use uuid::Uuid;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("src/test_ipc_rpc_peers.cpp")).unwrap();
        std::fs::write(root.join("src/test_ipc_peer.cpp"), "not for the receipt").unwrap();
        std::fs::write(root.join("src/.test_ipc_rpc_peer.cpp"), "hidden").unwrap();
        std::fs::write(root.join("test_ipc_rpc_peek.cpp"), "wrong directory").unwrap();
        let path = "src/test_ipc_rpc_peer.cpp";
        let host = super::ToolHost::new(root, super::ToolSettings::default()).unwrap();
        for (name, args) in [
            ("file.read", json!({"path":path})),
            ("file.search", json!({"path":path,"query":"needle"})),
        ] {
            let plan = || host.prepare(Uuid::new_v4(), name, args.clone()).unwrap();
            let blocked = host
                .execute(
                    plan(),
                    CancellationToken::new(),
                    Box::new(|| Err(super::ToolError::new("denied", false))),
                )
                .await;
            assert_eq!(blocked.result["code"], "denied");
            assert!(blocked.result.get("same_directory_candidates").is_none());
            let out = host
                .execute(plan(), CancellationToken::new(), Box::new(|| Ok(())))
                .await;
            assert_eq!(out.status, "failed");
            assert_eq!(
                out.result,
                json!({"code":"not_found","format_error":false,
                "same_directory_candidates":["test_ipc_peer.cpp"]})
            );
        }
        for (name, args) in [
            (
                "file.write",
                json!({"path":path,"expected_sha256":"a".repeat(64),"content":"new"}),
            ),
            (
                "file.edit",
                json!({"path":path,"expected_sha256":"a".repeat(64),"edits":[{"old":"x","new":"y"}]}),
            ),
        ] {
            assert_eq!(
                host.prepare(Uuid::new_v4(), name, args).err().unwrap().code,
                "not_found"
            );
        }
        assert!(!root.join(path).exists());
        assert_eq!(
            std::fs::read_to_string(root.join("src/test_ipc_peer.cpp")).unwrap(),
            "not for the receipt"
        );
    }

    #[test]
    fn head_tail_preserves_top_and_bottom_and_respects_utf8_and_tiny_limits() {
        assert_eq!(preview_head_tail("short", 1024), ("short".into(), false));
        // Tiny limits preserve legacy head-prefix behavior for existing unit tests.
        assert_eq!(preview_head_tail("abcdefgh", 4), ("abcd".into(), true));

        let head = "HEADER_LINE: build started\n";
        let middle = "中".repeat(2000);
        let tail = "\nERROR[E0308]: mismatched types\ntest result: FAILED. 1 failed\n";
        let full = format!("{head}{middle}{tail}");
        let (preview, truncated) = preview_head_tail(&full, 512);
        assert!(truncated);
        assert!(preview.len() <= 512, "preview len {} > 512", preview.len());
        assert!(preview.starts_with(head));
        assert!(preview.contains("bytes omitted]"));
        assert!(preview.ends_with(tail));
    }

    #[test]
    fn command_escalation_validation_and_platform_schema_contract() {
        use super::{
            CommandEscalation, ToolSettings, definitions_for, validate_command_escalation,
        };

        assert_eq!(validate_command_escalation(None, None).unwrap(), None);
        assert_eq!(
            validate_command_escalation(Some(CommandEscalation::Network), None)
                .unwrap_err()
                .code,
            "escalation_justification_required"
        );
        assert_eq!(
            validate_command_escalation(None, Some("need crates.io".into()))
                .unwrap_err()
                .code,
            "unexpected_escalation_justification"
        );
        for bad in [
            "",
            "   ",
            "line1\nline2",
            "spoof\u{202e}txt",
            "zw\u{200b}space",
            &"a".repeat(241),
        ] {
            assert_eq!(
                validate_command_escalation(Some(CommandEscalation::Network), Some(bad.into()))
                    .unwrap_err()
                    .code,
                "invalid_escalation_justification",
                "should reject invalid justification {bad:?}"
            );
        }
        let ok = validate_command_escalation(
            Some(CommandEscalation::Host),
            Some("  run system docker socket check  ".into()),
        )
        .unwrap()
        .unwrap();
        assert_eq!(ok.scope, CommandEscalation::Host);
        assert_eq!(ok.justification, "run system docker socket check");

        let defs = definitions_for(&ToolSettings::default());
        let cmd = defs
            .iter()
            .find(|d| d["function"]["name"] == "command.execute")
            .unwrap();
        let props = &cmd["function"]["parameters"]["properties"];
        let job = defs
            .iter()
            .find(|d| d["function"]["name"] == "job.start")
            .unwrap();
        let index = super::help_index(&defs);
        let guidance = index["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|card| card["name"] == "job.start")
            .unwrap()["description"]
            .as_str()
            .unwrap();
        for text in [job["function"]["description"].as_str().unwrap(), guidance] {
            assert!(text.contains("browser preview") && text.contains("127.0.0.1"));
            assert_eq!(text.contains("escalate=\"network\""), !cfg!(windows));
            assert_eq!(text.contains("justification"), !cfg!(windows));
        }
        let job_scope = &job["function"]["parameters"]["properties"]["escalate"];
        if cfg!(all(target_os = "linux", not(target_env = "uclibc"))) {
            assert_eq!(props["escalate"], super::host_once_schema(true));
        } else {
            assert_eq!(job_scope, &props["escalate"]);
        }
        if cfg!(windows) {
            assert!(props.get("escalate").is_none());
            assert!(props.get("justification").is_none());
        } else {
            assert_eq!(job_scope["enum"], serde_json::json!(["network", "host"]));
            assert!(props.get("justification").is_some());
        }
    }
}
