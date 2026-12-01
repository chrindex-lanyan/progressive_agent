//! M1 tools. Core owns intent, approval, one-shot admission and asset persistence.
//!
//! Linux workspace file access uses cap-std. Eligible registered commands use
//! Ask only with verified OS isolation; host plans are marked Manual and
//! disclose service-account access. Read-only sessions never use a host plan.
//! Conditional writes cover cooperating in-process hosts, not external
//! editors. Unsupported platforms fail closed rather than weaken these contracts.
#![forbid(unsafe_code)]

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
            timeout_ms: 30_000,
            preview_bytes: 16_384,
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
        const MAX_TIMEOUT_MS: u64 = 300_000;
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

/// Environment names a command executor may inherit. The policy is shared with
/// the runtime freeze path so startup validation and execution cannot drift.
pub(crate) fn safe_inherited_environment_name(name: &str) -> bool {
    name.eq_ignore_ascii_case("PATH") || safe_environment_name(name)
}

pub(crate) fn safe_environment_name(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    !name.is_empty()
        && name.len() <= 128
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        && !name.as_bytes()[0].is_ascii_digit()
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

    fn with_command_preflight(mut self, ordinal: usize, hint: &'static str) -> Self {
        self.command_preflight = Some((ordinal, hint));
        self
    }

    pub(crate) fn rejection_result(&self) -> Value {
        let mut result = json!({"code":self.code,"format_error":self.format_error});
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
pub type StartFn = Box<dyn FnOnce() -> Result<(), ToolError> + Send + 'static>;

pub(crate) type CheckRemoteSsh = std::sync::Arc<dyn Fn() -> Result<(), ToolError> + Send + Sync>;

pub(crate) struct SshReadOnlyExecution {
    pub(crate) cancel: CancellationToken,
    pub(crate) start: StartFn,
    pub(crate) check: CheckRemoteSsh,
    pub(crate) run_not_after: std::time::Instant,
    pub(crate) workspace: std::sync::Arc<crate::workspace_gate::WorkspaceLease>,
}

pub(crate) type CheckRootDocument = std::sync::Arc<dyn Fn() -> Result<(), ToolError> + Send + Sync>;

pub(crate) struct RootDocumentSourceGate<'a> {
    pub(crate) cancel: &'a CancellationToken,
    pub(crate) check: &'a CheckRootDocument,
    pub(crate) not_after: std::time::Instant,
}

pub(crate) struct RootDocumentExecution {
    pub(crate) cancel: CancellationToken,
    pub(crate) start: StartFn,
    pub(crate) check: CheckRootDocument,
    pub(crate) run_not_after: std::time::Instant,
    pub(crate) workspace: std::sync::Arc<crate::workspace_gate::WorkspaceLease>,
}

pub(crate) type CheckRootImage = std::sync::Arc<dyn Fn() -> Result<(), ToolError> + Send + Sync>;

pub(crate) struct RootImageSourceGate<'a> {
    pub(crate) cancel: &'a CancellationToken,
    pub(crate) check: &'a CheckRootImage,
    pub(crate) not_after: std::time::Instant,
}

pub(crate) struct RootImageExecution {
    pub(crate) cancel: CancellationToken,
    pub(crate) start: StartFn,
    pub(crate) check: CheckRootImage,
    pub(crate) run_not_after: std::time::Instant,
    pub(crate) workspace: std::sync::Arc<crate::workspace_gate::WorkspaceLease>,
}

pub(crate) struct RootDocumentInspection {
    pub(crate) outcome: ToolOutcome,
    pub(crate) publish_not_after: std::time::Instant,
}

pub(crate) type ReadBoundDocument = Box<
    dyn FnOnce(
            &CancellationToken,
            std::time::Instant,
        ) -> Result<(Vec<u8>, crate::workspace_gate::WorkspaceLease), ToolError>
        + Send
        + Sync
        + 'static,
>;

