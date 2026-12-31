#![forbid(unsafe_code)]
//! Remote workspace model tool definitions, preparation, and execution via `pa-helper` RPCs.
//!
//! Preserves Core's generic model tool surface (`system.time`, `file.*`,
//! `command.execute`, `job.start`, `job.read`, `help`) with zero legacy
//! `ssh_*` / `root_*` tools (ADR-094).

use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use pa_plugin_protocol::{
    RpcError,
    workspace::{
        FsGlobPage, FsGlobParams, FsGlobResult, FsListParams, FsListResult, FsSearchPage,
        FsSearchParams, FsSearchResult, FsTextParams, FsTextResult, FsTextSelection, FsTextSlice,
        FsWriteEncoding, FsWriteParams, FsWriteResult, HandshakeResult, JobCancelParams,
        JobReadParams, JobReadResult, JobStartParams, JobStartResult, MAX_JOB_TIMEOUT_MS,
        MAX_TEXT_FILE_BYTES as MAX_REMOTE_READ_BYTES, MAX_TEXT_SLICE_BYTES, METHOD_FS_GLOB,
        METHOD_FS_LIST, METHOD_FS_READ_TEXT, METHOD_FS_SEARCH, METHOD_FS_WRITE, METHOD_JOB_CANCEL,
        METHOD_JOB_READ, METHOD_JOB_START, METHOD_PROC_CANCEL, METHOD_PROC_EXEC, ProcCancelParams,
        ProcExecParams, ProcExecResult, RemoteEffect,
    },
};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::{
    permission::PermissionMode,
    tools::{
        GlobKind, OutputFn, Risk, SYSTEM_TIME_TOOL, SearchOutput, StartFn, ToolError, ToolOutcome,
        not_started_rows, scripts_output_complete,
    },
    workspace_backend::{PluginWorkspaceBackend, WorkspaceLocation},
};

const MAX_PATH: usize = 4096;
const MAX_REMOTE_EDIT_BYTES: usize = crate::workspace_backend::MAX_REMOTE_EDIT_BYTES as usize;
const SEARCH_REGEX_SIZE_LIMIT: usize = 4 * 1024 * 1024;
const SEARCH_REGEX_DFA_SIZE_LIMIT: usize = 2 * 1024 * 1024;
const MAX_LIST_SCAN: usize = 10_000;
const MAX_LIST_ENTRIES: usize = 256;
const MAX_GLOB_ENTRIES: usize = 256;
const MAX_SEARCH_OFFSET: usize = 10_000;
const MAX_SEARCH_QUERY_BYTES: usize = 1_024;
const MAX_SEARCH_PATTERN_BYTES: usize = 1_024;
const MAX_SEARCH_CONTEXT: usize = 3;
const MAX_SEARCH_EXCLUDES: usize = 8;
const SEARCH_LIMIT: usize = 100;
const SEARCH_DEFAULT_LIMIT: usize = 20;
const GLOB_DEFAULT_LIMIT: usize = 100;
const MAX_EDITS: usize = 64;
const MAX_SCRIPTS: usize = 16;
const MAX_ARGS: usize = 128;
const MAX_ARG: usize = 16_384;
const MAX_ARG_BYTES: usize = 131_072;
const MAX_ENV: usize = 64;
const MAX_ENV_BYTES: usize = 32_768;
const MAX_TIMEOUT_MS: u64 = 300_000;
const DEFAULT_TIMEOUT_MS: u64 = 30_000;
const MAX_JOB_READ_WAIT_MS: u64 = 30_000;
const REMOTE_FS_RPC_TIMEOUT: Duration = Duration::from_secs(30);
const REMOTE_CANCEL_RPC_TIMEOUT: Duration = Duration::from_secs(2);

fn format_err(code: &'static str) -> ToolError {
    ToolError::new(code, true)
}

fn plain_err(code: &'static str) -> ToolError {
    ToolError::new(code, false)
}

fn present<'de, D, T>(d: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(d).map(Some)
}

fn decode<T: serde::de::DeserializeOwned>(v: &Value) -> Result<T, ToolError> {
    serde_json::from_value(v.clone()).map_err(|_| format_err("invalid_arguments"))
}

fn valid_sha256(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn valid_remote_rel_path(path: &str) -> bool {
    !path.is_empty()
        && path.len() <= MAX_PATH
        && !path.starts_with('/')
        && !path.contains('\0')
        && !path.contains('\\')
        && !path.chars().any(char::is_control)
        && path.split('/').all(|seg| seg != "..")
}

fn valid_remote_executor(program: &str) -> bool {
    !program.is_empty()
        && program.len() <= 256
        && !program.chars().any(|c| c.is_control() || c.is_whitespace())
}

fn valid_remote_env_name(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == '_') {
        return false;
    }
    if !chars.all(|c| c.is_ascii_alphanumeric() || c == '_') || name.len() > 128 {
        return false;
    }
    let upper = name.to_ascii_uppercase();
    ![
        "LD_",
        "DYLD_",
        "BASH_ENV",
        "BASH_FUNC_",
        "GIT_",
        "SSH_",
        "PYTHON",
        "NODE_OPTIONS",
        "PERL",
        "RUBY",
        "JAVA_TOOL_OPTIONS",
        "_JAVA_OPTIONS",
        "OPENSSL",
        "CURL_",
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
    .any(|prefix| upper.contains(prefix))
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
struct ListArgs {
    #[serde(default, deserialize_with = "present")]
    path: Option<String>,
    #[serde(default, deserialize_with = "present")]
    offset: Option<usize>,
    #[serde(default, deserialize_with = "present")]
    limit: Option<usize>,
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

#[derive(Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum CaseMode {
    Sensitive,
    Insensitive,
}

#[derive(Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum SearchMode {
    Literal,
    Regex,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SearchArgs {
    query: String,
    #[serde(default, deserialize_with = "present")]
    mode: Option<SearchMode>,
    #[serde(default, deserialize_with = "present")]
    path: Option<String>,
    #[serde(default, deserialize_with = "present")]
    glob: Option<String>,
    #[serde(default, deserialize_with = "present")]
    context_lines: Option<usize>,
    #[serde(default, deserialize_with = "present")]
    case_mode: Option<CaseMode>,
    #[serde(default, deserialize_with = "present")]
    exclude_globs: Option<Vec<String>>,
    #[serde(default, deserialize_with = "present")]
    output: Option<SearchOutput>,
    #[serde(default, deserialize_with = "present")]
    offset: Option<usize>,
    #[serde(default, deserialize_with = "present")]
    limit: Option<usize>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EditItem {
    old: String,
    new: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EditArgs {
    path: String,
    expected_sha256: String,
    edits: Vec<EditItem>,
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
struct CommandArgs {
    scripts: Vec<ScriptArgs>,
    #[serde(default, deserialize_with = "present")]
    description: Option<String>,
    #[serde(default, deserialize_with = "present")]
    timeout_ms: Option<u64>,
    #[serde(default, deserialize_with = "present")]
    escalate: Option<crate::tools::CommandEscalation>,
    #[serde(default, deserialize_with = "present")]
    justification: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct JobReadToolArgs {
    job_id: Uuid,
    #[serde(default, rename = "after_seq", deserialize_with = "present")]
    _after_seq: Option<u64>,
    #[serde(default, deserialize_with = "present")]
    limit: Option<usize>,
    #[serde(default, deserialize_with = "present")]
    timeout_ms: Option<u64>,
    #[serde(default, rename = "inspect_process")]
    _inspect_process: bool,
}

#[derive(Clone)]
struct PreparedScript {
    program: String,
    args: Vec<String>,
    cwd: Option<String>,
    env: BTreeMap<String, String>,
    timeout_ms: u64,
}

impl PreparedScript {
    fn job_request(self, read_only: bool, allow_network: bool) -> JobStartParams {
        JobStartParams {
            program: self.program,
            args: self.args,
            cwd: self.cwd,
            env: self.env,
            timeout_ms: Some(self.timeout_ms),
            read_only,
            allow_network,
        }
    }
}

#[derive(Clone)]
enum RemoteAction {
    SystemTime,
    FileList {
        path: Option<String>,
        offset: usize,
        limit: usize,
    },
    FileRead {
        path: String,
        offset: Option<usize>,
        limit: Option<usize>,
        start_line: Option<usize>,
        end_line: Option<usize>,
        metadata_only: bool,
    },
    FileWrite {
        path: String,
        content: String,
        expected_sha256: Option<String>,
        create_new: bool,
    },
    FileEdit {
        path: String,
        expected_sha256: String,
        edits: Vec<(String, String)>,
    },
    FileGlob {
        pattern: String,
        path: Option<String>,
        kind: GlobKind,
        offset: usize,
        limit: usize,
    },
    FileSearch {
        query: String,
        regex: bool,
        case_sensitive: bool,
        path: Option<String>,
        glob: Option<String>,
        exclude_globs: Vec<String>,
        context_lines: usize,
        output: SearchOutput,
        offset: usize,
        limit: usize,
    },
    CommandExecute {
        scripts: Vec<PreparedScript>,
        batch_timeout_ms: u64,
        read_only: bool,
        allow_network: bool,
    },
    JobStart {
        script: PreparedScript,
        read_only: bool,
        allow_network: bool,
    },
    JobRead,
}

/// Prepared plan for a remote model tool call executed through `PluginWorkspaceBackend`.
#[derive(Clone)]
pub struct RemoteToolPlan {
    pub call_id: Uuid,
    pub name: String,
    pub arguments: Value,
    pub risk: Risk,
    pub risk_reasons: Vec<String>,
    pub summary: String,
    pub digest: String,
    pub mutating: bool,
    pub confined_remote_workspace: bool,
    pub command_cwds: Vec<String>,
    pub command_execution_boundaries: Vec<String>,
    pub(crate) command_escalation: Option<crate::tools::CommandEscalationPlan>,
    pub command_network_access: Vec<bool>,
    action: RemoteAction,
}

impl std::fmt::Debug for RemoteToolPlan {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RemoteToolPlan")
            .field("call_id", &self.call_id)
            .field("name", &self.name)
            .field("risk", &self.risk)
            .field("mutating", &self.mutating)
            .finish()
    }
}

pub fn remote_tool_definitions(
    handshake: &HandshakeResult,
    job_default_timeout_ms: u64,
) -> Vec<Value> {
    let path = json!({"type":"string","minLength":1,"maxLength":MAX_PATH});
    let mut directory_path = path.clone();
    directory_path["default"] = json!(".");

    let mut defs = vec![json!({
        "type": "function",
        "function": {
            "name": SYSTEM_TIME_TOOL,
            "description": "Read the current system time on the harness host, in RFC3339 UTC and host-local time with its UTC offset. Takes no arguments.",
            "parameters": {"type": "object", "additionalProperties": false, "properties": {}}
        }
    })];

    if handshake.has_capability("fs") {
        defs.push(json!({
            "type": "function",
            "function": {
                "name": "file.read",
                "description": "Read UTF-8 text in the remote workspace (Allow). Paths are relative to remote_root.",
                "parameters": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["path"],
                    "properties": {
                        "path": path,
                        "offset": {"type": "integer", "minimum": 0, "maximum": MAX_REMOTE_READ_BYTES},
                        "limit": {"type": "integer", "minimum": 1, "maximum": MAX_REMOTE_READ_BYTES},
                        "start_line": {"type": "integer", "minimum": 1, "maximum": MAX_REMOTE_READ_BYTES},
                        "end_line": {"type": "integer", "minimum": 1, "maximum": MAX_REMOTE_READ_BYTES},
                        "metadata_only": {"type": "boolean"}
                    }
                }
            }
        }));
        defs.push(json!({
            "type": "function",
            "function": {
                "name": "file.write",
                "description": "Write UTF-8 text in the remote workspace (Ask). Use expected_sha256 to update or create_new to create.",
                "parameters": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["path", "content"],
                    "properties": {
                        "path": path,
                        "content": {"type": "string", "maxLength": MAX_REMOTE_EDIT_BYTES},
                        "expected_sha256": {"type": "string", "pattern": "^[0-9a-f]{64}$"},
                        "create_new": {"type": "boolean", "default": false}
                    }
                }
            }
        }));
        defs.push(json!({
            "type": "function",
            "function": {
                "name": "file.list",
                "description": "List one directory in the remote workspace by name (Allow).",
                "parameters": {
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "path": directory_path,
                        "offset": {"type": "integer", "minimum": 0, "maximum": MAX_LIST_SCAN, "default": 0},
                        "limit": {"type": "integer", "minimum": 1, "maximum": MAX_LIST_ENTRIES, "default": 100}
                    }
                }
            }
        }));
        defs.push(json!({
            "type": "function",
            "function": {
                "name": "file.glob",
                "description": "Glob relative paths in the remote workspace (Allow).",
                "parameters": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["pattern"],
                    "properties": {
                        "pattern": {"type": "string", "minLength": 1, "maxLength": MAX_SEARCH_PATTERN_BYTES},
                        "path": directory_path,
                        "kind": {"type": "string", "enum": ["file", "directory"], "default": "file"},
                        "offset": {"type": "integer", "minimum": 0, "maximum": MAX_SEARCH_OFFSET, "default": 0},
                        "limit": {"type": "integer", "minimum": 1, "maximum": MAX_GLOB_ENTRIES, "default": GLOB_DEFAULT_LIMIT}
                    }
                }
            }
        }));
        defs.push(json!({
            "type": "function",
            "function": {
                "name": "file.search",
                "description": "Search text in the remote workspace (Allow). Prefers remote rg with pure-Rust fallback.",
                "parameters": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["query"],
                    "properties": {
                        "query": {"type": "string", "minLength": 1, "maxLength": MAX_SEARCH_QUERY_BYTES},
                        "mode": {"type": "string", "enum": ["literal", "regex"], "default": "literal"},
                        "path": directory_path,
                        "glob": {"type": "string", "minLength": 1, "maxLength": MAX_SEARCH_PATTERN_BYTES},
                        "context_lines": {"type": "integer", "minimum": 0, "maximum": MAX_SEARCH_CONTEXT, "default": 2},
                        "case_mode": {"type": "string", "enum": ["sensitive", "insensitive"], "default": "sensitive"},
                        "exclude_globs": {"type": "array", "maxItems": MAX_SEARCH_EXCLUDES, "items": {"type": "string", "minLength": 1, "maxLength": MAX_SEARCH_PATTERN_BYTES}},
                        "output": {"type": "string", "enum": ["matches", "files", "count"], "default": "matches"},
                        "offset": {"type": "integer", "minimum": 0, "maximum": MAX_SEARCH_OFFSET, "default": 0},
                        "limit": {"type": "integer", "minimum": 1, "maximum": SEARCH_LIMIT, "default": SEARCH_DEFAULT_LIMIT}
                    }
                }
            }
        }));
        defs.push(json!({
            "type": "function",
            "function": {
                "name": "file.edit",
                "description": "Edit UTF-8 text in the remote workspace (Ask) using the current SHA-256. Each old must match once.",
                "parameters": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["path", "expected_sha256", "edits"],
                    "properties": {
                        "path": path,
                        "expected_sha256": {"type": "string", "pattern": "^[0-9a-f]{64}$"},
                        "edits": {
                            "type": "array",
                            "minItems": 1,
                            "maxItems": MAX_EDITS,
                            "items": {
                                "type": "object",
                                "additionalProperties": false,
                                "required": ["old", "new"],
                                "properties": {
                                    "old": {"type": "string", "minLength": 1, "maxLength": MAX_REMOTE_EDIT_BYTES},
                                    "new": {"type": "string", "maxLength": MAX_REMOTE_EDIT_BYTES}
                                }
                            }
                        }
                    }
                }
            }
        }));
    }

    if handshake.has_capability("exec") {
        let script_schema = json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["executor", "args"],
            "properties": {
                "executor": {"type": "string", "minLength": 1, "maxLength": 256},
                "args": {"type": "array", "maxItems": MAX_ARGS, "items": {"type": "string", "maxLength": MAX_ARG}},
                "cwd": directory_path,
                "timeout_ms": {"type": "integer", "minimum": 1, "maximum": MAX_TIMEOUT_MS},
                "env": {
                    "type": "object",
                    "default": {},
                    "maxProperties": MAX_ENV,
                    "propertyNames": {"type": "string", "maxLength": 128, "pattern": "^[A-Za-z_][A-Za-z0-9_]*$"},
                    "additionalProperties": {"type": "string", "maxLength": MAX_ARG}
                }
            }
        });
        let mut command = json!({
            "type": "function",
            "function": {
                "name": "command.execute",
                "description": "Use executor + args for one remote command, or scripts for a batch. Never mix forms. Bubblewrap required: workspace mounted at /workspace, private /tmp and no network. Use a workspace-relative cwd. Network escalation requires one-time approval.",
                "parameters": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["description", "scripts"],
                    "properties": {
                        "description": {"type": "string", "minLength": 1, "maxLength": 80},
                        "scripts": {"type": "array", "minItems": 1, "maxItems": MAX_SCRIPTS, "items": script_schema},
                        "timeout_ms": {"type": "integer", "minimum": 1, "maximum": MAX_TIMEOUT_MS, "default": DEFAULT_TIMEOUT_MS, "description": "Whole batch (default 30s, max 300s). For long builds/tests set top-level timeout_ms (e.g. 180000) or use job_start if available. Inner timeouts cannot extend it. No automatic handoff."},
                        "escalate": {
                            "type": "string",
                            "enum": ["network"],
                            "description": "Optional one-shot network escalation requiring human approval (never remembered). Keeps Bubblewrap workspace filesystem isolation and sensitive directory masks active."
                        },
                        "justification": {
                            "type": "string",
                            "minLength": 1,
                            "maxLength": crate::tools::MAX_ESCALATION_JUSTIFICATION_CHARS,
                            "description": "Required when escalate is set; brief single-line reason shown to the operator for approval."
                        }
                    }
                }
            }
        });
        crate::tools::add_single_command_fields(&mut command);
        defs.push(command);
        let mut job_script_schema = script_schema;
        job_script_schema["properties"]["timeout_ms"]["maximum"] = json!(MAX_JOB_TIMEOUT_MS);
        defs.push(json!({
            "type": "function",
            "function": {
                "name": "job.start",
                "description": "Start one Bubblewrap job. Completion wakes Core; avoid polling job_read. For browser preview outside private loopback bind 127.0.0.1 and request one-time approval via top-level escalate=\"network\" with justification.",
                "parameters": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["description", "scripts"],
                    "properties": {
                        "description": {"type": "string", "minLength": 1, "maxLength": 80},
                        "scripts": {"type": "array", "minItems": 1, "maxItems": 1, "items": job_script_schema},
                        "timeout_ms": {"type": "integer", "minimum": 1, "maximum": MAX_JOB_TIMEOUT_MS, "default": job_default_timeout_ms, "description": "Job execution limit. A per-script limit can only shorten it."},
                        "escalate": {
                            "type": "string",
                            "enum": ["network"],
                            "description": "Optional one-shot network escalation requiring human approval (never remembered). Keeps Bubblewrap workspace filesystem isolation and sensitive directory masks active."
                        },
                        "justification": {
                            "type": "string",
                            "minLength": 1,
                            "maxLength": crate::tools::MAX_ESCALATION_JUSTIFICATION_CHARS,
                            "description": "Required when escalate is set; brief single-line reason shown to the operator for approval."
                        }
                    }
                }
            }
        }));
    }

    // Session job receipts remain available in Core even while SSH is offline.
    defs.push(json!({
        "type": "function",
        "function": {
            "name": "job.read",
            "description": "Read a session job by job.id; resume with after_seq=output.next_seq. SSH process inspection unavailable.",
            "parameters": {
                "type": "object",
                "additionalProperties": false,
                "required": ["job_id"],
                "properties": {
                    "job_id": {"type": "string", "format": "uuid"},
                    "after_seq": {"type": "integer", "minimum": 0, "default": 0},
                    "limit": {"type": "integer", "minimum": 1, "maximum": 32, "default": 8},
                    "timeout_ms": {"type": "integer", "minimum": 0, "maximum": MAX_JOB_READ_WAIT_MS, "default": 0},
                    "inspect_process": {"type": "boolean", "default": false}
                }
            }
        }
    }));

    let mut names: Vec<String> = defs
        .iter()
        .filter_map(|d| d["function"]["name"].as_str().map(str::to_string))
        .collect();
    names.push("help".into());
    defs.push(json!({
        "type": "function",
        "function": {
            "name": "help",
            "description": "List visible tools for the current remote workspace.",
            "parameters": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "names": {"type": "array", "maxItems": names.len(), "items": {"type": "string", "enum": names}}
                }
            }
        }
    }));
    defs
}

fn prepare_scripts(
    args: CommandArgs,
    job_default_timeout_ms: Option<u64>,
) -> Result<
    (
        Vec<PreparedScript>,
        u64,
        Option<crate::tools::CommandEscalationPlan>,
    ),
    ToolError,
> {
    if args.description.as_ref().is_some_and(|title| {
        title.trim().is_empty() || title.chars().count() > 80 || title.chars().any(char::is_control)
    }) {
        return Err(format_err("invalid_command_description"));
    }
    let escalation = crate::tools::validate_command_escalation(args.escalate, args.justification)?;
    if escalation
        .as_ref()
        .is_some_and(|esc| esc.scope == crate::tools::CommandEscalation::Host)
    {
        return Err(plain_err("remote_host_escalation_unsupported"));
    }
    let (default_timeout, max_timeout) = match job_default_timeout_ms {
        Some(default) => (default, MAX_JOB_TIMEOUT_MS),
        None => (DEFAULT_TIMEOUT_MS, MAX_TIMEOUT_MS),
    };
    let batch_timeout = args.timeout_ms.unwrap_or(default_timeout);
    if args.scripts.is_empty()
        || args.scripts.len() > MAX_SCRIPTS
        || batch_timeout == 0
        || batch_timeout > max_timeout
    {
        return Err(format_err("invalid_batch"));
    }
    if job_default_timeout_ms.is_some() && args.scripts.len() != 1 {
        return Err(format_err("remote_job_single_script_only"));
    }

    let mut total_arg_bytes = 0usize;
    let mut prepared = Vec::with_capacity(args.scripts.len());
    for script in args.scripts {
        if !valid_remote_executor(&script.executor) {
            return Err(format_err("invalid_executor"));
        }
        if script.args.len() > MAX_ARGS {
            return Err(format_err("argv_too_large"));
        }
        total_arg_bytes = total_arg_bytes.saturating_add(script.executor.len());
        for arg in &script.args {
            if arg.len() > MAX_ARG || arg.contains('\0') {
                return Err(format_err("invalid_argv"));
            }
            total_arg_bytes = total_arg_bytes.saturating_add(arg.len());
        }
        if total_arg_bytes > MAX_ARG_BYTES {
            return Err(format_err("argv_too_large"));
        }
        let cwd = match script.cwd {
            Some(c) if c == "." => None,
            Some(c) => {
                if !valid_remote_rel_path(&c) {
                    return Err(format_err("invalid_path"));
                }
                Some(c)
            }
            None => None,
        };
        let item_timeout = script.timeout_ms.unwrap_or(batch_timeout);
        if item_timeout == 0 || item_timeout > max_timeout {
            return Err(format_err("invalid_item_timeout"));
        }
        let env = script.env.unwrap_or_default();
        if env.len() > MAX_ENV {
            return Err(format_err("invalid_environment"));
        }
        let mut env_bytes = 0usize;
        for (k, v) in &env {
            if !valid_remote_env_name(k) || v.len() > MAX_ARG || v.contains('\0') {
                return Err(format_err("invalid_environment"));
            }
            env_bytes = env_bytes.saturating_add(k.len() + v.len());
        }
        if env_bytes > MAX_ENV_BYTES {
            return Err(format_err("invalid_environment"));
        }
        prepared.push(PreparedScript {
            program: script.executor,
            args: script.args,
            cwd,
            env,
            timeout_ms: item_timeout,
        });
    }
    Ok((prepared, batch_timeout, escalation))
}