/// Compare with the same property that is inserted into the main registry.
pub(crate) fn document_inspect_has_attachment_source(tools: &[Value]) -> bool {
    tools.iter().any(|tool| {
        let function = tool.get("function").unwrap_or(tool);
        matches!(
            function["name"].as_str(),
            Some("document.inspect" | "document_inspect")
        ) && function.pointer("/parameters/properties/document_id/type") == Some(&json!("string"))
    })
}

pub(crate) fn enable_document_inspect_attachment(registry: &mut [Value]) {
    for tool in registry {
        if tool["function"]["name"] != "document.inspect" {
            continue;
        }
        let schema = &mut tool["function"]["parameters"];
        schema["properties"]["document_id"] = json!({"type":"string","description":"ID of a consumed document attached to this main session."});
        if let Some(required) = schema["required"].as_array_mut() {
            required.retain(|field| field != "path");
        }
        schema["oneOf"] = json!([{"required":["path"]},{"required":["document_id"]}]);
    }
}

/// Noninteractive background stdout/stderr chunks. `true` selects stdout.
/// Returning an error requests normal supervised termination and reaping.
pub type OutputFn = Box<dyn FnMut(bool, &[u8]) -> Result<(), ToolError> + Send + 'static>;

fn hash(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}
fn err(code: &'static str) -> ToolError {
    ToolError::new(code, false)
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

const NAMES: [&str; 14] = [
    SYSTEM_TIME_TOOL,
    "file.read",
    "file.write",
    "file.list",
    "file.glob",
    "file.search",
    "file.edit",
    "command.execute",
    "job.start",
    "job.read",
    "document.capabilities",
    "document.inspect",
    "document.write",
    "help",
];
const MAX_LIST_ENTRIES: usize = 256;
const MAX_LIST_SCAN: usize = 10_000;
const MAX_GLOB_MATCHES: usize = 10_000;
const MAX_GLOB_ENTRIES: usize = 256;
const MAX_SEARCH_MATCHES: usize = 10_000;
const MAX_SEARCH_ENTRIES: usize = 10_000;
const MAX_SEARCH_FILES: usize = 2_000;
const MAX_SEARCH_BYTES: usize = 64 * 1024 * 1024;
const MAX_SEARCH_DEPTH: usize = 64;
const MAX_SEARCH_OFFSET: usize = 10_000;
const MAX_SEARCH_QUERY_BYTES: usize = 1_024;
const MAX_SEARCH_PATTERN_BYTES: usize = 1_024;
const MAX_SEARCH_LINE_BYTES: usize = 1_024;
const MAX_SEARCH_CONTEXT: usize = 3;
const SEARCH_LIMIT: usize = 100;
const SEARCH_DEFAULT_LIMIT: usize = 20;
const GLOB_DEFAULT_LIMIT: usize = 100;
const SEARCH_DEFAULT_CONTEXT: usize = 2;
const MAX_EDITS: usize = 64;
const MAX_ENV: usize = 64;
const MAX_ENV_BYTES: usize = 32_768;
const MAX_PATH: usize = 4096;
const MAX_SCRIPTS: usize = 16;
const MAX_ARGS: usize = 128;
const MAX_ARG: usize = 16_384;
const MAX_ARG_BYTES: usize = 131_072;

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
struct ReadArgs {
    path: String,
    #[serde(default, deserialize_with = "present")]
    offset: Option<usize>,
    #[serde(default, deserialize_with = "present")]
    limit: Option<usize>,
    #[serde(default, deserialize_with = "present")]
    start_line: Option<usize>,
    #[serde(default, deserialize_with = "present")]
    end_line: Option<usize>,
    #[serde(default)]
    metadata_only: bool,
}

impl ReadArgs {
    fn line_mode(&self) -> bool {
        self.start_line.is_some() || self.end_line.is_some()
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WriteArgs {
    path: String,
    content: String,
    #[serde(default, deserialize_with = "present")]
    expected_sha256: Option<String>,
    #[serde(default)]
    create_new: bool,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ScriptArgs {
    executor: String,
    args: Vec<String>,
    #[serde(default, deserialize_with = "present")]
    cwd: Option<String>,
    #[serde(default, deserialize_with = "present")]
    timeout_ms: Option<u64>,
    #[serde(default, deserialize_with = "present")]
    env: Option<BTreeMap<String, String>>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListArgs {
    #[serde(default, deserialize_with = "present")]
    path: Option<String>,
    #[serde(default, deserialize_with = "present")]
    offset: Option<usize>,
    #[serde(default, deserialize_with = "present")]
    limit: Option<usize>,
}
#[derive(Clone, Copy, Deserialize, Serialize, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum GlobKind {
    File,
    Directory,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GlobArgs {
    pattern: String,
    #[serde(default, deserialize_with = "present")]
    path: Option<String>,
    #[serde(default, deserialize_with = "present")]
    kind: Option<GlobKind>,
    #[serde(default, deserialize_with = "present")]
    offset: Option<usize>,
    #[serde(default, deserialize_with = "present")]
    limit: Option<usize>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SearchArgs {
    query: String,
    #[serde(default, deserialize_with = "present")]
    path: Option<String>,
    #[serde(default, deserialize_with = "present")]
    glob: Option<String>,
    #[serde(default, deserialize_with = "present")]
    context_lines: Option<usize>,
    #[serde(default, deserialize_with = "present")]
    offset: Option<usize>,
    #[serde(default, deserialize_with = "present")]
    limit: Option<usize>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EditArgs {
    path: String,
    expected_sha256: String,
    edits: Vec<Edit>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Edit {
    old: String,
    new: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CommandArgs {
    scripts: Vec<ScriptArgs>,
    // Existing callers and frozen records may not have a presentation label.
    #[serde(default, deserialize_with = "present")]
    description: Option<String>,
    #[serde(default, deserialize_with = "present")]
    timeout_ms: Option<u64>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HelpArgs {
    #[serde(default, deserialize_with = "present")]
    names: Option<Vec<String>>,
}
fn decode<T: serde::de::DeserializeOwned>(v: &Value) -> Result<T, ToolError> {
    serde_json::from_value(v.clone()).map_err(|_| format_err("invalid_arguments"))
}
fn definitions_for(s: &ToolSettings) -> Vec<Value> {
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
    let document_operations = concat!(
        "Use op and the listed fields. At most 256 KiB encoded. Indices are 1-based. ",
        "DOCX: append_paragraph(text, optional style: Normal/Title/Heading 1/Heading 2/Heading 3), append_table(rows: string[][]), ",
        "replace_paragraph(index, text), set_table_cell(index, row, column, text). Index selects a main-body block. ",
        "XLSX: add_sheet(name), rename_sheet(sheet, name), set_cell(sheet, row, column, value: string/number/boolean/null), set_formula(sheet, row, column, formula). ",
        "PPTX: add_slide(title, text), replace_text(slide, shape, text). Shape is the actual shape ID. ",
        "PDF: select_pages(pages) keeps listed order; rotate_pages(pages,degrees:90/180/270). Apply in order; pages are unique current indices, 1..10000."
    );
    let mut definitions = vec![
        json!({"type":"function","function":{"name":SYSTEM_TIME_TOOL,
            "description":"Read the current system time on the harness host, in RFC3339 UTC and host-local time with its UTC offset. Takes no arguments.",
            "parameters":{"type":"object","additionalProperties":false,"properties":{}}}}),
        json!({"type":"function","function":{"name":"document.capabilities",
            "description":"Report document formats, dependencies and limits (Allow).",
            "parameters":{"type":"object","additionalProperties":false,"properties":{}}}}),
        json!({"type":"function","function":{"name":"document.inspect",
            "description":"Inspect text and structure (Allow) and save original bytes. No macros, external links, OCR or rendering. Reuse sha256 for pagination. See document.capabilities.",
            "parameters":{"type":"object","additionalProperties":false,"required":["path","format"],"properties":{
                "path":path,"format":{"type":"string","enum":["docx","xlsx","pptx","pdf"]},
                "start":{"type":"integer","minimum":1,"maximum":1048576,"default":1,"description":"1-based block/row/slide/page. Non-XLSX max 10000."},
                "limit":{"type":"integer","minimum":1,"maximum":64,"default":10,"description":"PDF max 10."},
                "sheet":{"type":"integer","minimum":1,"maximum":100,"default":1,"description":"XLSX sheet index."},
                "column_start":{"type":"integer","minimum":1,"maximum":16384,"default":1,"description":"XLSX only."},
                "column_limit":{"type":"integer","minimum":1,"maximum":64,"default":16,"description":"XLSX only."},
                "expected_sha256":{"type":"string","pattern":"^[0-9a-f]{64}$"}}}}}),
        json!({"type":"function","function":{"name":"document.write",
        "description":"Create an Office file or edit a copy (Ask). Output path must be new. Editing requires source and its inspect SHA-256. PDF is edit-only.",
        "parameters":{"type":"object","additionalProperties":false,"required":["path","format","operations"],"properties":{
            "path":path,"format":{"type":"string","enum":["docx","xlsx","pptx","pdf"]},
            "source":path,"expected_sha256":{"type":"string","pattern":"^[0-9a-f]{64}$"},
            "operations":{"type":"array","minItems":1,"maxItems":128,
                "description":document_operations,
                "items":{"type":"object","required":["op"],"properties":{"op":{"type":"string","enum":[
                    "append_paragraph","append_table","replace_paragraph","set_table_cell",
                    "add_sheet","rename_sheet","set_cell","set_formula","add_slide","replace_text",
                    "select_pages","rotate_pages"
                ]}}}
            }}}}}),
        json!({"type":"function","function":{"name":"file.read",
            "description":"Read UTF-8 text in the workspace (Allow). Prefer this to cat, nl, sed or wc. Select bytes or 1-based inclusive lines. Long selections return an asset reference.",
            "parameters":{"type":"object","additionalProperties":false,"required":["path"],"properties":{
                "path":path,"offset":{"type":"integer","minimum":0,"maximum":s.max_file_bytes,"description":"Byte offset at a UTF-8 boundary; default 0. Do not combine with line ranges."},
                "limit":{"type":"integer","minimum":1,"maximum":s.max_file_bytes,"description":"Byte limit; defaults to the file size limit. Do not combine with line ranges."},
                "start_line":{"type":"integer","minimum":1,"maximum":s.max_file_bytes,"description":"First line, default 1."},
                "end_line":{"type":"integer","minimum":1,"maximum":s.max_file_bytes,"description":"Last line, default EOF."},
                "metadata_only":{"type":"boolean","description":"Return only size, line count, encoding and SHA-256. Do not combine with a range."}}}}}),
        json!({"type":"function","function":{"name":"file.write",
            "description":"Write UTF-8 text (Ask). Use the current SHA-256 to update. create_new refuses clobber. Conditional updates coordinate harness writers.",
            "parameters":{"type":"object","additionalProperties":false,"required":["path","content"],"properties":{
                "path":path,"content":{"type":"string","maxLength":s.max_file_bytes},
                "expected_sha256":{"type":"string","pattern":"^[0-9a-f]{64}$"},
                "create_new":{"type":"boolean","default":false}},
                "oneOf":[{"required":["create_new"],"properties":{"create_new":{"const":true}},"not":{"required":["expected_sha256"]}},
                    {"required":["expected_sha256"],"properties":{"create_new":{"const":false}}}]}}}),
        json!({"type":"function","function":{"name":"file.list",
            "description":"List one directory by name (Allow). Scan max 10000. Skips hidden, sensitive, protected, symlink and special entries. Pages are live.",
            "parameters":{"type":"object","additionalProperties":false,"properties":{
                "path":directory_path,"offset":{"type":"integer","minimum":0,"maximum":MAX_LIST_SCAN,"default":0},
                "limit":{"type":"integer","minimum":1,"maximum":MAX_LIST_ENTRIES,"default":100}}}}}),
        json!({"type":"function","function":{"name":"file.glob",
            "description":"Glob relative paths (Allow), case-sensitive. Skips hidden, sensitive, protected, linked and special entries. Check truncated before paging.",
            "parameters":{"type":"object","additionalProperties":false,"required":["pattern"],"properties":{
                "pattern":{"type":"string","minLength":1,"maxLength":MAX_SEARCH_PATTERN_BYTES,"description":"Slash-separated: * within a component, ? one scalar, ** whole components."},
                "path":directory_path,
                "kind":{"type":"string","enum":["file","directory"],"default":"file"},
                "offset":{"type":"integer","minimum":0,"maximum":MAX_SEARCH_OFFSET,"default":0},
                "limit":{"type":"integer","minimum":1,"maximum":MAX_GLOB_ENTRIES,"default":GLOB_DEFAULT_LIMIT}}}}}),
        json!({"type":"function","function":{"name":"file.search",
            "description":"Search literal UTF-8 (Allow), case-sensitive. Returns paths, 1-based lines, byte ranges and untrusted context. Uses file.glob exclusions and skips binary or oversized files. Check truncated before paging.",
            "parameters":{"type":"object","additionalProperties":false,"required":["query"],"properties":{
                "query":{"type":"string","minLength":1,"maxLength":MAX_SEARCH_QUERY_BYTES,"description":"No CR, LF or NUL."},
                "path":directory_path,
                "glob":{"type":"string","minLength":1,"maxLength":MAX_SEARCH_PATTERN_BYTES,"description":"File filter relative to path. See file.glob syntax."},
                "context_lines":{"type":"integer","minimum":0,"maximum":MAX_SEARCH_CONTEXT,"default":SEARCH_DEFAULT_CONTEXT},
                "offset":{"type":"integer","minimum":0,"maximum":MAX_SEARCH_OFFSET,"default":0},
                "limit":{"type":"integer","minimum":1,"maximum":SEARCH_LIMIT,"default":SEARCH_DEFAULT_LIMIT}}}}}),
        json!({"type":"function","function":{"name":"file.edit",
            "description":"Edit UTF-8 text (Ask) using the current SHA-256. Each old must match once in the intermediate text. Publish once under file.write policy.",
            "parameters":{"type":"object","additionalProperties":false,"required":["path","expected_sha256","edits"],"properties":{
                "path":path,"expected_sha256":{"type":"string","pattern":"^[0-9a-f]{64}$"},
                "edits":{"type":"array","minItems":1,"maxItems":MAX_EDITS,"items":{"type":"object","additionalProperties":false,"required":["old","new"],"properties":{
                    "old":{"type":"string","minLength":1,"maxLength":s.max_file_bytes},
                    "new":{"type":"string","maxLength":s.max_file_bytes}}},"description":"Combined old/new bytes and each result obey max_file_bytes."}}}}}),
        json!({"type":"function","function":{"name":"command.execute",
            "description":"Run registered executors sequentially. Mode and frozen isolation determine approval. For registered system Bash with exactly -c SCRIPT or -lc SCRIPT in the main local Linux workspace, read-only uses a filtered project view. Workspace-write provides a writable project mount for ordinary work such as generation, builds and cleanup; if the root fails isolation checks, a clean explicit child cwd may be mounted alone. Keep service data and credentials outside the project; if no writable scope can be verified this Bash fails without host fallback. The selected root or cwd is mounted at /workspace, with private /tmp and no network. Set cwd to a workspace-relative directory and use paths relative to that cwd; do not cd to a host absolute path. Native file tools take workspace-relative paths, not /workspace paths. Unknown shell shapes are not auto-approved by workspace rules. Prefer file.read/list/glob/search for inspection. If a main-workspace command is still running after the 10-second foreground wait and job capacity permits, it returns job_accepted with a stable job ID: use job.read, do not rerun. Handoff is not success and does not extend the deadline. On quota rejection it stays in the foreground. A timeout after start does not rule out side effects. Stops on first failure.",
            "parameters":{"type":"object","additionalProperties":false,"required":["description","scripts"],"properties":{
                "description":{"type":"string","minLength":1,"maxLength":80,"description":"Short user-facing title describing the purpose in the user's language, e.g. Find AAAA in source files. Do not copy the command or include secrets."},
                "scripts":{"type":"array","minItems":1,"maxItems":MAX_SCRIPTS,"items":{"type":"object","additionalProperties":false,"required":["executor","args"],"properties":{
                    "executor":{"type":"string","enum":executors},
                    "args":{"type":"array","maxItems":MAX_ARGS,"items":{"type":"string","maxLength":MAX_ARG},"description":"Literal argv without NUL. Batch max 131072 bytes."},
                    "cwd":directory_path,
                    "timeout_ms":{"type":"integer","minimum":1,"maximum":s.timeout_ms,"description":"Defaults to batch timeout. Earliest deadline wins."},
                    "env":{"type":"object","default":{},"maxProperties":MAX_ENV,
                        "propertyNames":{"type":"string","maxLength":128,"pattern":"^[A-Za-z_][A-Za-z0-9_]*$"},"additionalProperties":{"type":"string","maxLength":MAX_ARG},"description":"Allowlisted keys only, no host inheritance. Max 32768 bytes."}}}},
                "timeout_ms":{"type":"integer","minimum":1,"maximum":s.timeout_ms,"default":s.timeout_ms}}}}}),
        json!({"type":"function","function":{"name":"help","description":"List visible tools. Paths are workspace-relative or absolute within it. String limits count UTF-8 bytes.",
            "parameters":{"type":"object","additionalProperties":false,"properties":{
                "names":{"type":"array","maxItems":NAMES.len(),"items":{"type":"string","enum":NAMES}}}}}}),
    ];
    let mut background = definitions
        .iter()
        .find(|definition| definition["function"]["name"] == "command.execute")
        .cloned()
        .expect("command definition");
    background["function"]["name"] = json!("job.start");
    background["function"]["description"] = json!(
        "Start a background job using command.execute policy and execution timeout, including its Bash /workspace cwd rules. Returns a job ID for job.read; acceptance is not command completion. On completion or failure Core persists a notification and requests a wake at a safe boundary; a terminal result already read is deduplicated. Track that ID instead of starting the same work again. No PTY or stdin."
    );
    let help = definitions.pop().expect("help definition");
    debug_assert_eq!(help["function"]["name"], "help");
    definitions.push(background);
    definitions.push(json!({"type":"function","function":{"name":"job.read",
        "description":"Read this session job state and incremental logs. Waiting or cancelling this read does not cancel the job. Process inspection is read-only and scoped to leaders owned by this Core; it cannot prove whole-group exit. Cancelling a terminal job does not terminate unverifiable survivors.",
        "parameters":{"type":"object","additionalProperties":false,"required":["job_id"],"properties":{
            "job_id":{"type":"string","format":"uuid"},
            "inspect_process":{"type":"boolean","default":false,"description":"Observe same-Core owned process leaders now; unavailable or released references are unverifiable."},
            "after_seq":{"type":"integer","minimum":0,"default":0},
            "limit":{"type":"integer","minimum":1,"maximum":32,"default":8},
            "timeout_ms":{"type":"integer","minimum":0,"maximum":30000,"default":0}
        }}}}));
    definitions.push(help);
    definitions
}

#[cfg(all(target_os = "linux", not(target_env = "uclibc")))]
mod backend;
mod process_observation;
pub(crate) use process_observation::ProcessTracker;
#[cfg(all(target_os = "linux", not(target_env = "uclibc")))]
pub(crate) mod discovery;
#[cfg(all(target_os = "linux", not(target_env = "uclibc")))]
pub(crate) const EXECUTOR_DISCOVERY_SUPPORTED: bool = true;
#[cfg(not(all(target_os = "linux", not(target_env = "uclibc"))))]
pub(crate) const EXECUTOR_DISCOVERY_SUPPORTED: bool = false;

#[cfg(all(target_os = "linux", not(target_env = "uclibc")))]
pub(crate) use backend::CredentialProtection;
#[cfg(all(target_os = "linux", not(target_env = "uclibc")))]
pub(crate) use backend::secret_component;
#[cfg(all(target_os = "linux", not(target_env = "uclibc")))]
pub use backend::{PreparedTool, ToolHost};
#[cfg(not(all(target_os = "linux", not(target_env = "uclibc"))))]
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

#[cfg(not(all(target_os = "linux", not(target_env = "uclibc"))))]
mod unsupported {
    use super::*;
    pub struct ToolHost;
    pub struct PreparedTool {
        pub call_id: Uuid,
        pub name: String,
        pub arguments: Value,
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
        pub(crate) fn allows_full_access_host_command(&self) -> bool {
            false
        }

        pub(crate) fn workspace_command_rule_reason(&self) -> Option<&'static str> {
            None
        }
    }
    impl ToolHost {
        pub(crate) fn approval_command_execution_boundaries(
            &self,
            _: &PreparedTool,
        ) -> Option<Vec<&'static str>> {
            None
        }
        pub(crate) fn ssh_definitions(&self, _: bool, _: bool) -> Vec<Value> {
            Vec::new()
        }
        pub(crate) fn prepare_ssh_readonly(
            &self,
            _: Uuid,
            _: &str,
            _: Value,
            _: crate::remote_ssh::RemoteSshSource,
            _: std::sync::Arc<crate::remote_ssh::ResolvedConnection>,
        ) -> Result<PreparedTool, ToolError> {
            Err(err("unsupported_platform"))
        }
        pub(crate) async fn execute_ssh_readonly(
            &self,
            _: PreparedTool,
            _: SshReadOnlyExecution,
        ) -> ToolOutcome {
            failure(err("unsupported_platform"), "none")
        }
        pub(crate) fn prepare_ssh_exec(
            &self,
            _: Uuid,
            _: &str,
            _: Value,
            _: crate::remote_ssh::RemoteSshSource,
            _: std::sync::Arc<crate::remote_ssh::ResolvedConnection>,
        ) -> Result<PreparedTool, ToolError> {
            Err(err("unsupported_platform"))
        }
        pub(crate) async fn execute_ssh_exec(
            &self,
            _: PreparedTool,
            _: SshReadOnlyExecution,
        ) -> ToolOutcome {
            failure(err("unsupported_platform"), "none")
        }
        pub(crate) fn prepare_ssh_write(
            &self,
            _: Uuid,
            _: &str,
            _: Value,
            _: crate::remote_ssh::RemoteSshSource,
            _: std::sync::Arc<crate::remote_ssh::ResolvedConnection>,
        ) -> Result<PreparedTool, ToolError> {
            Err(err("unsupported_platform"))
        }
        pub(crate) async fn execute_ssh_write(
            &self,
            _: PreparedTool,
            _: SshReadOnlyExecution,
        ) -> ToolOutcome {
            failure(err("unsupported_platform"), "none")
        }
        pub fn new(_: &Path, _: ToolSettings) -> Result<Self, ToolError> {
            Err(err("unsupported_platform"))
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
        pub(crate) fn attached_root(
            &self,
            _: &Path,
            _: crate::workspace_roots::RootScope,
        ) -> Result<Self, ToolError> {
            Err(err("unsupported_platform"))
        }
        pub(crate) fn attached_root_with_document_read(
            &self,
            _: &Path,
            _: crate::workspace_roots::RootScope,
        ) -> Result<Self, ToolError> {
            Err(err("unsupported_platform"))
        }
        pub(crate) fn attached_root_with_image_read(
            &self,
            _: &Path,
            _: crate::workspace_roots::RootScope,
            _: bool,
        ) -> Result<Self, ToolError> {
            Err(err("unsupported_platform"))
        }
        pub(crate) fn prepare_root_image_read(
            &self,
            _: Uuid,
            _: Uuid,
            _: Value,
            _: RootImageSourceGate<'_>,
        ) -> Result<PreparedTool, ToolError> {
            Err(err("unsupported_platform"))
        }
        pub(crate) async fn execute_root_image_read(
            &self,
            _: PreparedTool,
            _: RootImageExecution,
        ) -> Result<Vec<u8>, ToolError> {
            Err(err("unsupported_platform"))
        }
        pub(crate) fn prepare_root_document_inspect(
            &self,
            _: Uuid,
            _: Uuid,
            _: Value,
            _: RootDocumentSourceGate<'_>,
        ) -> Result<PreparedTool, ToolError> {
            Err(err("unsupported_platform"))
        }
        pub(crate) async fn execute_root_document_inspect(
            &self,
            _: PreparedTool,
            _: RootDocumentExecution,
        ) -> Result<RootDocumentInspection, ToolError> {
            Err(err("unsupported_platform"))
        }
        pub(crate) fn root_definitions(&self, _: crate::workspace_roots::RootScope) -> Vec<Value> {
            Vec::new()
        }
        pub(crate) fn root_instructions(
            &self,
            _: &std::collections::BTreeSet<std::path::PathBuf>,
        ) -> Result<crate::instructions::InstructionLoad, ToolError> {
            Err(ToolError::new("unsupported_platform", false))
        }
        pub fn workspace_root(&self) -> &Path {
            Path::new("")
        }
        pub(crate) fn read_image_source(
            &self,
            _: &crate::images::ImageSource,
        ) -> Result<Vec<u8>, ToolError> {
            Err(ToolError::new("unsupported_platform", false))
        }
        pub(crate) fn document_upload_limit(&self) -> Option<usize> {
            None
        }
        pub(crate) async fn validate_uploaded_document(
            &self,
            _: crate::document_uploads::DocumentFormat,
            _: &[u8],
            _: &str,
            _: &CancellationToken,
            _: std::time::Instant,
        ) -> Result<(), ToolError> {
            Err(err("unsupported_platform"))
        }
        pub(crate) fn document_inspect_id(&self, _: &Value) -> Result<Option<Uuid>, ToolError> {
            Err(err("unsupported_platform"))
        }
        pub(crate) fn prepare_bound_document_inspect(
            &self,
            _: Uuid,
            _: Value,
            _: crate::document_uploads::BoundDocument,
            _: ReadBoundDocument,
        ) -> Result<PreparedTool, ToolError> {
            Err(err("unsupported_platform"))
        }
        pub fn context_info(&self) -> Value {
            json!({"workspace_root":null,"display":null,"os":std::env::consts::OS,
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
        pub(crate) async fn execute_bound_root_read(
            &self,
            _: PreparedTool,
            _: CancellationToken,
            _: StartFn,
            _: std::time::Instant,
            _: std::sync::Arc<std::sync::atomic::AtomicBool>,
            _: StartFn,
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
#[cfg(not(all(target_os = "linux", not(target_env = "uclibc"))))]
pub use unsupported::{PreparedTool, ToolHost};

#[cfg(all(test, target_os = "linux", not(target_env = "uclibc")))]
#[path = "../tests/unit/tools/tests.rs"]
mod tests;