pub fn prepare_remote_tool(
    handshake: &HandshakeResult,
    location: &WorkspaceLocation,
    call_id: Uuid,
    name: &str,
    mut arguments: Value,
    mode: PermissionMode,
    job_default_timeout_ms: u64,
) -> Result<RemoteToolPlan, ToolError> {
    let require_fs = || -> Result<(), ToolError> {
        if handshake.has_capability("fs") {
            Ok(())
        } else {
            Err(plain_err("remote_helper_unavailable"))
        }
    };
    let require_exec = || -> Result<(), ToolError> {
        if handshake.has_capability("exec") {
            Ok(())
        } else {
            Err(plain_err("remote_exec_unavailable"))
        }
    };

    let mut command_escalation: Option<crate::tools::CommandEscalationPlan> = None;
    let (action, risk, mutating, confined, summary, risk_reasons) = match name {
        SYSTEM_TIME_TOOL => {
            if !arguments.as_object().is_some_and(serde_json::Map::is_empty) {
                return Err(format_err("invalid_arguments"));
            }
            (
                RemoteAction::SystemTime,
                Risk::Allow,
                false,
                false,
                "Read host system time".to_string(),
                Vec::new(),
            )
        }
        "file.list" => {
            require_fs()?;
            let a: ListArgs = decode(&arguments)?;
            let offset = a.offset.unwrap_or(0);
            let limit = a.limit.unwrap_or(100);
            if offset > MAX_LIST_SCAN || limit == 0 || limit > MAX_LIST_ENTRIES {
                return Err(format_err("invalid_range"));
            }
            let path = match a.path {
                Some(p) if p == "." => None,
                Some(p) => {
                    if !valid_remote_rel_path(&p) {
                        return Err(format_err("invalid_path"));
                    }
                    Some(p)
                }
                None => None,
            };
            let summary = format!("List remote directory {}", path.as_deref().unwrap_or("."));
            (
                RemoteAction::FileList {
                    path,
                    offset,
                    limit,
                },
                Risk::Allow,
                false,
                false,
                summary,
                Vec::new(),
            )
        }
        "file.read" => {
            require_fs()?;
            let a: ReadArgs = decode(&arguments)?;
            if !valid_remote_rel_path(&a.path) {
                return Err(format_err("invalid_path"));
            }
            let byte_range = a.offset.is_some() || a.limit.is_some();
            let line_mode = a.start_line.is_some() || a.end_line.is_some();
            let valid_line = |n| (1..=MAX_REMOTE_READ_BYTES).contains(&n);
            if (byte_range && line_mode)
                || (a.metadata_only && (byte_range || line_mode))
                || a.start_line.is_some_and(|n| !valid_line(n))
                || a.end_line
                    .is_some_and(|n| !valid_line(n) || n < a.start_line.unwrap_or(1))
                || a.offset.unwrap_or(0) > MAX_REMOTE_READ_BYTES
                || a.limit.is_some_and(|n| n == 0 || n > MAX_REMOTE_READ_BYTES)
            {
                return Err(format_err("invalid_range"));
            }
            let summary = format!("Read remote file {}", a.path);
            (
                RemoteAction::FileRead {
                    path: a.path,
                    offset: a.offset,
                    limit: a.limit,
                    start_line: a.start_line,
                    end_line: a.end_line,
                    metadata_only: a.metadata_only,
                },
                Risk::Allow,
                false,
                false,
                summary,
                Vec::new(),
            )
        }
        "file.write" => {
            require_fs()?;
            let a: WriteArgs = decode(&arguments)?;
            if !valid_remote_rel_path(&a.path) {
                return Err(format_err("invalid_path"));
            }
            if a.content.len() > MAX_REMOTE_EDIT_BYTES {
                return Err(format_err("content_too_large"));
            }
            if a.create_new {
                if a.expected_sha256.is_some() {
                    return Err(format_err("create_with_version"));
                }
            } else {
                let Some(sha) = a.expected_sha256.as_deref() else {
                    return Err(format_err("missing_expected_sha256"));
                };
                if !valid_sha256(sha) {
                    return Err(format_err("invalid_sha256"));
                }
            }
            let summary = format!(
                "{} remote file {} ({} bytes)",
                if a.create_new { "Create" } else { "Write" },
                a.path,
                a.content.len()
            );
            (
                RemoteAction::FileWrite {
                    path: a.path,
                    content: a.content,
                    expected_sha256: a.expected_sha256,
                    create_new: a.create_new,
                },
                Risk::Ask,
                true,
                true,
                summary,
                vec!["remote workspace file mutation".to_string()],
            )
        }
        "file.edit" => {
            require_fs()?;
            let a: EditArgs = decode(&arguments)?;
            if !valid_remote_rel_path(&a.path) {
                return Err(format_err("invalid_path"));
            }
            if !valid_sha256(&a.expected_sha256) {
                return Err(format_err("invalid_sha256"));
            }
            if a.edits.is_empty() || a.edits.len() > MAX_EDITS {
                return Err(format_err("invalid_edits"));
            }
            let mut total_bytes = 0usize;
            let mut edits = Vec::with_capacity(a.edits.len());
            for item in a.edits {
                if item.old.is_empty() {
                    return Err(format_err("empty_edit_old"));
                }
                total_bytes = total_bytes
                    .saturating_add(item.old.len())
                    .saturating_add(item.new.len());
                if total_bytes > MAX_REMOTE_EDIT_BYTES {
                    return Err(format_err("content_too_large"));
                }
                edits.push((item.old, item.new));
            }
            let summary = format!("Edit remote file {} ({} edit(s))", a.path, edits.len());
            (
                RemoteAction::FileEdit {
                    path: a.path,
                    expected_sha256: a.expected_sha256,
                    edits,
                },
                Risk::Ask,
                true,
                true,
                summary,
                vec!["remote workspace file mutation".to_string()],
            )
        }
        "file.glob" => {
            require_fs()?;
            let a: GlobArgs = decode(&arguments)?;
            if a.pattern.is_empty()
                || a.pattern.len() > MAX_SEARCH_PATTERN_BYTES
                || a.pattern.chars().any(char::is_control)
            {
                return Err(format_err("invalid_pattern"));
            }
            let offset = a.offset.unwrap_or(0);
            let limit = a.limit.unwrap_or(GLOB_DEFAULT_LIMIT);
            if offset > MAX_SEARCH_OFFSET || limit == 0 || limit > MAX_GLOB_ENTRIES {
                return Err(format_err("invalid_range"));
            }
            let path = match a.path {
                Some(p) if p == "." => None,
                Some(p) => {
                    if !valid_remote_rel_path(&p) {
                        return Err(format_err("invalid_path"));
                    }
                    Some(p)
                }
                None => None,
            };
            let summary = format!("Glob remote workspace with {}", a.pattern);
            (
                RemoteAction::FileGlob {
                    pattern: a.pattern,
                    path,
                    kind: a.kind.unwrap_or(GlobKind::File),
                    offset,
                    limit,
                },
                Risk::Allow,
                false,
                false,
                summary,
                Vec::new(),
            )
        }
        "file.search" => {
            require_fs()?;
            let a: SearchArgs = decode(&arguments)?;
            if a.query.is_empty()
                || a.query.len() > MAX_SEARCH_QUERY_BYTES
                || a.query.contains(['\r', '\n', '\0'])
            {
                return Err(format_err("invalid_query"));
            }
            let offset = a.offset.unwrap_or(0);
            let limit = a.limit.unwrap_or(SEARCH_DEFAULT_LIMIT);
            let context = a.context_lines.unwrap_or(2);
            if offset > MAX_SEARCH_OFFSET
                || limit == 0
                || limit > SEARCH_LIMIT
                || context > MAX_SEARCH_CONTEXT
            {
                return Err(format_err("invalid_range"));
            }
            if let Some(g) = &a.glob
                && (g.is_empty()
                    || g.len() > MAX_SEARCH_PATTERN_BYTES
                    || g.chars().any(char::is_control))
            {
                return Err(format_err("invalid_pattern"));
            }
            let exclude_globs = a.exclude_globs.unwrap_or_default();
            if exclude_globs.len() > MAX_SEARCH_EXCLUDES
                || exclude_globs.iter().any(|g| {
                    let trimmed = g.trim();
                    trimmed.is_empty()
                        || trimmed.len() > MAX_SEARCH_PATTERN_BYTES
                        || trimmed.starts_with('-')
                        || trimmed.starts_with('!')
                        || trimmed.contains("..")
                        || trimmed.chars().any(char::is_control)
                })
            {
                return Err(format_err("invalid_exclude_glob"));
            }
            let regex = matches!(a.mode.unwrap_or(SearchMode::Literal), SearchMode::Regex);
            if regex {
                regex::RegexBuilder::new(&a.query)
                    .size_limit(SEARCH_REGEX_SIZE_LIMIT)
                    .dfa_size_limit(SEARCH_REGEX_DFA_SIZE_LIMIT)
                    .build()
                    .map_err(|err| match err {
                        regex::Error::CompiledTooBig(_) => format_err("regex_too_complex"),
                        _ => format_err("invalid_regex"),
                    })?;
            }
            let path = match a.path {
                Some(p) if p == "." => None,
                Some(p) => {
                    if !valid_remote_rel_path(&p) {
                        return Err(format_err("invalid_path"));
                    }
                    Some(p)
                }
                None => None,
            };
            let output = a.output.unwrap_or(SearchOutput::Matches);
            let summary = format!("Search remote workspace {}", path.as_deref().unwrap_or("."));
            (
                RemoteAction::FileSearch {
                    query: a.query,
                    regex,
                    case_sensitive: matches!(
                        a.case_mode.unwrap_or(CaseMode::Sensitive),
                        CaseMode::Sensitive
                    ),
                    path,
                    glob: a.glob,
                    exclude_globs,
                    context_lines: if matches!(output, SearchOutput::Matches) {
                        context
                    } else {
                        0
                    },
                    output,
                    offset,
                    limit,
                },
                Risk::Allow,
                false,
                false,
                summary,
                Vec::new(),
            )
        }
        "command.execute" => {
            require_exec()?;
            crate::tools::normalize_command_args(&mut arguments);
            let a: CommandArgs = decode(&arguments)?;
            let (scripts, batch_timeout_ms, escalation) = prepare_scripts(a, None)?;
            let read_only = mode == PermissionMode::ReadOnly;
            let allow_network = escalation.is_some();
            let summary = if allow_network {
                format!(
                    "Execute {} remote command(s) in bwrap sandbox ({}, one-shot network escalation; requires human approval)",
                    scripts.len(),
                    if read_only { "read-only" } else { "writable" }
                )
            } else {
                format!(
                    "Execute {} remote command(s) in bwrap sandbox ({})",
                    scripts.len(),
                    if read_only { "read-only" } else { "writable" }
                )
            };
            let (risk, confined, risk_reasons) = match &escalation {
                Some(esc) => (
                    Risk::Manual,
                    false,
                    vec![esc.scope.risk_reason().to_string()],
                ),
                None => (
                    Risk::Ask,
                    true,
                    vec!["remote bwrap sandbox command execution".to_string()],
                ),
            };
            command_escalation = escalation;
            (
                RemoteAction::CommandExecute {
                    scripts,
                    batch_timeout_ms,
                    read_only,
                    allow_network,
                },
                risk,
                !read_only,
                confined,
                summary,
                risk_reasons,
            )
        }
        "job.start" => {
            require_exec()?;
            let a: CommandArgs = decode(&arguments)?;
            let (mut scripts, batch_timeout_ms, escalation) =
                prepare_scripts(a, Some(job_default_timeout_ms))?;
            let mut script = scripts.remove(0);
            // The helper supervises one script. Freeze the earlier limit before approval.
            script.timeout_ms = script.timeout_ms.min(batch_timeout_ms);
            let read_only = mode == PermissionMode::ReadOnly;
            let allow_network = escalation.is_some();
            let summary = format!(
                "Start remote background job {} in bwrap sandbox ({}, timeout {} ms{})",
                script.program,
                if read_only { "read-only" } else { "writable" },
                script.timeout_ms,
                if allow_network {
                    ", one-shot network escalation; requires human approval"
                } else {
                    ""
                }
            );
            let (risk, confined, risk_reasons) = match &escalation {
                Some(esc) => (
                    Risk::Manual,
                    false,
                    vec![esc.scope.risk_reason().to_string()],
                ),
                None => (
                    Risk::Ask,
                    true,
                    vec!["remote bwrap background job start".to_string()],
                ),
            };
            command_escalation = escalation;
            (
                RemoteAction::JobStart {
                    script,
                    read_only,
                    allow_network,
                },
                risk,
                !read_only,
                confined,
                summary,
                risk_reasons,
            )
        }
        "job.read" => {
            let a: JobReadToolArgs = decode(&arguments)?;
            let limit = a.limit.unwrap_or(8);
            let wait_ms = a.timeout_ms.unwrap_or(0);
            if a.job_id.is_nil() || limit == 0 || limit > 32 || wait_ms > MAX_JOB_READ_WAIT_MS {
                return Err(format_err("invalid_range"));
            }
            let summary = format!("Read remote background job {}", a.job_id);
            (
                RemoteAction::JobRead,
                Risk::Allow,
                false,
                false,
                summary,
                Vec::new(),
            )
        }
        _ => return Err(format_err("unknown_tool")),
    };

    let remote_root = match location {
        WorkspaceLocation::Ssh { remote_root, .. } => remote_root.as_str(),
        WorkspaceLocation::Local { .. } => "/",
    };
    let resolve_remote_cwd = |cwd: Option<&str>| -> String {
        match cwd {
            Some(rel) if !rel.is_empty() && rel != "." => {
                format!(
                    "{}/{}",
                    remote_root.trim_end_matches('/'),
                    rel.trim_start_matches('/')
                )
            }
            _ => remote_root.to_string(),
        }
    };
    let (command_cwds, command_execution_boundaries, command_network_access) = match &action {
        RemoteAction::CommandExecute {
            scripts,
            read_only,
            allow_network,
            ..
        } => {
            let boundary = if *read_only {
                "bubblewrap_read_only_workspace"
            } else {
                "bubblewrap_writable_workspace"
            };
            (
                scripts
                    .iter()
                    .map(|s| resolve_remote_cwd(s.cwd.as_deref()))
                    .collect(),
                vec![boundary.to_string(); scripts.len()],
                vec![*allow_network; scripts.len()],
            )
        }
        RemoteAction::JobStart {
            script,
            read_only,
            allow_network,
        } => {
            let boundary = if *read_only {
                "bubblewrap_read_only_workspace"
            } else {
                "bubblewrap_writable_workspace"
            };
            (
                vec![resolve_remote_cwd(script.cwd.as_deref())],
                vec![boundary.to_string()],
                vec![*allow_network],
            )
        }
        _ => (Vec::new(), Vec::new(), Vec::new()),
    };

    let mut digest_fields = json!({
        "name": name,
        "arguments": arguments,
        "location": location.display_path(),
        "command_escalation": command_escalation,
        "command_network_access": command_network_access,
    });
    if let RemoteAction::JobStart { script, .. } = &action {
        digest_fields["job_timeout_ms"] = json!(script.timeout_ms);
    }
    let digest_input =
        serde_json::to_vec(&digest_fields).map_err(|_| plain_err("plan_encoding_failed"))?;
    let digest = format!("{:x}", Sha256::digest(digest_input));

    Ok(RemoteToolPlan {
        call_id,
        name: name.to_string(),
        arguments,
        risk,
        risk_reasons,
        summary,
        digest,
        mutating,
        confined_remote_workspace: confined,
        command_cwds,
        command_execution_boundaries,
        command_escalation,
        command_network_access,
        action,
    })
}

fn rpc_error_code(err: &RpcError) -> String {
    err.data
        .as_ref()
        .and_then(|d| d.get("code"))
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| {
            if err.code == crate::wire::NOT_FOUND {
                "not_found".to_string()
            } else if err.code == crate::wire::CONFLICT {
                "conflict".to_string()
            } else if err.code == crate::wire::RESPONSE_TOO_LARGE {
                "response_too_large".to_string()
            } else {
                "remote_rpc_failed".to_string()
            }
        })
}

fn rpc_error_effect(err: &RpcError, default_effect: &str) -> String {
    if let Some(effect) = err
        .data
        .as_ref()
        .and_then(|d| d.get("effect"))
        .and_then(Value::as_str)
    {
        return effect.to_string();
    }
    if rpc_error_code(err) == "remote_effect_unknown" {
        return "unknown".to_string();
    }
    default_effect.to_string()
}

fn outcome_from_rpc_error(err: RpcError, default_effect: &str) -> ToolOutcome {
    let code = rpc_error_code(&err);
    let effect = rpc_error_effect(&err, default_effect);
    let message = super::remote_recovery_hint(&code).unwrap_or(&err.message);
    let mut result =
        json!({"code":code,"message":message,"format_error":code=="invalid_utf8_boundary"});
    if effect == "none"
        && matches!(
            code.as_str(),
            "workspace_file_conflict" | "workspace_file_exists" | "version_conflict"
        )
    {
        result["hint"] = json!(crate::tools::FILE_CONFLICT_HINT);
    }
    if code == "file_too_large"
        && let Some(bytes) = err.data.as_ref().and_then(|d| d["bytes"].as_u64())
    {
        result["bytes"] = json!(bytes);
    }
    ToolOutcome {
        status: "failed".into(),
        effect,
        result,
        artifacts: Vec::new(),
    }
}

fn map_remote_effect(effect: RemoteEffect) -> String {
    match effect {
        RemoteEffect::Applied => "confirmed".to_string(),
        RemoteEffect::Unknown => "unknown".to_string(),
        RemoteEffect::None => "none".to_string(),
    }
}

async fn await_remote_rpc(
    backend: &PluginWorkspaceBackend,
    method: &str,
    params: Value,
    rpc_timeout: Duration,
    cancel: &CancellationToken,
    deadline: Instant,
    mutating: bool,
) -> Result<Value, ToolOutcome> {
    if cancel.is_cancelled() {
        return Err(ToolOutcome {
            status: "interrupted".into(),
            effect: "none".into(),
            result: json!({"code": "cancelled", "not_executed": true, "format_error": false}),
            artifacts: Vec::new(),
        });
    }
    if Instant::now() >= deadline {
        return Err(ToolOutcome {
            status: "interrupted".into(),
            effect: "none".into(),
            result: json!({"code": "timeout", "not_executed": true, "format_error": false}),
            artifacts: Vec::new(),
        });
    }
    let fut = backend.call_remote_method(method, params, rpc_timeout);
    tokio::pin!(fut);
    tokio::select! {
        biased;
        res = &mut fut => res.map_err(|err| outcome_from_rpc_error(err, "none")),
        _ = cancel.cancelled() => Err(ToolOutcome {
            status: "interrupted".into(),
            effect: if mutating { "unknown" } else { "none" }.into(),
            result: json!({"code": "cancelled", "format_error": false}),
            artifacts: Vec::new(),
        }),
        _ = tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)) => Err(ToolOutcome {
            status: "interrupted".into(),
            effect: if mutating { "unknown" } else { "none" }.into(),
            result: json!({"code": "timeout", "format_error": false}),
            artifacts: Vec::new(),
        }),
    }
}

fn malformed_read() -> ToolOutcome {
    ToolOutcome {
        status: "failed".into(),
        effect: "none".into(),
        result: json!({"code":"malformed_remote_response","format_error":false}),
        artifacts: Vec::new(),
    }
}

async fn read_remote_text(
    backend: &PluginWorkspaceBackend,
    path: &str,
    selection: FsTextSelection,
    cancel: &CancellationToken,
    deadline: Instant,
) -> Result<FsTextResult, ToolOutcome> {
    let params = FsTextParams {
        path: path.into(),
        selection,
    };
    let raw = await_remote_rpc(
        backend,
        METHOD_FS_READ_TEXT,
        json!(params),
        REMOTE_FS_RPC_TIMEOUT,
        cancel,
        deadline,
        false,
    )
    .await?;
    let result: FsTextResult = serde_json::from_value(raw).map_err(|_| malformed_read())?;
    match (params.selection, &result.slice) {
        (FsTextSelection::Metadata, FsTextSlice::Metadata)
        | (FsTextSelection::Edit, FsTextSlice::Edit { .. }) => {}
        (FsTextSelection::Bytes { .. }, FsTextSlice::Bytes { content, .. })
        | (FsTextSelection::Lines { .. }, FsTextSlice::Lines { content, .. })
            if content.len() <= MAX_TEXT_SLICE_BYTES => {}
        _ => return Err(malformed_read()),
    }
    Ok(result)
}

fn unknown_start(code: &str) -> ToolOutcome {
    let mut outcome = unknown_job(code);
    outcome.result["spawned"] = Value::Null;
    outcome
}

fn unknown_job(code: &str) -> ToolOutcome {
    ToolOutcome {
        status: "unknown".into(),
        effect: "unknown".into(),
        result: json!({"code":code, "business_success":false, "output_complete":false, "scripts":[]}),
        artifacts: Vec::new(),
    }
}

fn job_terminal(page: &JobReadResult, truncated: bool) -> ToolOutcome {
    // pa-helper publishes these states only after waiting for the child and
    // draining the output pipes. A cancellation acknowledgement alone is not a receipt.
    let (status, effect, code) = match page.state.as_str() {
        "exited" => ("completed", "confirmed", None),
        "cancelled" => ("cancelled", "unknown", Some("cancelled")),
        "failed" if page.reason.as_deref() == Some("timeout") => {
            ("unknown", "unknown", Some("timeout"))
        }
        "failed" => return unknown_job(page.reason.as_deref().unwrap_or("remote_effect_unknown")),
        _ => return unknown_job("malformed_remote_response"),
    };
    let success = code.is_none() && page.exit_code == Some(0);
    let mut result = json!({
        "business_success":success,"output_complete":!truncated && code.is_none(),
        "scripts":[{"ordinal":0, "exit_code":page.exit_code,"signal":page.signal,
            "business_success":success, "timed_out":code==Some("timeout"),"cancelled":code==Some("cancelled"),
            "reaped":true,"stdout_truncated":truncated,"code":code}],
        "not_started":[]
    });
    if let Some(code) = code {
        result["code"] = json!(code);
    }
    ToolOutcome {
        status: status.into(),
        effect: effect.into(),
        result,
        artifacts: Vec::new(),
    }
}

/// A helper job has a volatile, connection-local ID. Dispatch it once and
/// translate its byte cursor into the same durable output stream as local jobs.
pub(super) async fn execute_remote_job(
    backend: &PluginWorkspaceBackend,
    plan: RemoteToolPlan,
    cancel: CancellationToken,
    mut output: OutputFn,
) -> ToolOutcome {
    let RemoteAction::JobStart {
        script,
        read_only,
        allow_network,
    } = plan.action
    else {
        return outcome_from_rpc_error(RpcError::invalid_params("expected job.start"), "none");
    };
    if cancel.is_cancelled() {
        return ToolOutcome {
            status: "cancelled".into(),
            effect: "none".into(),
            artifacts: Vec::new(),
            result: json!({"code":"cancelled","business_success":false,"output_complete":true,"scripts":[]}),
        };
    }
    let timeout = Duration::from_millis(script.timeout_ms);
    let params = script.job_request(read_only, allow_network);
    // If stop races the start RPC, finish receiving the ID so the new
    // process can still be cancelled. Never replay an ambiguous start.
    let job_id = match backend
        .call_remote_method(METHOD_JOB_START, json!(params), REMOTE_FS_RPC_TIMEOUT)
        .await
    {
        Ok(raw) => match serde_json::from_value::<JobStartResult>(raw) {
            Ok(job) if !job.job_id.is_empty() => job.job_id,
            _ => return unknown_start("malformed_remote_response"),
        },
        Err(error) => {
            if rpc_error_code(&error) == "timeout" {
                return unknown_start("remote_effect_unknown");
            }
            let mut outcome = outcome_from_rpc_error(error, "unknown");
            if outcome.effect == "unknown" {
                outcome.status = "unknown".into();
                outcome.result["spawned"] = Value::Null;
            }
            outcome.result["scripts"] = json!([]);
            outcome.result["output_complete"] = json!(outcome.effect == "none");
            outcome.result["business_success"] = json!(false);
            return outcome;
        }
    };
    let mut offset = 0;
    let mut remaining = backend.job_max_output_bytes;
    let mut truncated = false;
    let mut cancelling = false;
    // The helper owns the execution deadline. Allow bounded time for the
    // terminal reply and any final output after the child's time has expired.
    let mut deadline = Instant::now() + timeout + REMOTE_FS_RPC_TIMEOUT;
    loop {
        if cancel.is_cancelled() && !cancelling {
            cancelling = true;
            deadline = Instant::now() + Duration::from_secs(5);
            let params = JobCancelParams {
                job_id: job_id.clone(),
            };
            // A normal exit can win the cancellation race. Read the final
            // receipt even if the cancellation acknowledgement was lost.
            let _ = backend
                .call_remote_method(METHOD_JOB_CANCEL, json!(params), REMOTE_CANCEL_RPC_TIMEOUT)
                .await;
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return unknown_job("remote_effect_unknown");
        }
        let params = JobReadParams {
            job_id: job_id.clone(),
            offset,
            max_bytes: Some(64 * 1024),
        };
        let page = match backend
            .call_remote_method(
                METHOD_JOB_READ,
                json!(params),
                left.min(REMOTE_FS_RPC_TIMEOUT),
            )
            .await
        {
            Ok(raw) => match serde_json::from_value::<JobReadResult>(raw) {
                Ok(page)
                    if page.job_id == job_id
                        && page.offset >= offset
                        && page.next_offset >= page.offset
                        && (!page.has_more || page.next_offset > offset) =>
                {
                    page
                }
                _ => return unknown_job("malformed_remote_response"),
            },
            Err(e) => {
                let code = rpc_error_code(&e);
                return unknown_job(if code == "timeout" {
                    "remote_effect_unknown"
                } else {
                    &code
                });
            }
        };
        truncated |= page.lossy
            || page.offset != offset
            || page.next_offset - page.offset != page.output.len() as u64;
        offset = page.next_offset;
        // The remote ring merges stdout/stderr. Split only at character
        // boundaries and stop forwarding once the configured budget is spent.
        let mut text = page.output.as_str();
        while !text.is_empty() {
            let n = text.floor_char_boundary(remaining.min(8192).min(text.len()));
            if n == 0 || output(true, &text.as_bytes()[..n]).is_err() {
                if n != 0 {
                    cancel.cancel();
                }
                remaining = 0;
                truncated = true;
                break;
            }
            text = &text[n..];
            remaining -= n;
        }
        if page.has_more && remaining != 0 {
            continue;
        }
        truncated |= page.has_more;
        if page.state != "running" {
            return job_terminal(&page, truncated);
        }
        tokio::select! {
            _=cancel.cancelled(), if !cancelling=>{},
            _=tokio::time::sleep(Duration::from_millis(500))=>{},
        }
    }
}

pub async fn execute_remote_tool(
    backend: &PluginWorkspaceBackend,
    plan: RemoteToolPlan,
    cancel: CancellationToken,
    start: StartFn,
    not_after: Instant,
) -> ToolOutcome {
    if let Err(err) = start() {
        return ToolOutcome {
            status: "interrupted".into(),
            effect: "none".into(),
            result: json!({
                "code": err.code,
                "format_error": err.format_error,
                "not_executed": true,
            }),
            artifacts: Vec::new(),
        };
    }

    if cancel.is_cancelled() || Instant::now() >= not_after {
        return ToolOutcome {
            status: "interrupted".into(),
            effect: "none".into(),
            result: json!({"code": "cancelled", "not_executed": true, "format_error": false}),
            artifacts: Vec::new(),
        };
    }

    match plan.action {
        RemoteAction::SystemTime => {
            let utc = chrono::Utc::now();
            let local = utc.with_timezone(&chrono::Local);
            ToolOutcome {
                status: "completed".into(),
                result: json!({
                    "utc": utc.to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true),
                    "local": local.to_rfc3339(),
                    "utc_offset_seconds": local.offset().local_minus_utc(),
                }),
                effect: "none".into(),
                artifacts: Vec::new(),
            }
        }
        RemoteAction::FileList {
            path,
            offset,
            limit,
        } => {
            let params = FsListParams {
                path,
                offset: Some(offset),
                limit: Some(limit),
            };
            match await_remote_rpc(
                backend,
                METHOD_FS_LIST,
                json!(params),
                REMOTE_FS_RPC_TIMEOUT,
                &cancel,
                not_after,
                false,
            )
            .await
            {
                Ok(raw) => match serde_json::from_value::<FsListResult>(raw) {
                    Ok(res) => ToolOutcome {
                        status: "completed".into(),
                        effect: "read".into(),
                        result: json!({
                            "path": res.path,
                            "entries": res.entries,
                            "offset": res.offset,
                            "next_offset": res.next_offset,
                            "truncated": res.truncated,
                            "total_seen": res.total_seen,
                        }),
                        artifacts: Vec::new(),
                    },
                    Err(_) => ToolOutcome {
                        status: "failed".into(),
                        effect: "none".into(),
                        result: json!({"code": "malformed_remote_response", "format_error": false}),
                        artifacts: Vec::new(),
                    },
                },
                Err(outcome) => outcome,
            }
        }
        RemoteAction::FileRead {
            path,
            offset,
            limit,
            start_line,
            end_line,
            metadata_only,
        } => {
            let selection = if metadata_only {
                FsTextSelection::Metadata
            } else if start_line.is_some() || end_line.is_some() {
                FsTextSelection::Lines {
                    start: start_line.unwrap_or(1),
                    end: end_line.unwrap_or(MAX_REMOTE_READ_BYTES),
                }
            } else {
                FsTextSelection::Bytes {
                    offset: offset.unwrap_or(0),
                    limit: limit.unwrap_or(MAX_TEXT_SLICE_BYTES),
                }
            };
            let FsTextResult {
                bytes,
                lines,
                sha256,
                slice,
            } = match read_remote_text(backend, &path, selection, &cancel, not_after).await {
                Ok(v) => v,
                Err(outcome) => return outcome,
            };
            let result = match slice {
                FsTextSlice::Metadata => {
                    json!({"path":path,"bytes":bytes,"lines":lines,"encoding":"utf-8","sha256":sha256})
                }
                FsTextSlice::Lines {
                    start_line,
                    end_line,
                    truncated,
                    content,
                } => json!({
                    "path":path,"bytes":bytes,"lines":lines,"sha256":sha256,
                    "start_line":start_line,"end_line":end_line,"truncated":truncated,"content":content
                }),
                FsTextSlice::Bytes {
                    offset,
                    next_offset,
                    truncated,
                    content,
                } => json!({
                    "path":path,"bytes":bytes,"lines":lines,"sha256":sha256,
                    "offset":offset,"next_offset":next_offset,"truncated":truncated,"content":content
                }),
                FsTextSlice::Edit { .. } => return malformed_read(),
            };
            ToolOutcome {
                status: "completed".into(),
                effect: "read".into(),
                result,
                artifacts: Vec::new(),
            }
        }
        RemoteAction::FileWrite {
            path,
            content,
            expected_sha256,
            create_new,
        } => {
            let params = FsWriteParams {
                path,
                content,
                encoding: FsWriteEncoding::Utf8,
                expected_sha256,
                create: create_new,
            };
            match await_remote_rpc(
                backend,
                METHOD_FS_WRITE,
                json!(params),
                REMOTE_FS_RPC_TIMEOUT,
                &cancel,
                not_after,
                true,
            )
            .await
            {
                Ok(raw) => match serde_json::from_value::<FsWriteResult>(raw) {
                    Ok(res) => ToolOutcome {
                        status: "completed".into(),
                        effect: map_remote_effect(res.effect),
                        result: json!({
                            "path": res.path,
                            "bytes": res.bytes,
                            "sha256": res.sha256,
                            "created": res.created,
                        }),
                        artifacts: Vec::new(),
                    },
                    Err(_) => ToolOutcome {
                        status: "failed".into(),
                        effect: "unknown".into(),
                        result: json!({"code": "malformed_remote_response", "format_error": false}),
                        artifacts: Vec::new(),
                    },
                },
                Err(outcome) => outcome,
            }
        }
        RemoteAction::FileEdit {
            path,
            expected_sha256,
            edits,
        } => {
            let (mut current, actual_sha) =
                match read_remote_text(backend, &path, FsTextSelection::Edit, &cancel, not_after)
                    .await
                {
                    Ok(FsTextResult {
                        bytes,
                        sha256,
                        slice: FsTextSlice::Edit { base64 },
                        ..
                    }) => {
                        let Some(text) = BASE64
                            .decode(base64)
                            .ok()
                            .filter(|buf| buf.len() == bytes && bytes <= MAX_REMOTE_EDIT_BYTES)
                            .and_then(|buf| String::from_utf8(buf).ok())
                        else {
                            return malformed_read();
                        };
                        (text, sha256)
                    }
                    Ok(_) => return malformed_read(),
                    Err(mut outcome) => {
                        outcome.effect = "none".into();
                        return outcome;
                    }
                };
            if actual_sha != expected_sha256 {
                return ToolOutcome {
                    status: "failed".into(),
                    effect: "none".into(),
                    result: json!({
                        "code": "version_conflict",
                        "hint": crate::tools::FILE_CONFLICT_HINT,
                        "expected_sha256": expected_sha256,
                        "actual_sha256": actual_sha,
                        "format_error": false,
                    }),
                    artifacts: Vec::new(),
                };
            }
            for (index, (old, new_text)) in edits.iter().enumerate() {
                let pos = match crate::tools::unique_edit_offset(&current, old) {
                    Ok(pos) => pos,
                    Err(error) => {
                        let code = match error {
                            crate::tools::EditMismatch::Missing => "match_not_found",
                            crate::tools::EditMismatch::NotUnique => "match_not_unique",
                        };
                        return ToolOutcome {
                            status: "failed".into(),
                            effect: "none".into(),
                            result: json!({
                                "code": code, "edit_index": index, "format_error": false,
                                "hint": crate::tools::EDIT_MATCH_HINT,
                            }),
                            artifacts: Vec::new(),
                        };
                    }
                };
                let mut updated = String::with_capacity(current.len() - old.len() + new_text.len());
                updated.push_str(&current[..pos]);
                updated.push_str(new_text);
                updated.push_str(&current[pos + old.len()..]);
                if updated.len() > MAX_REMOTE_EDIT_BYTES {
                    return ToolOutcome {
                        status: "failed".into(),
                        effect: "none".into(),
                        result: json!({"code": "content_too_large", "format_error": false}),
                        artifacts: Vec::new(),
                    };
                }
                current = updated;
            }
            let params = FsWriteParams {
                path,
                content: current,
                encoding: FsWriteEncoding::Utf8,
                expected_sha256: Some(expected_sha256),
                create: false,
            };
            match await_remote_rpc(
                backend,
                METHOD_FS_WRITE,
                json!(params),
                REMOTE_FS_RPC_TIMEOUT,
                &cancel,
                not_after,
                true,
            )
            .await
            {
                Ok(raw) => match serde_json::from_value::<FsWriteResult>(raw) {
                    Ok(res) => ToolOutcome {
                        status: "completed".into(),
                        effect: map_remote_effect(res.effect),
                        result: json!({
                            "path": res.path,
                            "bytes": res.bytes,
                            "sha256": res.sha256,
                            "edits_applied": edits.len(),
                        }),
                        artifacts: Vec::new(),
                    },
                    Err(_) => ToolOutcome {
                        status: "failed".into(),
                        effect: "unknown".into(),
                        result: json!({"code": "malformed_remote_response", "format_error": false}),
                        artifacts: Vec::new(),
                    },
                },
                Err(outcome) => outcome,
            }
        }
        RemoteAction::FileGlob {
            pattern,
            path,
            kind,
            offset,
            limit,
        } => {
            let params = FsGlobParams {
                pattern,
                path,
                limit: Some(limit),
                page: Some(FsGlobPage { kind, offset }),
                include_hidden: false,
            };
            match await_remote_rpc(
                backend,
                METHOD_FS_GLOB,
                json!(params),
                REMOTE_FS_RPC_TIMEOUT,
                &cancel,
                not_after,
                false,
            )
            .await
            {
                Ok(raw) => match serde_json::from_value::<FsGlobResult>(raw) {
                    Ok(FsGlobResult {
                        path,
                        pattern,
                        matches,
                        truncated,
                        has_more: Some(has_more),
                    }) => {
                        let next_offset = offset + matches.len();
                        let entries: Vec<_> = matches.into_iter()
                            .map(|entry| json!({"path":entry.path, "kind":kind, "bytes":entry.bytes}))
                            .collect();
                        ToolOutcome {
                            status: "completed".into(),
                            effect: "read".into(),
                            result: json!({
                                "path": path,
                                "pattern": pattern,
                                "kind": kind,
                                "entries": entries,
                                "offset": offset,
                                "limit": limit,
                                "next_offset": has_more.then_some(next_offset),
                                "has_more": has_more,
                                "truncated": truncated,
                                "ordering": "path",
                                "snapshot": false,
                            }),
                            artifacts: Vec::new(),
                        }
                    }
                    _ => ToolOutcome {
                        status: "failed".into(),
                        effect: "none".into(),
                        result: json!({"code": "malformed_remote_response", "format_error": false}),
                        artifacts: Vec::new(),
                    },
                },
                Err(outcome) => outcome,
            }
        }
        RemoteAction::FileSearch {
            query,
            regex,
            case_sensitive,
            path,
            glob,
            exclude_globs,
            context_lines,
            output,
            offset,
            limit,
        } => {
            let glob_for_result = glob.clone();
            let params = FsSearchParams {
                query,
                path,
                regex,
                case_sensitive,
                glob,
                exclude_globs,
                context_lines: (matches!(output, SearchOutput::Matches) && context_lines > 0)
                    .then_some(context_lines),
                limit: Some(limit),
                page: Some(FsSearchPage { output, offset }),
            };
            match await_remote_rpc(
                backend,
                METHOD_FS_SEARCH,
                json!(params),
                REMOTE_FS_RPC_TIMEOUT,
                &cancel,
                not_after,
                false,
            )
            .await
            {
                Ok(raw) => match serde_json::from_value::<FsSearchResult>(raw) {
                    Ok(FsSearchResult {
                        path,
                        query,
                        engine,
                        matches,
                        truncated,
                        page: Some(page),
                    }) => {
                        let by_line = output == SearchOutput::Matches;
                        let rows = if by_line {
                            matches.len()
                        } else {
                            page.files.len()
                        };
                        let mut result = json!({
                            "path": path,
                            "query": query,
                            "glob": glob_for_result,
                            "output": output,
                            "offset": offset,
                            "limit": limit,
                            "next_offset": page.has_more.then_some(offset + rows),
                            "has_more": page.has_more,
                            "truncated": truncated,
                            "ordering": if by_line { "path,line" } else { "path" },
                            "snapshot": false,
                            "engine": engine,
                        });
                        match output {
                            SearchOutput::Matches => {
                                result["context_lines"] = json!(context_lines);
                                result["matches"] = json!(matches);
                            }
                            SearchOutput::Files => {
                                result["files"] = Value::Array(
                                    page.files
                                        .into_iter()
                                        .map(|f| Value::String(f.path))
                                        .collect(),
                                );
                            }
                            SearchOutput::Count => {
                                result["files"] = json!(page.files);
                                result["total_matches"] = json!(page.total_matches);
                            }
                        }
                        ToolOutcome {
                            status: "completed".into(),
                            effect: "read".into(),
                            result,
                            artifacts: Vec::new(),
                        }
                    }
                    _ => ToolOutcome {
                        status: "failed".into(),
                        effect: "none".into(),
                        result: json!({"code": "malformed_remote_response", "format_error": false}),
                        artifacts: Vec::new(),
                    },
                },
                Err(outcome) => outcome,
            }
        }
        RemoteAction::CommandExecute {
            scripts,
            batch_timeout_ms,
            read_only,
            allow_network,
        } => {
            let batch_deadline =
                not_after.min(Instant::now() + Duration::from_millis(batch_timeout_ms));
            let total = scripts.len();
            let mut results = Vec::with_capacity(total);
            let mut completed_effect = "none";

            for (ordinal, script) in scripts.into_iter().enumerate() {
                let now = Instant::now();
                if cancel.is_cancelled() || now >= batch_deadline {
                    let code = if cancel.is_cancelled() {
                        "cancelled"
                    } else {
                        "timeout"
                    };
                    return ToolOutcome {
                        // All dispatched scripts have final receipts. As with a nonzero
                        // exit, a completed command can have an unsuccessful batch.
                        status: if results.is_empty() {
                            "interrupted"
                        } else {
                            "completed"
                        }
                        .into(),
                        effect: completed_effect.into(),
                        result: json!({
                            "code": code,
                            "business_success": false,
                            "scripts": results,
                            "not_started": not_started_rows(ordinal, total, code),
                            "output_complete": scripts_output_complete(&results),
                            "format_error": false,
                        }),
                        artifacts: Vec::new(),
                    };
                }
                let remaining_ms = batch_deadline
                    .saturating_duration_since(now)
                    .as_millis()
                    .clamp(1, MAX_TIMEOUT_MS as u128) as u64;
                let effective_timeout_ms = script.timeout_ms.min(remaining_ms);
                let exec_id = Uuid::new_v4().to_string();
                let params = ProcExecParams {
                    exec_id: Some(exec_id.clone()),
                    program: script.program.clone(),
                    args: script.args.clone(),
                    cwd: script.cwd.clone(),
                    env: script.env.clone(),
                    timeout_ms: Some(effective_timeout_ms),
                    max_output_bytes: None,
                    read_only,
                    allow_network,
                };
                let rpc_timeout = Duration::from_millis(effective_timeout_ms)
                    .saturating_add(Duration::from_secs(15));
                let rpc_fut =
                    backend.call_remote_method(METHOD_PROC_EXEC, json!(params), rpc_timeout);
                tokio::pin!(rpc_fut);

                let reply = tokio::select! {
                    biased;
                    res = &mut rpc_fut => res,
                    _ = cancel.cancelled() => {
                        let _ = backend
                            .call_remote_method(
                                METHOD_PROC_CANCEL,
                                json!(ProcCancelParams { exec_id }),
                                REMOTE_CANCEL_RPC_TIMEOUT,
                            )
                            .await;
                        return ToolOutcome {
                            status: "interrupted".into(),
                            effect: "unknown".into(),
                            result: json!({
                                "code": "cancelled",
                                "scripts": results,
                                "business_success": false,
                                "not_started": not_started_rows(ordinal + 1, total, "cancelled"),
                                "output_complete": false,
                                "format_error": false,
                            }),
                            artifacts: Vec::new(),
                        };
                    }
                    // The helper enforces the execution budget. Let the bounded RPC
                    // deliver its final status and output, up to the outer tool deadline.
                    _ = tokio::time::sleep_until(tokio::time::Instant::from_std(not_after)) => {
                        let _ = backend
                            .call_remote_method(
                                METHOD_PROC_CANCEL,
                                json!(ProcCancelParams { exec_id }),
                                REMOTE_CANCEL_RPC_TIMEOUT,
                            )
                            .await;
                        return ToolOutcome {
                            status: "interrupted".into(),
                            effect: "unknown".into(),
                            result: json!({
                                "code": "timeout",
                                "scripts": results,
                                "business_success": false,
                                "not_started": not_started_rows(ordinal + 1, total, "timeout"),
                                "output_complete": false,
                                "format_error": false,
                            }),
                            artifacts: Vec::new(),
                        };
                    }
                };

                match reply {
                    Ok(raw) => {
                        let parsed: ProcExecResult = match serde_json::from_value(raw) {
                            Ok(p) => p,
                            Err(_) => {
                                return ToolOutcome {
                                    status: "failed".into(),
                                    effect: "unknown".into(),
                                    result: json!({
                                        "code": "malformed_remote_response",
                                        "scripts": results,
                                        "business_success": false,
                                        "not_started": not_started_rows(ordinal + 1, total, "malformed_remote_response"),
                                        "output_complete": false,
                                        "format_error": false,
                                    }),
                                    artifacts: Vec::new(),
                                };
                            }
                        };
                        let interrupted = parsed.timed_out || parsed.cancelled;
                        let reaped = parsed.exit_code.is_some() || parsed.signal.is_some();
                        let business_failed = !interrupted && parsed.exit_code != Some(0);
                        let eff = map_remote_effect(parsed.effect);
                        results.push(json!({
                            "ordinal": ordinal,
                            "executor": script.program,
                            "exit_code": parsed.exit_code,
                            "signal": parsed.signal,
                            "reaped": reaped.then_some(true),
                            "timed_out": parsed.timed_out,
                            "cancelled": parsed.cancelled,
                            "stdout": parsed.stdout,
                            "stderr": parsed.stderr,
                            "stdout_truncated": parsed.stdout_truncated,
                            "stderr_truncated": parsed.stderr_truncated,
                            "duration_ms": parsed.duration_ms,
                            "sandbox": parsed.sandbox,
                        }));
                        if interrupted {
                            // A killed writer can leave partial changes. Only a reaped,
                            // isolated read has no external effects to verify.
                            let isolated_timeout = parsed.timed_out
                                && !parsed.cancelled
                                && read_only
                                && !allow_network
                                && parsed.effect == RemoteEffect::None
                                && reaped;
                            let code = if parsed.timed_out {
                                "timeout"
                            } else {
                                "cancelled"
                            };
                            return ToolOutcome {
                                status: if parsed.cancelled {
                                    "interrupted"
                                } else {
                                    "failed"
                                }
                                .into(),
                                effect: if isolated_timeout { "none" } else { "unknown" }.into(),
                                result: json!({
                                    "code": code,
                                    "business_success": false,
                                    "scripts": results,
                                    "not_started": not_started_rows(ordinal + 1, total, code),
                                    "output_complete": false,
                                    "format_error": false,
                                }),
                                artifacts: Vec::new(),
                            };
                        }
                        if !reaped || parsed.effect == RemoteEffect::Unknown {
                            return ToolOutcome {
                                status: "failed".into(),
                                effect: "unknown".into(),
                                result: json!({
                                    "code": "outcome_unknown", "scripts": results, "business_success": false,
                                    "not_started": not_started_rows(ordinal + 1, total, "outcome_unknown"),
                                    "output_complete": reaped && scripts_output_complete(&results),
                                }),
                                artifacts: Vec::new(),
                            };
                        }
                        if business_failed {
                            return ToolOutcome {
                                status: "completed".into(),
                                effect: eff,
                                result: json!({
                                    "business_success": false,
                                    "exit_code": parsed.exit_code,
                                    "signal": parsed.signal,
                                    "scripts": results,
                                    "network": {"execution":"ssh","isolated":!allow_network},
                                    "not_started": not_started_rows(ordinal + 1, total, "previous_business_failure"),
                                    "output_complete": scripts_output_complete(&results),
                                }),
                                artifacts: Vec::new(),
                            };
                        }
                        completed_effect = if read_only { "read" } else { "confirmed" };
                    }
                    Err(err) => {
                        let fallback = match rpc_error_code(&err).as_str() {
                            "timeout" | "plugin_disconnected" | "response_too_large" => "unknown",
                            _ => completed_effect,
                        };
                        let mut outcome = outcome_from_rpc_error(err, fallback);
                        let uncertain = outcome.effect == "unknown";
                        if outcome.effect == "none" {
                            outcome.effect = completed_effect.into();
                        }
                        if outcome.effect == "confirmed" {
                            outcome.status = "completed".into();
                        }
                        let code = outcome.result["code"]
                            .as_str()
                            .unwrap_or("remote_rpc_failed");
                        let first = if uncertain { ordinal + 1 } else { ordinal };
                        outcome.result["not_started"] = json!(not_started_rows(first, total, code));
                        outcome.result["business_success"] = json!(false);
                        outcome.result["output_complete"] =
                            json!(!uncertain && scripts_output_complete(&results));
                        outcome.result["scripts"] = results.into();
                        return outcome;
                    }
                }
            }

            ToolOutcome {
                status: "completed".into(),
                effect: completed_effect.into(),
                result: json!({
                    "business_success": true,
                    "scripts": results,
                    "output_complete": scripts_output_complete(&results),
                }),
                artifacts: Vec::new(),
            }
        }
        // Job IDs in model calls belong to the session, never the helper.
        // Only JobService may launch or inspect a managed job.
        RemoteAction::JobStart { .. } | RemoteAction::JobRead => ToolOutcome {
            status: "failed".into(),
            effect: "none".into(),
            result: json!({"code":"job_service_required","not_executed":true}),
            artifacts: Vec::new(),
        },
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    #[cfg(unix)]
    use crate::plugin_supervisor::PluginSupervisor;
    #[cfg(unix)]
    use crate::tools::ToolSettings;
    #[cfg(unix)]
    use crate::workspace_backend::BackendResolver;
    use pa_plugin_protocol::workspace::DEFAULT_JOB_TIMEOUT_MS;
    #[cfg(unix)]
    use std::sync::Arc;

    fn handshake(caps: &[&str]) -> HandshakeResult {
        HandshakeResult {
            backend_id: "ssh".into(),
            plugin_version: "0.1.0".into(),
            protocol: pa_plugin_protocol::ProtocolVersion { major: 1, minor: 0 },
            capabilities: caps.iter().map(|s| (*s).to_string()).collect(),
        }
    }

    #[test]
    fn remote_definitions_respect_capabilities_and_contain_zero_legacy_tools() {
        let full = remote_tool_definitions(
            &handshake(&["fs", "search", "exec", "job", "sandbox", "shell"]),
            DEFAULT_JOB_TIMEOUT_MS,
        );
        let names: Vec<&str> = full
            .iter()
            .filter_map(|d| d["function"]["name"].as_str())
            .collect();
        for expected in [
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
            "help",
        ] {
            assert!(names.contains(&expected), "missing {expected}");
        }
        for name in &names {
            assert!(
                !name.starts_with("ssh_") && !name.starts_with("root_"),
                "legacy tool: {name}"
            );
        }

        let fs_only =
            remote_tool_definitions(&handshake(&["fs", "search"]), DEFAULT_JOB_TIMEOUT_MS);
        let fs_names: Vec<&str> = fs_only
            .iter()
            .filter_map(|d| d["function"]["name"].as_str())
            .collect();
        assert!(fs_names.contains(&"file.read"));
        assert!(!fs_names.contains(&"command.execute"));
        assert!(!fs_names.contains(&"job.start"));
        assert!(fs_names.contains(&"job.read"));
        let offline = prepare_remote_tool(
            &handshake(&[]),
            &WorkspaceLocation::ssh("dev-box", "/srv/app").unwrap(),
            Uuid::new_v4(),
            "job.read",
            json!({"job_id":Uuid::new_v4(),"after_seq":9,"timeout_ms":1200}),
            PermissionMode::ReadOnly,
            DEFAULT_JOB_TIMEOUT_MS,
        )
        .unwrap();
        assert!(!offline.mutating);
        assert_eq!(offline.arguments["after_seq"], 9);
    }

    #[test]
    fn single_remote_command_preserves_batch_boundary_and_network_approval() {
        let hs = handshake(&["exec", "sandbox"]);
        let location = WorkspaceLocation::ssh("dev-box", "/srv/app").unwrap();
        let id = Uuid::new_v4();
        let prepare = |args| {
            prepare_remote_tool(
                &hs,
                &location,
                id,
                "command.execute",
                args,
                PermissionMode::WorkspaceWrite,
                DEFAULT_JOB_TIMEOUT_MS,
            )
        };
        let single = json!({"executor":"bash","args":["-lc","echo ok"],"cwd":"src","env":{}});
        let mut direct = single.clone();
        direct["timeout_ms"] = json!(12000);
        direct["escalate"] = json!("network");
        assert_eq!(
            prepare(direct.clone()).unwrap_err().code,
            "escalation_justification_required"
        );
        direct["justification"] = json!("Fetch dependencies");
        let plan = prepare(direct).unwrap();
        let batch = json!({"scripts":[single],"timeout_ms":12000,"escalate":"network","justification":"Fetch dependencies"});
        let previous = prepare(batch.clone()).unwrap();
        assert_eq!(plan.arguments, batch);
        assert_eq!(plan.digest, previous.digest);
        assert_eq!(plan.command_cwds, ["/srv/app/src"]);
        assert_eq!(plan.command_network_access, [true]);
        assert_eq!(plan.risk, Risk::Manual);
        for field in ["executor", "args", "cwd", "env"] {
            let mut mixed = batch.clone();
            mixed[field] = single[field].clone();
            assert_eq!(prepare(mixed).unwrap_err().code, "invalid_arguments");
        }
    }

    #[test]
    fn remote_preview_guidance_matches_the_network_approval_boundary() {
        let hs = handshake(&["exec", "job", "sandbox"]);
        let tools = crate::runtime::wire_definitions_with_version(
            remote_tool_definitions(&hs, DEFAULT_JOB_TIMEOUT_MS),
            crate::runtime::tool_description::Version::OptionalV2,
        );
        let index = crate::tools::help_index(&tools);
        let guidance = index["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|card| card["name"] == "job_start")
            .unwrap()["description"]
            .as_str()
            .unwrap();
        for term in [
            "browser preview",
            "127.0.0.1",
            "private loopback",
            "escalate=\"network\"",
            "justification",
        ] {
            assert!(guidance.contains(term), "{term}");
        }
        let location = WorkspaceLocation::ssh("dev-box", "/srv/app").unwrap();
        let prepare = |args| {
            prepare_remote_tool(
                &hs,
                &location,
                Uuid::new_v4(),
                "job.start",
                args,
                PermissionMode::WorkspaceWrite,
                DEFAULT_JOB_TIMEOUT_MS,
            )
        };
        let mut args = json!({"scripts":[{"executor":"bash","args":["-lc","python3 -m http.server 18080 --bind 127.0.0.1"]}]});
        let isolated = prepare(args.clone()).unwrap();
        assert_eq!(isolated.command_network_access, vec![false]);
        args["escalate"] = json!("network");
        assert_eq!(
            prepare(args.clone()).unwrap_err().code,
            "escalation_justification_required"
        );
        args["justification"] = json!("Let the browser preview the service on port 18080");
        let approved = prepare(args).unwrap();
        assert_eq!(approved.command_network_access, vec![true]);
        assert_eq!(approved.risk, Risk::Manual);
    }

    #[test]
    fn remote_job_approval_freezes_the_earlier_execution_limit() {
        let loc = WorkspaceLocation::ssh("dev-box", "/srv/app").unwrap();
        let hs = handshake(&["exec", "job", "sandbox"]);
        let call_id = Uuid::new_v4();
        let prepare = |top: Option<u64>, item: Option<u64>, default| {
            let mut args = json!({"scripts":[{"executor":"sh","args":["-c","true"]}]});
            if let Some(timeout) = top {
                args["timeout_ms"] = json!(timeout);
            }
            if let Some(timeout) = item {
                args["scripts"][0]["timeout_ms"] = json!(timeout);
            }
            prepare_remote_tool(
                &hs,
                &loc,
                call_id,
                "job.start",
                args,
                PermissionMode::ReadOnly,
                default,
            )
        };
        for (top, item, expected) in [
            (None, None, 42_123),
            (None, Some(90_000), 42_123),
            (Some(1), Some(200), 1),
            (Some(200), Some(1), 1),
            (Some(MAX_JOB_TIMEOUT_MS), None, MAX_JOB_TIMEOUT_MS),
        ] {
            let plan = prepare(top, item, 42_123).unwrap();
            let RemoteAction::JobStart { script, .. } = plan.action else {
                panic!()
            };
            assert_eq!(script.timeout_ms, expected);
            assert!(plan.summary.contains(&format!("timeout {expected} ms")));
        }
        for invalid in [0, MAX_JOB_TIMEOUT_MS + 1] {
            assert_eq!(
                prepare(None, Some(invalid), 42_123).unwrap_err().code,
                "invalid_item_timeout"
            );
            assert_eq!(
                prepare(Some(invalid), None, 42_123).unwrap_err().code,
                "invalid_batch"
            );
        }
        assert_ne!(
            prepare(None, None, 42_123).unwrap().digest,
            prepare(None, None, 30_000).unwrap().digest
        );
    }

    #[test]
    fn prepare_remote_tool_enforces_strict_validation_and_capability_gates() {
        let loc = WorkspaceLocation::ssh("dev-box", "/srv/app").unwrap();
        let hs = handshake(&["fs", "search", "exec", "job", "sandbox"]);
        let call_id = Uuid::new_v4();

        // Reject traversal
        let err = prepare_remote_tool(
            &hs,
            &loc,
            call_id,
            "file.read",
            json!({"path": "../etc/passwd"}),
            PermissionMode::WorkspaceWrite,
            DEFAULT_JOB_TIMEOUT_MS,
        )
        .unwrap_err();
        assert_eq!(err.code, "invalid_path");

        // Reject create_new + expected_sha256
        let err = prepare_remote_tool(
            &hs,
            &loc,
            call_id,
            "file.write",
            json!({
                "path": "a.txt",
                "content": "hi",
                "create_new": true,
                "expected_sha256": "0".repeat(64)
            }),
            PermissionMode::WorkspaceWrite,
            DEFAULT_JOB_TIMEOUT_MS,
        )
        .unwrap_err();
        assert_eq!(err.code, "create_with_version");

        // Reject unsafe env vars
        for bad_env in ["LD_PRELOAD", "PATH", "GIT_CONFIG_NOSYSTEM", "BASH_ENV"] {
            let err = prepare_remote_tool(
                &hs,
                &loc,
                call_id,
                "command.execute",
                json!({
                    "description": "test",
                    "scripts": [{"executor": "sh", "args": ["-c", "true"], "env": {bad_env: "1"}}]
                }),
                PermissionMode::WorkspaceWrite,
                DEFAULT_JOB_TIMEOUT_MS,
            )
            .unwrap_err();
            assert_eq!(err.code, "invalid_environment", "must reject {bad_env}");
        }

        // job.start rejects multiple scripts
        let err = prepare_remote_tool(
            &hs,
            &loc,
            call_id,
            "job.start",
            json!({
                "description": "two scripts",
                "scripts": [
                    {"executor": "sh", "args": ["-c", "echo 1"]},
                    {"executor": "sh", "args": ["-c", "echo 2"]}
                ]
            }),
            PermissionMode::WorkspaceWrite,
            DEFAULT_JOB_TIMEOUT_MS,
        )
        .unwrap_err();
        assert_eq!(err.code, "remote_job_single_script_only");

        // Decoupled timeout budgets: command.execute up to 300s, job.start up to 1800s.
        assert!(
            prepare_remote_tool(
                &hs,
                &loc,
                call_id,
                "command.execute",
                json!({"description": "long build", "timeout_ms": 120_000, "scripts": [{"executor": "sh", "args": ["-c", "true"]}]}),
                PermissionMode::WorkspaceWrite,
                DEFAULT_JOB_TIMEOUT_MS,
            )
            .is_ok()
        );
        let err = prepare_remote_tool(
            &hs,
            &loc,
            call_id,
            "command.execute",
            json!({"description": "too long", "timeout_ms": 300_001, "scripts": [{"executor": "sh", "args": ["-c", "true"]}]}),
            PermissionMode::WorkspaceWrite,
            DEFAULT_JOB_TIMEOUT_MS,
        )
        .unwrap_err();
        assert_eq!(err.code, "invalid_batch");
        assert!(
            prepare_remote_tool(
                &hs,
                &loc,
                call_id,
                "job.start",
                json!({"description": "bg build", "timeout_ms": 1_200_000, "scripts": [{"executor": "sh", "args": ["-c", "true"]}]}),
                PermissionMode::WorkspaceWrite,
                DEFAULT_JOB_TIMEOUT_MS,
            )
            .is_ok()
        );
        let err = prepare_remote_tool(
            &hs,
            &loc,
            call_id,
            "job.start",
            json!({"description": "too long bg", "timeout_ms": 1_800_001, "scripts": [{"executor": "sh", "args": ["-c", "true"]}]}),
            PermissionMode::WorkspaceWrite,
            DEFAULT_JOB_TIMEOUT_MS,
        )
        .unwrap_err();
        assert_eq!(err.code, "invalid_batch");

        // Missing exec capability fails closed
        let fs_only = handshake(&["fs", "search"]);
        let err = prepare_remote_tool(
            &fs_only,
            &loc,
            call_id,
            "command.execute",
            json!({
                "description": "echo",
                "scripts": [{"executor": "echo", "args": ["hi"]}]
            }),
            PermissionMode::WorkspaceWrite,
            DEFAULT_JOB_TIMEOUT_MS,
        )
        .unwrap_err();
        assert_eq!(err.code, "remote_exec_unavailable");
    }

    #[cfg(unix)]
    pub(crate) async fn mock_remote_backend(
        temp: &tempfile::TempDir,
    ) -> (
        Arc<dyn crate::workspace_backend::WorkspaceBackend>,
        Arc<PluginSupervisor>,
    ) {
        let data_dir = temp.path().join("data");
        let plugins_dir = temp.path().join("plugins");
        let ssh_dir = plugins_dir.join("ssh");
        std::fs::create_dir_all(&ssh_dir).unwrap();

        let mock_py = ssh_dir.join("mock-ssh-tools.py");
        std::fs::write(
            &mock_py,
            r#"#!/usr/bin/env python3
import base64, hashlib, json, sys, time, uuid

files = {"hello.txt": b"alpha\nbeta\ngamma\n"}
jobs = {}
cancelled_execs = []

def sha(b):
    return hashlib.sha256(b).hexdigest()

def reply(rid, result=None, error=None):
    obj = {"jsonrpc": "2.0", "id": rid}
    if error is not None:
        obj["error"] = error
    else:
        obj["result"] = result
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

for raw in sys.stdin:
    req = json.loads(raw)
    rid = req.get("id")
    method = req.get("method")
    env = req.get("params") or {}
    p = env.get("params", env)

    if method == "workspace.handshake":
        reply(rid, {
            "backend_id": "ssh",
            "plugin_version": "0.1.0",
            "protocol": {"major": 1, "minor": 0},
            "capabilities": ["fs", "search", "exec", "job", "sandbox", "shell"],
        })
    elif method == "fs.list":
        entries = [
            {"name": k, "path": k, "kind": "file", "bytes": len(v), "symlink": False}
            for k, v in sorted(files.items())
        ]
        reply(rid, {
            "path": p.get("path") or ".",
            "entries": entries,
            "offset": 0,
            "next_offset": len(entries),
            "truncated": False,
            "total_seen": len(entries),
        })
    elif method == "fs.read_text":
        path = p["path"]
        if path not in files:
            reply(rid, error={"code": -32004, "message": "not found", "data": {"code": "not_found", "effect": "none"}})
            continue
        data = files[path]
        s = p["selection"]
        part = {"kind": s["kind"]}
        lines = data.splitlines(True)
        if s["kind"] == "lines":
            part.update(start_line=s["start"],end_line=min(len(lines),s["end"]),truncated=False,
                        content=b"".join(lines[s["start"]-1:s["end"]]).decode())
        elif s["kind"] == "bytes":
            off = s["offset"]
            end = min(off+s["limit"],len(data))
            part.update(offset=off,next_offset=end,truncated=end<len(data),content=data[off:end].decode())
        elif s["kind"] == "edit":
            part.update(base64=base64.b64encode(data).decode())
        reply(rid, {"bytes":len(data),"lines":len(lines),"sha256":sha(data),"slice":part})
    elif method == "fs.write":
        path = p["path"]
        if path == "disconnect.txt":
            reply(rid, error={"code": -32010, "message": "lost ssh", "data": {"code": "remote_effect_unknown", "effect": "unknown"}})
            continue
        data = p["content"].encode()
        created = path not in files
        if p.get("create") and not created:
            reply(rid, error={"code": -32009, "message": "exists", "data": {"code": "already_exists", "effect": "none"}})
            continue
        exp = p.get("expected_sha256")
        if exp is not None and (created or sha(files[path]) != exp):
            reply(rid, error={"code": -32009, "message": "conflict", "data": {"code": "version_conflict", "effect": "none"}})
            continue
        files[path] = data
        reply(rid, {
            "path": path,
            "bytes": len(data),
            "sha256": sha(data),
            "created": created,
            "effect": "applied",
        })
    elif method == "fs.glob":
        matches = [{"path": k, "kind": "file", "bytes": len(v)} for k, v in sorted(files.items())]
        matches.insert(0, {"path":"archive.txt", "kind":"dir", "bytes":0})
        if p["pattern"] == "*":
            matches = [{"path":f"a{i:03d}.txt", "kind":"file", "bytes":0} for i in range(256)]
            matches.append({"path":"z", "kind":"dir", "bytes":0})
        page = p["page"]
        kind = "dir" if page["kind"] == "directory" else "file"
        matches = [m for m in matches if m["kind"] == kind]
        end = page["offset"] + p["limit"]
        reply(rid, {"path": ".", "pattern": p["pattern"], "matches": matches[page["offset"]:end], "has_more": end < len(matches), "truncated": False})
    elif method == "fs.search":
        q = p["query"]
        excludes = set(p.get("exclude_globs") or [])
        ctx = int(p.get("context_lines") or 0)
        matches = []
        for k, v in sorted(files.items()):
            if k in excludes:
                continue
            lines = v.decode().splitlines()
            for idx, line in enumerate(lines):
                if q in line:
                    entry = {"path": k, "line": idx + 1, "column": line.index(q)+1, "text": line}
                    if ctx > 0:
                        entry["context_before"] = lines[max(0, idx - ctx):idx]
                        entry["context_after"] = lines[idx + 1:idx + 1 + ctx]
                    matches.append(entry)
        page = p["page"]
        offset, limit, mode = page["offset"], p["limit"], page["output"]
        rows = matches
        if mode != "matches":
            counts = {}
            for m in matches:
                counts[m["path"]] = counts.get(m["path"], 0) + 1
            rows = [{"path": k, "count": n} for k, n in counts.items()]
        info = {"has_more": offset + limit < len(rows)}
        if mode == "count":
            info["total_matches"] = len(matches)
        if mode != "matches":
            info["files"] = rows[offset:offset+limit]
        reply(rid, {"path": ".", "query": q, "engine": "builtin", "matches": matches[offset:offset+limit] if mode == "matches" else [], "page": info, "truncated": False})
    elif method == "proc.exec":
        prog = p["program"]
        if prog in ("delayed-receipt", "timed-out"):
            # The remote deadline applies to execution, not delivery of the receipt.
            time.sleep(p["timeout_ms"] / 1000 + 0.075)
            expired = prog == "timed-out"
            reply(rid, {"exec_id": p["exec_id"], "exit_code": None if expired else 0,
                "signal": 9 if expired else None, "timed_out": expired, "cancelled": False,
                "stdout": "last output", "stderr": "", "stdout_truncated": False,
                "stderr_truncated": False, "duration_ms": p["timeout_ms"] if expired else 10,
                "sandbox": "bwrap", "effect": "none" if p["read_only"] else "applied"})
            continue
        if prog in ("exit-nonzero", "clipped-success", "clipped-failure"):
            reply(rid, {
                "exec_id": p.get("exec_id") or "e-nz",
                "exit_code": 0 if prog == "clipped-success" else 7,
                "signal": None,
                "timed_out": False,
                "cancelled": False,
                "stdout": "failing test\n",
                "stderr": "",
                "stdout_truncated": prog == "clipped-success",
                "stderr_truncated": prog == "clipped-failure",
                "duration_ms": 3,
                "sandbox": "bwrap",
                "effect": "applied",
            })
            continue
        if prog == "no-bwrap":
            reply(rid, error={"code": -32010, "message": "bwrap missing", "data": {"code": "bwrap_required", "effect": "none"}})
            continue
        if prog == "hang-cancel":
            time.sleep(5)
            reply(rid, {"exec_id": p.get("exec_id") or "e", "exit_code": None, "signal": 9, "timed_out": False, "cancelled": True, "stdout": "", "stderr": "", "stdout_truncated": False, "stderr_truncated": False, "duration_ms": 100, "sandbox": "bwrap", "effect": "unknown"})
            continue
        if prog == "lost-reply":
            reply(rid, error={"code": -32010, "message": "RPC timeout", "data": {"code": "timeout"}})
            continue
        if prog == "oversized-reply":
            reply(rid, error={"code": -32041, "message": "helper response exceeds frame limit"})
            continue
        if prog == "drop-mid":
            reply(rid, error={"code": -32010, "message": "dropped", "data": {"code": "remote_effect_unknown", "effect": "unknown"}})
            continue
        reply(rid, {
            "exec_id": p.get("exec_id") or "e1",
            "exit_code": 0,
            "signal": None,
            "timed_out": False,
            "cancelled": False,
            "stdout": "ran:" + prog + (" ro" if p.get("read_only") else " rw") + "\n",
            "stderr": "",
            "stdout_truncated": False,
            "stderr_truncated": False,
            "duration_ms": 4,
            "sandbox": "bwrap",
            "effect": "applied",
        })
    elif method == "proc.cancel":
        cancelled_execs.append(p["exec_id"])
        reply(rid, {"exec_id": p["exec_id"], "cancelled": True})
    elif method == "job.start":
        jid = str(uuid.uuid4())
        if p["program"].startswith("managed-"):
            assert p["timeout_ms"] == 42123 and not p["allow_network"]
            assert p["program"] != "managed-must-not-start"
            if p["program"] == "managed-start-lost":
                reply(rid, error={"code":-32010,"message":"start reply lost","data":{"code":"remote_effect_unknown","effect":"unknown"}})
                continue
            jobs[jid] = {"program": p["program"], "reads": 0}
        elif p["program"] == "timed-out":
            assert p["timeout_ms"] == 150 and p["allow_network"] and not p["read_only"]
            jobs[jid] = {"state": "failed", "reason": "timeout", "exit_code": None, "output": "partial\n"}
        else:
            assert p["timeout_ms"] == 42123 and not p["allow_network"]
            jobs[jid] = {"state": "exited", "exit_code": 0, "output": "job-done\n"}
        reply(rid, {"job_id": jid, "state": "running", "sandbox": "bwrap", "effect": "applied"})
    elif method == "job.cancel":
        jid = p["job_id"]
        j = jobs[jid]
        assert j["program"] in ("managed-cancel","managed-hang") and not j.get("cancelled")
        j["cancelled"] = True
        reply(rid, {"job_id":jid, "cancelled":True, "state":"running"})
    elif method == "job.read":
        jid = p["job_id"]
        j = jobs[jid]
        off = p.get("offset", 0)
        program = j.get("program", "")
        if program:
            j["reads"] += 1
            assert program == "managed-hang" or j["reads"] <= 3
            state, out, more, lossy, exit_code = "exited", "", False, False, 0
            if program == "managed-pages":
                if j["reads"] == 1:
                    assert off == 0
                    # Terminal jobs can still have more output in their ring.
                    out, more = "a"*8191 + "\u4e2d", True
                else:
                    assert off == 8194
                    out = "done"
            elif program == "managed-cancel":
                if j["reads"] == 1:
                    state, out, exit_code = "running", "started", None
                else:
                    assert off == 7 and j.get("cancelled")
                    state, out, exit_code = "cancelled", "last", None
            elif program == "managed-lost":
                reply(rid, error={"code":-32004,"message":"gone","data":{"code":"job_not_found","effect":"none"}})
                continue
            elif program == "managed-limit":
                if j["reads"] == 1:
                    state, out, exit_code = "running", "a"*65536, None
                else:
                    assert off == 65536
                    out = "over budget"
            elif program == "managed-lossy":
                off, out, lossy, exit_code = 99, "partial", True, 1
            elif program in ("managed-quiet","managed-wake"):
                if j["reads"] == 1:
                    state, exit_code = "running", None
                elif program == "managed-wake":
                    out = "job-done\n"
            elif program == "managed-timeout":
                state, out, exit_code = "failed", "partial\n", None
            elif program == "managed-hang":
                state = "cancelled" if j.get("cancelled") else "running"
                exit_code, out = None, "started"[off:]
            else:
                assert False
            reply(rid, {"job_id":jid,"state":state,"exit_code":exit_code,"signal":None,
                        "reason":"timeout" if program=="managed-timeout" else None,
                        "output":out,"offset":off,"next_offset":off+len(out.encode()),"has_more":more,"lossy":lossy})
            continue
        out = j["output"][off:]
        reply(rid, {
            "job_id": jid,
            "state": j["state"],
            "reason": j.get("reason"),
            "exit_code": j["exit_code"],
            "signal": None,
            "offset": off,
            "next_offset": off + len(out),
            "lossy": False,
            "output": out,
            "has_more": False,
        })
    else:
        reply(rid, error={"code": -32601, "message": "unknown"})
"#,
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&mock_py, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        std::fs::write(
            ssh_dir.join("plugin.json"),
            json!({
                "id": "ssh",
                "name": "ssh",
                "title": "Mock SSH",
                "version": "0.1.0",
                "kind": "workspace",
                "lifecycle": "daemon",
                "autostart": false,
                "restart_policy": "never",
                "description": "mock ssh",
                "platform": ["linux"],
                "command": "mock-ssh-tools.py",
                "args": [],
                "env_allowlist": ["PATH"],
                "capabilities": ["workspace.handshake"],
                "provides": {
                    "display_aware": false,
                    "media_types": [],
                    "tools": [],
                    "providers": [],
                    "workspace": {
                        "id": "ssh",
                        "protocol_version": 1,
                        "capabilities": ["fs", "search", "exec", "job", "sandbox", "shell"]
                    }
                }
            })
            .to_string(),
        )
        .unwrap();

        let registry = Arc::new(crate::plugin_registry::PluginRegistry::new(data_dir));
        let _ = registry.ensure_preset_plugins(Some(&plugins_dir));
        let supervisor = PluginSupervisor::new(registry);

        let loc = WorkspaceLocation::ssh("dev-box", "/srv/app").unwrap();
        let settings = ToolSettings {
            timeout_ms: 42_123,
            max_output_bytes: 65_536,
            ..Default::default()
        };
        let backend = BackendResolver::resolve_with_plugins(&loc, settings, &supervisor)
            .await
            .unwrap();
        (backend, supervisor)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn execute_remote_tools_end_to_end_via_workspace_plugin() {
        let temp = tempfile::tempdir().unwrap();
        let (backend, supervisor) = mock_remote_backend(&temp).await;
        let defs = backend.definitions();
        let declared_timeout = |name: &str| {
            let def = defs
                .iter()
                .find(|tool| tool["function"]["name"] == name)
                .unwrap();
            def["function"]["parameters"]["properties"]["timeout_ms"]["default"]
                .as_u64()
                .unwrap()
        };
        assert_eq!(declared_timeout("job.start"), 42_123);
        assert_eq!(declared_timeout("command.execute"), DEFAULT_TIMEOUT_MS);

        let run_tool = |name: &str, args: Value, mode: PermissionMode| {
            let backend = Arc::clone(&backend);
            let name = name.to_string();
            async move {
                let plan = backend
                    .prepare_remote_tool(Uuid::new_v4(), &name, args, mode)
                    .unwrap()
                    .unwrap();
                backend
                    .execute_remote_tool(
                        plan,
                        CancellationToken::new(),
                        Box::new(|| Ok(())),
                        Instant::now() + Duration::from_secs(30),
                    )
                    .unwrap()
                    .await
            }
        };

        // 1. file.read line slice & metadata_only
        let meta = run_tool(
            "file.read",
            json!({"path": "hello.txt", "metadata_only": true}),
            PermissionMode::WorkspaceWrite,
        )
        .await;
        assert_eq!(meta.status, "completed");
        assert_eq!(meta.result["lines"], 3);
        let sha = meta.result["sha256"].as_str().unwrap().to_string();

        let lines = run_tool(
            "file.read",
            json!({"path": "hello.txt", "start_line": 2, "end_line": 2}),
            PermissionMode::WorkspaceWrite,
        )
        .await;
        assert_eq!(lines.result["content"], "beta\n");
        assert_eq!(lines.result["sha256"], sha);
        let bytes = run_tool(
            "file.read",
            json!({"path":"hello.txt","offset":6,"limit":4}),
            PermissionMode::ReadOnly,
        )
        .await;
        assert_eq!(bytes.result["content"], "beta");
        assert_eq!(bytes.result["next_offset"], 10);
        assert_eq!(bytes.result["sha256"], sha);

        // A prior edit can introduce overlapping matches. Never publish a partial batch.
        let overlap = run_tool(
            "file.edit",
            json!({"path":"hello.txt","expected_sha256":sha,
                "edits":[{"old":"beta","new":"aaa"},{"old":"aa","new":"x"}]}),
            PermissionMode::WorkspaceWrite,
        )
        .await;
        assert_eq!(overlap.effect, "none");
        assert_eq!(overlap.result["code"], "match_not_unique");
        assert_eq!(overlap.result["edit_index"], 1);
        assert_eq!(overlap.result["hint"], crate::tools::EDIT_MATCH_HINT);

        // 2. file.edit exact single match + CAS conflict
        let edited = run_tool(
            "file.edit",
            json!({
                "path": "hello.txt",
                "expected_sha256": sha,
                "edits": [{"old": "beta", "new": "BETA"}]
            }),
            PermissionMode::WorkspaceWrite,
        )
        .await;
        assert_eq!(edited.status, "completed");
        assert_eq!(edited.effect, "confirmed");

        let stale_edit = run_tool(
            "file.edit",
            json!({
                "path": "hello.txt",
                "expected_sha256": sha,
                "edits": [{"old": "alpha", "new": "ALPHA"}]
            }),
            PermissionMode::WorkspaceWrite,
        )
        .await;
        assert_eq!(stale_edit.status, "failed");
        assert_eq!(stale_edit.effect, "none");
        assert_eq!(stale_edit.result["code"], "version_conflict");
        assert_eq!(stale_edit.result["hint"], crate::tools::FILE_CONFLICT_HINT);

        // 3. file.write create_new & mid-write disconnect unknown effect
        let created = run_tool(
            "file.write",
            json!({"path": "new.txt", "content": "BETA needle\n", "create_new": true}),
            PermissionMode::WorkspaceWrite,
        )
        .await;
        assert_eq!(created.status, "completed");
        assert_eq!(created.effect, "confirmed");

        let stale_write = run_tool(
            "file.write",
            json!({"path":"hello.txt","content":"stale","expected_sha256":sha}),
            PermissionMode::WorkspaceWrite,
        )
        .await;
        assert_eq!(stale_write.effect, "none");
        assert_eq!(stale_write.result["hint"], crate::tools::FILE_CONFLICT_HINT);

        let unknown_write = run_tool(
            "file.write",
            json!({"path": "disconnect.txt", "content": "x", "create_new": true}),
            PermissionMode::WorkspaceWrite,
        )
        .await;
        assert_eq!(unknown_write.status, "failed");
        assert_eq!(unknown_write.effect, "unknown");
        assert_eq!(unknown_write.result["code"], "remote_effect_unknown");

        for (offset, more) in [(0, true), (1, false), (2, false)] {
            let page = run_tool(
                "file.glob",
                json!({"pattern":"*.txt","offset":offset,"limit":1}),
                PermissionMode::WorkspaceWrite,
            )
            .await;
            assert_eq!(page.status, "completed");
            assert_eq!(page.result["has_more"], more);
            assert_eq!(page.result["next_offset"], json!(more.then_some(1)));
            assert_eq!(page.result["truncated"], false);
            assert_eq!(
                page.result["entries"].as_array().unwrap().len(),
                usize::from(offset < 2)
            );
        }
        let dirs = run_tool(
            "file.glob",
            json!({"pattern":"*.txt","kind":"directory","limit":1}),
            PermissionMode::WorkspaceWrite,
        )
        .await;
        assert_eq!(dirs.result["entries"][0]["path"], "archive.txt");
        assert_eq!(dirs.result["entries"][0]["kind"], "directory");
        assert_eq!(dirs.result["kind"], "directory");
        assert_eq!(dirs.result["limit"], 1);
        assert_eq!(dirs.result["has_more"], false);
        assert!(dirs.result["next_offset"].is_null());
        let late_dir = run_tool(
            "file.glob",
            json!({"pattern":"*","kind":"directory","limit":64}),
            PermissionMode::WorkspaceWrite,
        )
        .await;
        assert_eq!(late_dir.result["entries"][0]["path"], "z");

        // 4. file.search with exclude_globs, count output (v2 schema), and context_lines
        let searched = run_tool(
            "file.search",
            json!({"query": "BETA", "exclude_globs": ["new.txt"], "output": "count"}),
            PermissionMode::WorkspaceWrite,
        )
        .await;
        assert_eq!(searched.status, "completed");
        assert_eq!(
            searched.result["files"],
            json!([{"path": "hello.txt", "count": 1}])
        );
        assert_eq!(searched.result["total_matches"], 1);
        assert_eq!(searched.result["has_more"], false);
        assert!(searched.result["next_offset"].is_null());

        let with_ctx = run_tool(
            "file.search",
            json!({"query": "BETA", "exclude_globs": ["new.txt"], "context_lines": 1}),
            PermissionMode::WorkspaceWrite,
        )
        .await;
        assert_eq!(with_ctx.status, "completed");
        assert_eq!(
            with_ctx.result["matches"][0]["context_before"],
            json!(["alpha"])
        );
        assert_eq!(
            with_ctx.result["matches"][0]["context_after"],
            json!(["gamma"])
        );

        for (path, text) in [
            ("a.txt", "hit hit\n".repeat(250)),
            ("b.txt", "hit\n".repeat(5)),
            ("c.txt", "hit\n".repeat(3)),
        ] {
            let written = run_tool(
                "file.write",
                json!({"path":path,"content":text,"create_new":true}),
                PermissionMode::WorkspaceWrite,
            )
            .await;
            assert_eq!(written.status, "completed");
        }
        for mode in ["files", "count"] {
            for offset in [0, 2, 3] {
                let result = run_tool(
                    "file.search",
                    json!({"query":"hit","output":mode,"offset":offset,"limit":2}),
                    PermissionMode::WorkspaceWrite,
                )
                .await
                .result;
                assert_eq!(result["has_more"], offset == 0);
                assert_eq!(result["next_offset"], json!((offset == 0).then_some(2)));
                assert_eq!(result["truncated"], false);
                let expected = if mode == "files" {
                    json!(["a.txt", "b.txt", "c.txt"])
                } else {
                    assert_eq!(result["total_matches"], 258);
                    json!([{"path":"a.txt","count":250},{"path":"b.txt","count":5},{"path":"c.txt","count":3}])
                };
                assert_eq!(
                    result["files"],
                    json!(&expected.as_array().unwrap()[offset..(offset + 2).min(3)])
                );
            }
        }
        let line_page = run_tool(
            "file.search",
            json!({"query":"hit","limit":2,"offset":249}),
            PermissionMode::WorkspaceWrite,
        )
        .await
        .result;
        assert_eq!(line_page["matches"][0]["line"], 250);
        assert_eq!(line_page["matches"][1]["path"], "b.txt");
        assert_eq!(line_page["next_offset"], 251);
        assert_eq!(line_page["truncated"], false);

        // 4b. F7-2 approval inspection plan fields + F7-4 non-zero exit status=completed
        let cmd_plan = backend
            .prepare_remote_tool(
                Uuid::new_v4(),
                "command.execute",
                json!({"description": "failing check", "scripts": [{"executor": "exit-nonzero", "args": [], "cwd": "sub"}]}),
                PermissionMode::ReadOnly,
            )
            .unwrap()
            .unwrap();
        assert_eq!(cmd_plan.command_cwds, vec!["/srv/app/sub"]);
        assert_eq!(
            cmd_plan.command_execution_boundaries,
            vec!["bubblewrap_read_only_workspace"]
        );
        let nz = run_tool(
            "command.execute",
            json!({"description": "failing check", "scripts": [{"executor": "exit-nonzero", "args": []}]}),
            PermissionMode::WorkspaceWrite,
        )
        .await;
        assert_eq!(nz.status, "completed");
        assert_eq!(nz.result["business_success"], false);
        assert_eq!(nz.result["exit_code"], 7);
        assert_eq!(
            nz.result["network"],
            json!({"execution":"ssh","isolated":true})
        );
        assert_eq!(nz.result["output_complete"], true);
        for (executor, success) in [("clipped-success", true), ("clipped-failure", false)] {
            let out = run_tool(
                "command.execute",
                json!({"description": "bounded log", "scripts": [
                    {"executor": executor, "args": []}, {"executor":"echo","args":[]}
                ]}),
                PermissionMode::WorkspaceWrite,
            )
            .await;
            assert_eq!(out.status, "completed");
            assert_eq!(out.effect, "confirmed");
            assert_eq!(out.result["business_success"], success);
            assert_eq!(out.result["output_complete"], false);
            assert_eq!(out.result["scripts"][0]["reaped"], true);
            if success {
                assert_eq!(out.result["scripts"][1]["exit_code"], 0);
                assert!(out.result.get("network").is_none());
            } else {
                assert_eq!(out.result["exit_code"], 7);
                assert_eq!(out.result["not_started"][0]["ordinal"], 1);
            }
        }

        let delayed = run_tool(
            "command.execute",
            json!({"description":"finished", "timeout_ms":150, "scripts":[{"executor":"delayed-receipt","args":[]}]}),
            PermissionMode::WorkspaceWrite,
        ).await;
        assert_eq!(delayed.status, "completed");
        assert_eq!(delayed.effect, "confirmed");
        assert_eq!(delayed.result["scripts"][0]["stdout"], "last output");

        for (mode, effect) in [
            (PermissionMode::WorkspaceWrite, "unknown"),
            (PermissionMode::ReadOnly, "none"),
        ] {
            let expired = run_tool(
                "command.execute",
                json!({"description":"deadline", "timeout_ms":150, "scripts":[{"executor":"timed-out","args":[]}]}),
                mode,
            ).await;
            assert_eq!(expired.status, "failed");
            assert_eq!(expired.effect, effect);
            assert_eq!(expired.result["scripts"][0]["timed_out"], true);
            assert_eq!(expired.result["scripts"][0]["reaped"], true);
            assert_eq!(expired.result["scripts"][0]["stdout"], "last output");
        }

        let network = run_tool(
            "command.execute",
            json!({"description":"network", "timeout_ms":150, "escalate":"network",
                "justification":"query test service", "scripts":[{"executor":"timed-out","args":[]}]}),
            PermissionMode::ReadOnly,
        ).await;
        assert_eq!(network.effect, "unknown");

        let between = run_tool(
            "command.execute",
            json!({"description":"between scripts", "timeout_ms":150, "scripts":[
                {"executor":"delayed-receipt","args":[]},{"executor":"drop-mid","args":[]}]}),
            PermissionMode::WorkspaceWrite,
        )
        .await;
        assert_eq!(between.result["code"], "timeout");
        assert_eq!(between.status, "completed");
        assert_eq!(between.result["business_success"], false);
        assert_eq!(between.effect, "confirmed");
        assert_eq!(between.result["scripts"].as_array().unwrap().len(), 1);
        assert_eq!(between.result["not_started"][0]["ordinal"], 1);

        // 5. command.execute rw/ro, bwrap_required, and mid-exec unknown effect
        let cmd_ro = run_tool(
            "command.execute",
            json!({"description": "check", "executor": "echo", "args": ["ok"]}),
            PermissionMode::ReadOnly,
        )
        .await;
        assert_eq!(cmd_ro.status, "completed");
        assert_eq!(cmd_ro.effect, "read");
        assert_eq!(cmd_ro.result["scripts"][0]["stdout"], "ran:echo ro\n");

        let no_bwrap = run_tool(
            "command.execute",
            json!({"description": "no bwrap", "scripts": [{"executor": "no-bwrap", "args": []}]}),
            PermissionMode::WorkspaceWrite,
        )
        .await;
        assert_eq!(no_bwrap.status, "failed");
        assert_eq!(no_bwrap.effect, "none");
        assert_eq!(no_bwrap.result["code"], "bwrap_required");

        let partial = run_tool(
            "command.execute",
            json!({"description":"partial", "scripts":[
                {"executor":"echo","args":[]},{"executor":"no-bwrap","args":[]}]}),
            PermissionMode::WorkspaceWrite,
        )
        .await;
        assert_eq!(partial.status, "completed");
        assert_eq!(partial.effect, "confirmed");
        assert_eq!(partial.result["business_success"], false);
        assert_eq!(partial.result["code"], "bwrap_required");

        let lost = run_tool(
            "command.execute",
            json!({"description":"lost", "scripts":[{"executor":"lost-reply","args":[]}]}),
            PermissionMode::WorkspaceWrite,
        )
        .await;
        assert_eq!(lost.effect, "unknown");

        let oversized = run_tool(
            "command.execute",
            json!({"description":"old helper", "scripts":[
                {"executor":"oversized-reply","args":[]}, {"executor":"echo","args":[]}]}),
            PermissionMode::WorkspaceWrite,
        )
        .await;
        assert_eq!(oversized.effect, "unknown");
        assert_eq!(oversized.result["code"], "response_too_large");
        assert_eq!(oversized.result["not_started"][0]["ordinal"], 1);

        let mid_drop = run_tool(
            "command.execute",
            json!({"description": "drop", "scripts": [{"executor": "drop-mid", "args": []},{"executor":"echo","args":[]}]}),
            PermissionMode::WorkspaceWrite,
        )
        .await;
        assert_eq!(mid_drop.status, "failed");
        assert_eq!(mid_drop.effect, "unknown");
        assert_eq!(mid_drop.result["code"], "remote_effect_unknown");
        assert_eq!(mid_drop.result["not_started"][0]["ordinal"], 1);
        assert_eq!(mid_drop.result["output_complete"], false);
        assert!(mid_drop.result["scripts"].as_array().unwrap().is_empty());

        // The generic tool route must not hand out helper IDs or accept one.
        for (name, args) in [
            (
                "job.start",
                json!({"scripts":[{"executor":"managed-must-not-start","args":[]}]}),
            ),
            ("job.read", json!({"job_id":Uuid::new_v4()})),
        ] {
            let rejected = run_tool(name, args, PermissionMode::WorkspaceWrite).await;
            assert_eq!(rejected.result["code"], "job_service_required");
        }

        // 6. JobService owns the receipt; the adapter alone sees helper IDs.
        let managed = |args: Value, cancel: CancellationToken, stop_on_output: bool| {
            let backend = Arc::clone(&backend);
            async move {
                let plan = backend
                    .prepare_remote_tool(
                        Uuid::new_v4(),
                        "job.start",
                        args,
                        PermissionMode::WorkspaceWrite,
                    )
                    .unwrap()
                    .unwrap();
                let captured = Arc::new(std::sync::Mutex::new(String::new()));
                let sink = Arc::clone(&captured);
                let stop = cancel.clone();
                let output: OutputFn = Box::new(move |stdout, bytes| {
                    assert!(stdout && bytes.len() <= 8192);
                    sink.lock()
                        .unwrap()
                        .push_str(std::str::from_utf8(bytes).unwrap());
                    if stop_on_output {
                        stop.cancel();
                    }
                    Ok(())
                });
                let outcome = tokio::time::timeout(
                    Duration::from_secs(5),
                    backend.execute_remote_job(plan, cancel, output).unwrap(),
                )
                .await
                .unwrap();
                let text = captured.lock().unwrap().clone();
                (outcome, text)
            }
        };
        let args = |name: &str| json!({"scripts":[{"executor":name,"args":[]}]});
        let token = CancellationToken::new();
        token.cancel();
        let (before, _) = managed(args("managed-must-not-start"), token, false).await;
        assert_eq!(before.status, "cancelled");
        assert_eq!(before.effect, "none");
        let (pages, out) = managed(args("managed-pages"), CancellationToken::new(), false).await;
        assert_eq!(out, "a".repeat(8191) + "中done");
        assert_eq!(pages.result["output_complete"], true);
        let (cancelled, out) =
            managed(args("managed-cancel"), CancellationToken::new(), true).await;
        assert_eq!(out, "startedlast");
        assert_eq!(cancelled.status, "cancelled");
        assert_eq!(cancelled.result["scripts"][0]["reaped"], true);
        let (lost, _) = managed(args("managed-lost"), CancellationToken::new(), false).await;
        assert_eq!(lost.status, "unknown");
        assert_eq!(lost.effect, "unknown");
        let (limited, out) = managed(args("managed-limit"), CancellationToken::new(), false).await;
        assert_eq!(out.len(), 65536);
        assert_eq!(limited.status, "completed");
        assert_eq!(limited.result["output_complete"], false);
        let (lossy, out) = managed(args("managed-lossy"), CancellationToken::new(), false).await;
        assert_eq!(out, "partial");
        assert_eq!(lossy.result["business_success"], false);
        assert_eq!(lossy.result["output_complete"], false);
        let (quiet, out) = managed(args("managed-quiet"), CancellationToken::new(), false).await;
        assert!(out.is_empty());
        assert_eq!(quiet.result["business_success"], true);
        let (expired,out)=managed(json!({"timeout_ms":300, "scripts":[{"executor":"timed-out","args":[],"timeout_ms":150}],
                "escalate":"network", "justification":"test a preview server"}),CancellationToken::new(),false).await;
        assert_eq!(out, "partial\n");
        assert_eq!(expired.result["code"], "timeout");
        assert_eq!(expired.result["scripts"][0]["timed_out"], true);
        assert_eq!(expired.result["scripts"][0]["reaped"], true);

        // 6c. live cancel interrupts in-flight command.execute with unknown effect
        let cancel_plan = backend
            .prepare_remote_tool(
                Uuid::new_v4(),
                "command.execute",
                json!({"description": "hang", "scripts": [{"executor": "hang-cancel", "args": []}]}),
                PermissionMode::WorkspaceWrite,
            )
            .unwrap()
            .unwrap();
        let live_cancel = CancellationToken::new();
        let trigger = live_cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(80)).await;
            trigger.cancel();
        });
        let interrupted = backend
            .execute_remote_tool(
                cancel_plan,
                live_cancel,
                Box::new(|| Ok(())),
                Instant::now() + Duration::from_secs(10),
            )
            .unwrap()
            .await;
        assert_eq!(interrupted.status, "interrupted");
        assert_eq!(interrupted.effect, "unknown");
        assert_eq!(interrupted.result["code"], "cancelled");

        // 7. start() revocation executes zero remote RPCs
        let plan = backend
            .prepare_remote_tool(
                Uuid::new_v4(),
                "file.write",
                json!({"path": "disconnect.txt", "content": "never", "create_new": true}),
                PermissionMode::WorkspaceWrite,
            )
            .unwrap()
            .unwrap();
        let revoked = backend
            .execute_remote_tool(
                plan,
                CancellationToken::new(),
                Box::new(|| Err(ToolError::new("admission_revoked", false))),
                Instant::now() + Duration::from_secs(30),
            )
            .unwrap()
            .await;
        assert_eq!(revoked.status, "interrupted");
        assert_eq!(revoked.effect, "none");
        assert_eq!(revoked.result["not_executed"], true);

        // 8. Remote command escalation contract: advertises network only, rejects host,
        // forces Risk::Manual + non-confined on network escalation, and binds justification in digest.
        let cmd_def = defs
            .iter()
            .find(|d| d["function"]["name"] == "command.execute")
            .unwrap();
        assert_eq!(
            cmd_def["function"]["parameters"]["properties"]["escalate"]["enum"],
            json!(["network"])
        );

        let host_err = backend
            .prepare_remote_tool(
                Uuid::new_v4(),
                "command.execute",
                json!({
                    "description": "try host",
                    "scripts": [{"executor": "sh", "args": ["-c", "true"]}],
                    "escalate": "host",
                    "justification": "attempt host escape"
                }),
                PermissionMode::WorkspaceWrite,
            )
            .unwrap()
            .unwrap_err();
        assert_eq!(host_err.code, "remote_host_escalation_unsupported");

        let net_plan_a = backend
            .prepare_remote_tool(
                Uuid::new_v4(),
                "command.execute",
                json!({
                    "description": "fetch deps",
                    "scripts": [{"executor": "sh", "args": ["-c", "echo net"]}],
                    "escalate": "network",
                    "justification": "fetch crate index"
                }),
                PermissionMode::WorkspaceWrite,
            )
            .unwrap()
            .unwrap();
        assert_eq!(net_plan_a.risk, Risk::Manual);
        assert!(!net_plan_a.confined_remote_workspace);
        assert_eq!(net_plan_a.command_network_access, vec![true]);
        assert_eq!(
            net_plan_a.risk_reasons,
            vec!["command_escalated_network".to_string()]
        );
        assert_eq!(
            net_plan_a.command_escalation.as_ref().map(|e| e.scope),
            Some(crate::tools::CommandEscalation::Network)
        );
        let net_plan_b = backend
            .prepare_remote_tool(
                Uuid::new_v4(),
                "command.execute",
                json!({
                    "description": "fetch deps",
                    "scripts": [{"executor": "sh", "args": ["-c", "echo net"]}],
                    "escalate": "network",
                    "justification": "different reason"
                }),
                PermissionMode::WorkspaceWrite,
            )
            .unwrap()
            .unwrap();
        assert_ne!(net_plan_a.digest, net_plan_b.digest);

        supervisor.shutdown().await;
    }
}
