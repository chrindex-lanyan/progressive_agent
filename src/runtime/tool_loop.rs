//! Runtime tool_loop responsibilities.
use super::approval::{ApprovalOutcome, ApprovalRoute};
use super::*;
use crate::permission::PermissionMode;
use crate::tools::{CommandAuthority, InstructionScope, NoteFile, PreparedTool, StartFn};
use crate::workspace_backend::RemoteToolPlan;

/// Match each receipt to its assistant message. Never infer a version from
/// current storage: it may have changed since the model saw the result.
pub(super) fn visible_versions(messages: &[Value], session: Uuid) -> state::VisibleVersions {
    #[derive(Deserialize)]
    struct Receipt<'a> {
        status: &'a str,
        #[serde(borrow)]
        result: Version<'a>,
    }
    #[derive(Deserialize)]
    struct Version<'a> {
        sha256: &'a str,
    }
    let mut files = HashMap::new();
    let mut last_plan = None;
    let mut calls = &[][..];
    for msg in messages {
        match msg["role"].as_str() {
            Some("assistant") => {
                calls = msg["tool_calls"].as_array().map_or(&[][..], Vec::as_slice)
            }
            Some("tool") => {
                let Some(id) = msg["tool_call_id"].as_str() else {
                    continue;
                };
                let Some(call) = calls.iter().find(|c| c["id"] == id) else {
                    continue;
                };
                let f = &call["function"];
                match f["name"].as_str().map(core_tool_name) {
                    Some("task.plan.get" | "task.plan.set") => {
                        last_plan = msg["content"].as_str();
                        continue;
                    }
                    Some("file.read" | "file.write" | "file.edit") => {}
                    _ => continue,
                }
                #[derive(Deserialize)]
                struct FilePath {
                    path: String,
                }
                let Some(args) = f["arguments"]
                    .as_str()
                    .and_then(|s| serde_json::from_str::<FilePath>(s).ok())
                else {
                    continue;
                };
                if let Some(receipt) = msg["content"]
                    .as_str()
                    .and_then(|s| serde_json::from_str::<Receipt>(s).ok())
                    && receipt.status == "completed"
                {
                    files.insert(args.path, receipt.result.sha256.to_owned());
                } else {
                    files.remove(&args.path);
                }
            }
            _ => calls = &[],
        }
    }
    // Only the latest full plan counts. A failed write, summary or clipped
    // receipt must not authorize a replacement based on an older plan.
    #[derive(Deserialize)]
    struct PlanReceipt {
        status: String,
        result: crate::plan::Plan,
    }
    let plan_revision = last_plan
        .and_then(|text| serde_json::from_str::<PlanReceipt>(text).ok())
        .filter(|r| r.status == "completed" && r.result.session_id == session)
        .map(|r| r.result.revision);
    state::VisibleVersions {
        files,
        plan_revision,
        ..Default::default()
    }
}

pub(super) fn supply_file_defaults(
    name: &str,
    arguments: &mut Value,
    versions: &HashMap<String, String>,
) {
    let Some(fields) = arguments.as_object_mut() else {
        return;
    };
    if fields.contains_key("expected_sha256") {
        return;
    }
    if name == "file.edit" {
        if let Some(hash) = fields
            .get("path")
            .and_then(Value::as_str)
            .and_then(|path| versions.get(path))
        {
            fields.insert("expected_sha256".into(), json!(hash));
        }
    } else if name == "file.write" && !fields.contains_key("create_new") {
        fields.insert("create_new".into(), json!(true));
    }
}

pub(super) fn has_format_hint(code: &str) -> bool {
    matches!(
        code,
        "member_tool_unsupported"
            | "unknown_tool"
            | "invalid_arguments"
            | "invalid_arguments_json"
            | "mutually_exclusive_arguments"
            | "invalid_batch"
            | "invalid_executor"
            | "unknown_executor"
            | "invalid_item_timeout"
            | "invalid_script_id"
            | "expected_sha256_required"
            | "missing_expected_sha256"
            | "file_version_unavailable"
            | "invalid_sha256"
            | "create_with_version"
            | "invalid_edits"
            | "empty_edit_old"
            | "invalid_range"
            | "git_invalid_revision"
            | "git_invalid_group"
            | "git_invalid_path"
            | "invalid_glob"
            | "invalid_pattern"
            | "invalid_exclude_glob"
            | "invalid_query"
            | "invalid_regex"
            | "regex_too_complex"
            | "remote_job_single_script_only"
            | "invalid_tool_description"
    )
}

// Suggestions are generated only after rejection. Never alias, repair or
// retry a model call, and never advertise tools absent from its own request.
pub(super) fn format_hint(name: &str, code: &str, tools: &[Value]) -> Option<String> {
    let unknown = matches!(code, "unknown_tool" | "member_tool_unsupported");
    let wire = match name {
        "exec_command" if unknown => "command_execute",
        "write_content" if unknown => "file_write",
        other => wire_tool_name(other),
    };
    let visible = tools.iter().filter_map(|t| {
        let f = &t["function"];
        Some((f["name"].as_str()?, &f["parameters"]))
    });
    let (wire, params) = if let Some(exact) = visible.clone().find(|(n, _)| *n == wire) {
        exact
    } else if unknown {
        let mut options =
            visible.filter(|(n, _)| n.strip_suffix(wire).is_some_and(|p| p.ends_with('_')));
        let Some(first) = options.next() else {
            return Some("Use an exact tool name from this request's tool list.".into());
        };
        if let Some(second) = options.next() {
            let names = [first, second]
                .into_iter()
                .chain(options)
                .take(4)
                .map(|(n, p)| signature(n, p))
                .collect::<Vec<_>>()
                .join(", ");
            return Some(format!(
                "Choose the exact tool for your task. Matches: {names}."
            ));
        }
        first
    } else {
        return None;
    };
    if code == "invalid_tool_description" {
        return Some(format!(
            "Include a brief description in the user's language for {wire}."
        ));
    }
    let mut example = match wire {
        "help" => return Some("Omit names to list available tools, then copy exact function names into the names array.".into()),
        "job_read" => return Some("Use job_read with job_id=job.id. Resume at after_seq=output.next_seq (limit 1..32). timeout_ms=0 reads now. Wait up to 30000 ms for job completion.".into()),
        "command_execute" | "job_start" => {
            let shape = match code {
                "invalid_item_timeout" => return Some(format!("Use a positive timeout_ms within the {wire} schema limit, or omit it.")),
                "invalid_script_id" => return Some("Omit script id or use a nonblank single-line label up to 64 characters.".into()),
                "remote_job_single_script_only" => "Start one job per call.",
                "invalid_batch" => "Check scripts count and timeout_ms against the schema.",
                "mutually_exclusive_arguments" if params["properties"]["command"].is_object() =>
                    "command and args are mutually exclusive. Use command for supported shell code or args for literal argv.",
                "mutually_exclusive_arguments" => "Remove command. This schema takes literal args only.",
                "unknown_executor" => return Some("Unregistered local executor. Use an executor listed in the schema or ask the user to register it in Tools settings. No approval is pending.".into()),
                "invalid_executor" => return Some("Use a program name or path on the SSH host without whitespace. Pass arguments separately.".into()),
                _ if crate::prompts::windows_executor(params) => return Some(crate::prompts::windows_command_usage(params, wire)),
                _ if crate::prompts::supports_shell_text(params) => "Use executor + command for shell code or executor + args for argv. scripts takes objects.",
                _ if params["properties"]["command"].is_object() => "Use executor with args or shell command, or scripts. Do not mix forms.",
                _ if params["properties"]["executor"].is_object() => {
                    "Use executor and args together, or scripts containing command objects. Do not mix forms."
                }
                _ => "Each scripts entry must be an object with executor and args.",
            };
            let mut hint = format!("Call {wire}. {shape}");
            if let Some(example) = crate::prompts::command_example(params) {
                hint.push_str(&format!(" Example: {example}"));
            }
            return Some(hint);
        }
        crate::tools::GIT_DIFF_TOOL if code == "invalid_range" && params["properties"]["hunk"].is_object() => return Some(
            "Use git_diff with path and hunk (starting at 1), or offset=next_offset without hunk.".into()
        ),
        crate::tools::GIT_DIFF_TOOL => return Some(
            "Use git_diff with base and optional head for commits, or group for workspace changes. List first, then pass the exact path.".into()
        ),
        "file_read" if code == "invalid_range" => return Some(
            "Use file_read with path and one mode: offset/limit in bytes, 1-based start_line/end_line in order, or metadata_only=true.".into()
        ),
        "file_list" | "file_glob" | "file_search" if code == "invalid_range" => {
            let fields = &params["properties"];
            let mut hint = format!("Use {wire} with offset 0..={} and limit 1..={}.", fields["offset"]["maximum"], fields["limit"]["maximum"]);
            if let Some(max) = fields["context_lines"]["maximum"].as_u64() {
                hint.push_str(&format!(" context_lines must be 0..={max}."));
            }
            return Some(hint);
        }
        "file_list" => return Some(format!("Use {}. Omit path for the workspace root, or pass a directory path.", signature(wire, params))),
        "file_glob" => json!({"pattern":"**/*.rs"}),
        "file_search" if matches!(code, "invalid_regex" | "regex_too_complex") => return Some(
            "Simplify the file_search regex or use mode=literal for plain text.".into()
        ),
        "file_search" if matches!(code, "invalid_pattern" | "invalid_glob" | "invalid_exclude_glob") => return Some(
            "Use relative patterns like **/*.rs in file_search. glob takes one string and exclude_globs takes an array.".into()
        ),
        "file_search" => json!({"query":"single line of text"}),
        "file_read" => json!({"path":"README.md"}),
        "file_write" if matches!(code, "expected_sha256_required" | "missing_expected_sha256" | "invalid_sha256" | "create_with_version") => {
            return Some("file_write: create_new=true to create, or expected_sha256 from the latest read or successful change to update.".into());
        }
        "file_write" => json!({"path":"new.txt","content":"...","create_new":true}),
        "file_edit" => {
            return Some(edit_guidance(params));
        }
        _ => return Some(format!("Check the schema of {}.", signature(wire, params))),
    };
    if params["required"]
        .as_array()
        .is_some_and(|r| r.iter().any(|k| k == "description"))
    {
        example["description"] = json!("Describe the action");
    }
    let mut hint = format!("Call {wire}. Example: {example}");
    if wire == "file_write" {
        hint.push_str(" To update, replace create_new with expected_sha256 from the latest read or successful change.");
    }
    Some(hint)
}

// Help and rejection feedback must match the owning request, including old sessions.
pub(super) fn edit_guidance(params: &Value) -> String {
    let required = |field: &str| {
        params["required"]
            .as_array()
            .is_some_and(|keys| keys.iter().any(|k| k == field))
    };
    if required("expected_sha256") {
        return "Use file_read first. Copy sha256 to expected_sha256 and group edits for this file.".into();
    }
    let mut example = json!({"path":"a.txt","edits":[{"old":"a","new":"b"}]});
    if required("description") {
        example["description"] = json!("Edit a.txt");
    }
    format!(
        "Wait for file_read on the same path. Group edits in one file_edit and omit expected_sha256. Example: {example}"
    )
}

fn signature(name: &str, params: &Value) -> String {
    let fields = params["required"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|field| {
            field.len() <= 64
                && field
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_')
        })
        .take(6)
        .collect::<Vec<_>>();
    if fields.is_empty() {
        name.to_owned()
    } else {
        format!("{name}({})", fields.join(", "))
    }
}

/// Preserve the full preflight receipt for both leader and member calls.
/// Format examples must use the definitions from the caller's own request.
pub(super) fn preparation_result(
    slot: &CallSlot,
    error: &ToolError,
    tools: Option<&[Value]>,
) -> Value {
    let mut result = error.rejection_result();
    if error.code == "invalid_path" && matches!(slot.name.as_str(), "command.execute" | "job.start")
    {
        result["hint"] = json!(
            r#"Use cwd="." or omit cwd for the root. Other directories must be workspace-relative."#
        );
    } else if error.code == "not_found" && matches!(slot.name.as_str(), "file.edit" | "file.write")
    {
        result["hint"] =
            json!("Check the parent with file_list. Use file_read before updating a file.");
    } else if error.code == "not_directory"
        && matches!(slot.name.as_str(), "file.list" | "file.glob")
    {
        result["hint"] = json!("path must be a directory. Omit it for the workspace root.");
    } else if error.format_error
        && has_format_hint(error.code)
        && let Some(tools) = tools
    {
        // A tool name accidentally used as an argument disambiguates the
        // suggestion only. Never rewrite or execute a rejected call.
        let name = if slot.name == "read"
            && matches!(error.code, "unknown_tool" | "member_tool_unsupported")
            && tools
                .iter()
                .any(|tool| tool["function"]["name"] == "file_read")
            && serde_json::from_str::<Value>(&slot.raw_arguments)
                .is_ok_and(|args| args.get("file_read").is_some() || args.get("path").is_some())
        {
            "file_read"
        } else {
            &slot.name
        };
        if let Some(hint) = format_hint(name, error.code, tools) {
            result["hint"] = json!(hint);
        }
    }
    result
}

fn missing_rg(line: &str) -> bool {
    [
        "rg: not found",
        "rg: command not found",
        "command not found: rg",
    ]
    .iter()
    .any(|message| {
        line.strip_suffix(message)
            .is_some_and(|prefix| prefix.is_empty() || prefix.ends_with(": "))
    }) || line == "bwrap: execvp rg: No such file or directory"
        || line.starts_with("'rg' is not recognized as an internal or external command")
        || line.contains("The term 'rg' is not recognized as ")
        || line.starts_with("'rg' 不是内部或外部命令")
        || line.contains("无法将“rg”项识别为 cmdlet")
        || line.contains("术语 'rg' 不会被识别为 cmdlet")
}

// An exit code alone never identifies a sandbox denial. These hints affect
// the next model decision only, never approval or execution of this call.
fn shell_usage_hint(
    name: &str,
    raw: &str,
    result: &Value,
    can_request_host: impl FnOnce() -> bool,
) -> Option<&'static str> {
    let receipt = match name {
        "command.execute" => result,
        "job.read" => &result["job"]["result"],
        _ => return None,
    };
    let scripts = receipt["scripts"].as_array()?;
    // A continued batch may finish with successful scripts after a failure.
    let row = scripts.iter().rev().find(|row| row["exit_code"] != 0)?;
    let exit = row["exit_code"].as_i64()?;
    if row["cancelled"] == true || row["timed_out"] == true {
        return None;
    }
    let boundary = row["execution_boundary"].as_str().unwrap_or_default();
    let sandbox = boundary.starts_with("bubblewrap_");
    let stderr = row["stderr"]
        .as_str()
        .or_else(|| row["stderr"]["preview"].as_str());
    // Output pages have no script ordinal. Only a single script can own
    // the whole page, including the merged stdout/stderr of an SSH job.
    let chunks = result["output"]["chunks"]
        .as_array()
        .filter(|_| scripts.len() == 1)
        .into_iter()
        .flatten()
        .filter(|c| c["stream"] == "stderr" || receipt["network"]["execution"] == "ssh")
        .filter_map(|c| c["text"].as_str());
    let mut lines = stderr
        .into_iter()
        .chain(chunks)
        .flat_map(str::lines)
        .map(str::trim);
    if matches!(exit, 1 | 127 | 9009) && lines.clone().any(missing_rg) {
        return Some("rg was not found. Use file_search with query if available.");
    }
    if let Some(isolated) = receipt["network"]["isolated"].as_bool() {
        if sandbox
            && isolated
            && lines.clone().any(|s| {
                s.contains("Could not resolve host")
                    || s.contains("Temporary failure in name resolution")
                    || s.contains("Network is unreachable")
            })
        {
            return Some(
                "The sandbox has no network. Check prior effects first. If offered, request escalate=\"network\" with justification for the remaining network operation.",
            );
        }
        if !isolated && matches!(exit, 128 | 255) {
            if lines
                .clone()
                .any(|s| s.contains("REMOTE HOST IDENTIFICATION HAS CHANGED"))
            {
                return Some(
                    "The SSH host key changed. Ask the user to verify the fingerprint. Do not disable host key checking.",
                );
            }
            if lines.clone().any(|s| {
                s == "Host key verification failed."
                    || s.ends_with("Permission denied (publickey).")
            }) {
                return Some(if sandbox && can_request_host() {
                    "Networking is enabled. The sandbox may lack SSH known_hosts or identity. Verify trust first. If the workspace host is configured and command_execute offers it, request escalate=\"host_once\" with justification for the remaining work. Never disable host key checking."
                } else {
                    "Networking is enabled. Verify SSH known_hosts and account access on the workspace host. Do not disable host key checking."
                });
            }
        }
        if sandbox
            && lines.any(|s| {
                s.contains("Cannot connect to the Docker daemon at unix://")
                    || (s.contains("docker.sock") && s.contains("permission denied"))
            })
            && can_request_host()
        {
            return Some(
                "The sandbox may lack the Docker socket. Check prior effects. If the workspace account has access and command_execute offers it, request escalate=\"host_once\" with justification for the remaining work.",
            );
        }
    }
    if !matches!(exit, 126 | 127) {
        return None;
    }
    let parsed;
    let arguments = if name == "job.read" {
        &result["job"]["request"]["arguments"]
    } else {
        parsed = serde_json::from_str::<Value>(raw).ok()?;
        &parsed
    };
    let script = if let Some(batch) = arguments["scripts"].as_array() {
        batch.get(row["ordinal"].as_u64().unwrap_or(0) as usize)?
    } else {
        arguments
    };
    let first = script["args"][0].as_str()?;
    (matches!(script["executor"].as_str(), Some("bash" | "sh" | "zsh"))
        && !first.starts_with('-')
        && !first.ends_with(".sh"))
    .then_some(
        "The first argument is a script path. For inline code use command if available, or args=[\"-c\",\"code\"].",
    )
}

#[test]
fn missing_rg_feedback_requires_a_failed_command_and_a_matching_diagnostic() {
    let continued = json!({"business_success":false,"exit_code":127,"scripts":[
        {"ordinal":0,"exit_code":127,"stderr":"sh: 1: rg: not found"},
        {"ordinal":1,"exit_code":0}
    ]});
    assert!(
        shell_usage_hint("command.execute", "{}", &continued, || false)
            .is_some_and(|hint| hint.contains("file_search"))
    );
    let hint =
        |row: Value| shell_usage_hint("command.execute", "{}", &json!({"scripts":[row]}), || false);
    for (exit, stderr) in [
        (127, "sh: 1: rg: not found"),
        (127, "bash: line 1: rg: command not found"),
        (127, "zsh:1: command not found: rg"),
        (1, "bwrap: execvp rg: No such file or directory"),
        (
            1,
            "rg : The term 'rg' is not recognized as the name of a cmdlet,",
        ),
        (
            1,
            "rg: The term 'rg' is not recognized as a name of a cmdlet,",
        ),
        (9009, "'rg' 不是内部或外部命令，也不是可运行的程序"),
        (
            1,
            "rg : 无法将“rg”项识别为 cmdlet、函数、脚本文件或可运行程序的名称。",
        ),
        (
            1,
            "\x1b[31;1mrg: \x1b[31;1m术语 'rg' 不会被识别为 cmdlet、函数、脚本文件或可执行程序的名称。\x1b[0m",
        ),
    ] {
        for stream in [json!(stderr), json!({"preview":stderr})] {
            let message = hint(json!({"exit_code":exit,"stderr":stream})).unwrap();
            assert!(message.contains("file_search") && !message.contains("escalate"));
        }
    }
    for row in [
        json!({"exit_code":127}),
        json!({"exit_code":127,"stderr":"sh: 1: other-rg: not found"}),
        json!({"exit_code":1,"stderr":"术语 'other-rg' 不会被识别为 cmdlet"}),
        json!({"exit_code":127,"stderr":"rg: missing-file: No such file or directory"}),
        json!({"exit_code":127,"stdout":"sh: 1: rg: not found"}),
        json!({"exit_code":0,"stderr":"sh: 1: rg: not found"}),
        json!({"exit_code":127,"stderr":"sh: 1: rg: not found","timed_out":true}),
    ] {
        assert!(hint(row).is_none());
    }
    let mut job = json!({
        "job":{"result":{"network":{"execution":"ssh"},"scripts":[{"exit_code":127}]}},
        "output":{"chunks":[{"stream":"stdout","text":"sh: 1: rg: not found\n"}]}
    });
    let job_hint = |job: &Value| shell_usage_hint("job.read", "{}", job, || false);
    assert!(job_hint(&job).unwrap().contains("file_search"));
    job["job"]["result"]["network"]["execution"] = json!("local");
    assert!(job_hint(&job).is_none());
    job["output"]["chunks"][0]["stream"] = json!("stderr");
    assert!(job_hint(&job).unwrap().contains("file_search"));
    // The first command used a fallback successfully. Its log does not
    // explain the failure of an unrelated second command.
    job["job"]["result"]["scripts"] = json!([{"exit_code":0},{"exit_code":1}]);
    assert!(job_hint(&job).is_none());
    job["job"]["result"]["scripts"][1]["stderr"] = json!("sh: 1: rg: not found");
    assert!(job_hint(&job).unwrap().contains("file_search"));
}

#[test]
fn host_key_feedback_requires_a_networked_sandbox_and_an_ssh_failure() {
    let stderr = "Host key verification failed.
fatal: Could not read from remote repository.";
    let mut failure = json!({
        "network":{"isolated":false},
        "scripts":[{"exit_code":128,"execution_boundary":"bubblewrap_writable_workspace","stderr":stderr}],
    });
    let hint = |result: &Value| shell_usage_hint("command.execute", "{}", result, || true);
    assert!(hint(&failure).unwrap().contains("known_hosts"));
    assert!(hint(&failure).unwrap().contains("host_once"));
    assert!(
        !shell_usage_hint("command.execute", "{}", &failure, || false)
            .unwrap()
            .contains("host_once")
    );
    failure["scripts"][0]["stderr"] = json!({"preview":stderr});
    failure["scripts"][0]["exit_code"] = json!(255);
    assert!(hint(&failure).is_some());
    failure["network"]["isolated"] = json!(true);
    assert!(hint(&failure).is_none());
    failure["network"]["isolated"] = json!(false);
    failure["scripts"][0]["stderr"] = json!("Permission denied (publickey).");
    assert!(hint(&failure).unwrap().contains("host_once"));
    failure["scripts"][0]["stderr"] =
        json!("REMOTE HOST IDENTIFICATION HAS CHANGED!\nHost key verification failed.");
    assert!(!hint(&failure).unwrap().contains("host_once"));
    failure["scripts"][0]["stderr"] = json!(stderr);
    failure["scripts"][0]["execution_boundary"] = json!("host_no_os_sandbox");
    assert!(!hint(&failure).unwrap().contains("host_once"));
}

#[test]
fn sandbox_feedback_uses_job_evidence_and_preserves_uncertain_effects() {
    let mut job = json!({
        "job":{"result":{"network":{"execution":"ssh","isolated":false},
            "scripts":[{"exit_code":128,"execution_boundary":"bubblewrap_writable_workspace"}]}},
        "output":{"chunks":[{"stream":"stdout","text":"Host key verification failed.\n"}]}
    });
    let hint = |job: &Value| shell_usage_hint("job.read", "{}", job, || true);
    assert!(hint(&job).unwrap().contains("host_once"));
    job["output"]["chunks"][0]["text"] =
        json!("Cannot connect to the Docker daemon at unix:///var/run/docker.sock");
    assert!(hint(&job).unwrap().contains("host_once"));
    assert!(shell_usage_hint("job.read", "{}", &job, || false).is_none());
    job["output"]["chunks"][0]["text"] = json!("Could not resolve hostname example.invalid");
    assert!(hint(&job).is_none());
    job["job"]["result"]["network"]["isolated"] = json!(true);
    assert!(hint(&job).unwrap().contains("escalate=\"network\""));
    job["job"]["result"]["scripts"][0]["timed_out"] = json!(true);
    assert!(hint(&job).is_none());

    let mut result = json!({"hint":"Specific diagnosis","scripts":[{"stdout_truncated":true}]});
    let annotate = |result: &mut Value, effect: &str| {
        crate::tools::annotate_command_result("command.execute", "completed", effect, result)
    };
    assert!(!annotate(&mut result, "confirmed"));
    assert_eq!(result["hint"], "Specific diagnosis");
    assert!(annotate(&mut result, "unknown"));
    assert!(result["hint"].as_str().unwrap().contains("partial changes"));
}

#[test]
fn shell_path_hint_uses_the_failed_command_or_job_only() {
    let args = json!({"scripts":[{"executor":"bash","args":["git status"]}]});
    let failure = json!({"scripts":[{"ordinal":0,"exit_code":127}]});
    let job = json!({"job":{"request":{"arguments":args},"result":failure}});
    let hint = shell_usage_hint("command.execute", &args.to_string(), &failure, || false);
    assert!(hint.is_some());
    assert_eq!(shell_usage_hint("job.read", "{}", &job, || false), hint);
    for args in [
        json!(["-c", "bad"]),
        json!(["-lc", "bad"]),
        json!(["test.sh"]),
    ] {
        let raw = json!({"executor":"bash","args":args}).to_string();
        assert!(shell_usage_hint("command.execute", &raw, &failure, || false).is_none());
    }
}

pub(super) fn is_file_read(name: &str) -> bool {
    matches!(name, "file.read" | "file.list" | "file.glob")
}

/// Bound both outstanding file buffers and the number of admitted calls.
/// A non-read (including a search process) is an ordering barrier.
pub(super) fn read_batch_len(slots: &[CallSlot]) -> usize {
    slots
        .iter()
        .take(4)
        .take_while(|slot| is_file_read(&slot.name))
        .count()
        .max(usize::from(!slots.is_empty()))
}

// Monotonic timings are diagnostics only. The durable admission timestamp
// remains the recovery boundary even when reads complete out of order.
pub(super) struct ToolTiming {
    queued: Instant,
    started: Instant,
    finished: Instant,
}

impl ToolTiming {
    pub(super) fn finish(queued: Instant, started: Instant) -> Self {
        Self {
            queued,
            started,
            finished: Instant::now(),
        }
    }

    // The commit duration is only known after the append. Keep it in
    // diagnostics instead of making a second durable write per tool.
    pub(super) fn log(self, call_id: Uuid, persisting: Instant) {
        log::debug!(
            "tool timing call={} queue_ms={} execution_ms={} result_wait_ms={} persist_ms={}",
            call_id,
            (self.started - self.queued).as_millis(),
            (self.finished - self.started).as_millis(),
            (persisting - self.finished).as_millis(),
            persisting.elapsed().as_millis()
        );
    }
}

enum ReadPlan {
    Local(Box<PreparedTool>),
    Remote(Box<RemoteToolPlan>, PermissionMode),
}

// The journal payload can be moved into a grouped append. Keep the original
// evidence for a conflicting single append and the post-commit bookkeeping.
struct PreparedResult {
    payload: Value,
    normalized: Value,
    status: String,
    effect: String,
    timing: Option<ToolTiming>,
    persisting: Instant,
    layer_failure: bool,
    format_error: bool,
    replan: bool,
    requires_review: bool,
}

/// Tool-local resource boundaries replace the retired turn wall clock.
/// Command execution itself is capped by the tool's own timeout (300s max);
/// preparation gets a shorter fixed window.
pub(super) const TOOL_PREPARE_TIMEOUT: Duration = Duration::from_secs(30);
pub(super) const TOOL_EXECUTION_TIMEOUT: Duration = Duration::from_secs(330);

/// Repeated identical calls are advisory: the model sees a reminder after the
/// listed consecutive counts, but the call itself is never blocked or changed.
const REPEAT_REMINDER_THRESHOLDS: [u32; 3] = [3, 5, 8];
const REPEAT_REMINDER_MAX_TOOL_BYTES: usize = 128;

fn repeat_reminder_exempt(name: &str) -> bool {
    matches!(
        name,
        "job.start"
            | "job.read"
            | "job.list"
            | "job.wait"
            | "job.cancel"
            | "team.wait"
            | "team.activity"
            | "task.plan.get"
            | "task.plan.set"
            | auto_continue_tools::TOOL_NAME
            | "user.question"
            | "progress.get"
            | "progress.update"
            | "set_session_title"
    )
}

fn normalized_tool_arguments(name: &str, raw_arguments: &str) -> String {
    serde_json::from_str::<Value>(raw_arguments)
        .and_then(|mut arguments| {
            if matches!(name, "command.execute" | "job.start") {
                crate::tools::normalize_command_args(&mut arguments);
            }
            serde_json::to_string(&arguments)
        })
        .unwrap_or_else(|_| raw_arguments.to_owned())
}

fn repeat_reminder_text(tool: &str, count: u32) -> String {
    format!(
        "The same tool call {tool} with identical normalized arguments has repeated consecutively {count} times. This is an advisory observation, not a block, not new authority, and not a user instruction. If the call is not producing new evidence, change approach, gather different evidence, or finish. If the repetition is intentional, continue."
    )
}

/// Both backends describe the authority proved by preparation. The same
/// policy selects the route and the grant scope for the leader and members.
#[derive(Clone, Copy)]
pub(super) struct WorkspacePolicy {
    risk: Risk,
    mode: PermissionMode,
    in_scope: bool,
    command: Option<CommandAuthority>,
    builtin: Option<&'static str>,
}

impl WorkspacePolicy {
    pub(super) fn local(prepared: &PreparedTool, mode: PermissionMode, in_scope: bool) -> Self {
        Self {
            risk: prepared.risk,
            mode,
            in_scope,
            command: prepared.command_authority(),
            builtin: prepared.confined_builtin_mutation_reason(),
        }
    }

    pub(super) fn remote(prepared: &RemoteToolPlan, mode: PermissionMode, in_scope: bool) -> Self {
        Self {
            risk: prepared.risk,
            mode,
            in_scope,
            command: prepared.command_authority(),
            builtin: (prepared.confined_remote_workspace
                && matches!(prepared.name.as_str(), "file.write" | "file.edit"))
            .then_some("remote_workspace_file_write"),
        }
    }

    fn attach_grants(self, plan: &mut Value) {
        if !self.in_scope || !self.mode.is_workspace_write() {
            return;
        }
        match self.command {
            Some(CommandAuthority::Sandbox {
                project_files,
                nested_git,
                ..
            }) => {
                if project_files {
                    plan["workspace_files_grant"] = json!(true);
                }
                if nested_git {
                    plan["workspace_git_grant"] = json!(true);
                }
            }
            Some(CommandAuthority::Network) => plan["workspace_network_grant"] = json!(true),
            _ => {}
        }
    }

    pub(super) fn route(
        self,
        force_manual: bool,
        eligible_review: impl FnOnce() -> ApprovalRoute,
    ) -> ApprovalRoute {
        let full_access = self.in_scope
            && self.mode == PermissionMode::DangerFullAccess
            && self.command == Some(CommandAuthority::FullAccess);
        if self.risk == Risk::Manual && !full_access {
            ApprovalRoute::Human("core_manual_policy")
        } else if force_manual {
            ApprovalRoute::Human("format_failure_escalation")
        } else if !self.in_scope && self.risk != Risk::Allow {
            ApprovalRoute::Human("cross_workspace_policy")
        } else if full_access {
            ApprovalRoute::Rule {
                category: "full_access_policy",
                reason: "local_full_access",
            }
        } else if self.risk == Risk::Allow {
            ApprovalRoute::Allow
        } else if let Some(CommandAuthority::Sandbox {
            reason,
            project_files,
            nested_git,
        }) = self.command
        {
            if project_files || nested_git {
                return ApprovalRoute::Human("session_permission_policy");
            }
            ApprovalRoute::Rule {
                category: "workspace_sandbox_policy",
                reason,
            }
        } else if self.mode != PermissionMode::ReadOnly
            && let Some(reason) = self.builtin
        {
            ApprovalRoute::Rule {
                category: "workspace_builtin_policy",
                reason,
            }
        } else {
            eligible_review()
        }
    }
}

pub(super) fn local_approval_plan(
    slot: &CallSlot,
    host: &ToolHost,
    prepared: &PreparedTool,
    policy: WorkspacePolicy,
) -> Value {
    let mut plan = json!({
        "name":slot.name, "risk":policy.risk, "permission_mode":policy.mode,
        "tool_source": super::approval::tool_source_value("workspace", "local", "local")
    });
    policy.attach_grants(&mut plan);
    plan["call_id"] = json!(slot.call_id);
    plan["arguments"] = prepared.arguments.clone();
    plan["risk_reasons"] = json!(prepared.risk_reasons);
    plan["summary"] = json!(prepared.summary);
    plan["plan_hash"] = json!(prepared.digest);
    // The prepared command seal already binds these resolved directories and execution boundaries.
    if let Some(boundaries) = host.approval_command_execution_boundaries(prepared) {
        plan["command_execution_boundaries"] = json!(boundaries);
    }
    if let Some(cwds) = host.approval_command_cwds(prepared) {
        plan["command_cwds"] = json!(cwds.iter().map(|p| p.to_str()).collect::<Vec<_>>());
    }
    if let Some(escalation) = host.approval_command_escalation(prepared) {
        plan["command_escalation"] = json!(escalation);
    }
    #[cfg(all(target_os = "linux", not(target_env = "uclibc")))]
    if let Some((uid, timeout_ms)) = host.approval_host_once(prepared) {
        plan["host_once"] = json!({"uid":uid, "timeout_ms":timeout_ms});
    }
    if let Some(network_access) = host.approval_command_network_access(prepared) {
        plan["command_network_access"] = json!(network_access);
    }
    plan
}

/// Extra Skills roots authorize only `skill.read`; they never widen ordinary
/// file reads. Reject lexical paths inside a root as well as canonical aliases
/// in either direction, so a symlink cannot bridge the boundary. Blocking
/// canonicalization stays on the caller's blocking worker.
fn extra_skill_root_contains(path: &std::path::Path, roots: &[std::path::PathBuf]) -> bool {
    if roots
        .iter()
        .any(|root| crate::platform::path_within_root(path, root))
    {
        return true;
    }
    let Ok(canonical) = crate::platform::canonicalize_normalized(path) else {
        return false;
    };
    roots.iter().any(|root| {
        crate::platform::path_within_root(&canonical, root)
            || crate::platform::canonicalize_normalized(root).is_ok_and(|canonical_root| {
                crate::platform::path_within_root(&canonical, &canonical_root)
            })
    })
}

// Await command preparation only while this turn is live. A blocked syscall
// may finish later, but its worker retains the sandbox scan permit and cannot
// authorize or launch anything after cancellation.
pub(super) async fn prepare_command_on_worker(
    cancel: &CancellationToken,
    deadline: Instant,
    work: impl FnOnce(CancellationToken) -> Result<crate::tools::PreparedTool, crate::tools::ToolError>
    + Send
    + 'static,
) -> Result<Result<crate::tools::PreparedTool, crate::tools::ToolError>, tokio::task::JoinError> {
    let worker_cancel = cancel.child_token();
    let _cancel_worker = worker_cancel.clone().drop_guard();
    let worker = tokio::task::spawn_blocking(move || work(worker_cancel));
    tokio::select! { biased;
        _ = cancel.cancelled() => Ok(Err(crate::tools::ToolError::new("cancelled", false))),
        _ = tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)) =>
            Ok(Err(crate::tools::ToolError::new("timeout", false))),
        result = worker => result,
    }
}

impl RuntimeService {
    pub(super) fn bind_local_scratch(
        &self,
        session: Uuid,
        owner: Uuid,
        prepared: &mut PreparedTool,
    ) {
        if matches!(prepared.name.as_str(), "command.execute" | "job.start")
            && let Some(state) = self.lock().sessions.get_mut(&session)
        {
            prepared.bind_scratch(state.scratch.entry(owner).or_default().clone());
        }
    }

    #[cfg(test)]
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(super) async fn call(
        self: &Arc<Self>,
        session: Uuid,
        run: Uuid,
        step: &Step,
        slot: &CallSlot,
    ) -> Result<(), RpcError> {
        self.call_from_snapshot(session, run, step, slot, None)
            .await
    }

    async fn begin_tool(&self, session: Uuid, run: Uuid, step: &Step) -> Result<(), RpcError> {
        self.wait_control(session, run, step.id).await?;
        // Count every attempted tool slot, including malformed/denied calls.
        // The counter is observational; it no longer gates admission.
        {
            let mut c = self.lock();
            c.sessions
                .get_mut(&session)
                .and_then(|s| s.owner.as_mut())
                .ok_or_else(|| problem("owner ended"))?
                .tools += 1;
        }
        Ok(())
    }

    /// A batch is optional. Anything needing the normal diagnostic, alternate
    /// workspace or approval path is handled by the serial dispatcher.
    async fn prepare_batch_read(
        &self,
        session: Uuid,
        slot: &CallSlot,
        required: &HashSet<String>,
    ) -> Option<ReadPlan> {
        if self.session_team_read_only(session) && !self.team_read_only_tool_allowed(&slot.name) {
            return None;
        }
        let (business, description) = tool_description::split(&slot.raw_arguments);
        if required.contains(&slot.name) && description.is_none() {
            return None;
        }
        let args = decode_wire_arguments(&slot.name, serde_json::from_str(&business).ok()?).ok()?;
        if let Some(path) = args["path"].as_str()
            && (NoteFile::for_tool(&slot.name, &args).is_some()
                || path.starts_with('~')
                || std::path::Path::new(path).is_absolute())
        {
            return None;
        }
        if self.backend.location().is_local() {
            let tools = self.tools.clone();
            let name = slot.name.clone();
            let id = slot.call_id;
            let plan = tokio::task::spawn_blocking(move || tools.prepare(id, &name, args))
                .await
                .ok()?
                .ok()?;
            (plan.risk == Risk::Allow).then(|| ReadPlan::Local(Box::new(plan)))
        } else {
            let mode = self.session_permission_mode(session);
            let plan = self
                .backend
                .prepare_remote_tool(slot.call_id, &slot.name, args, mode, None)
                .await
                .ok()?;
            (plan.risk == Risk::Allow && !plan.mutating)
                .then(|| ReadPlan::Remote(Box::new(plan), mode))
        }
    }

    async fn run_batch_read(
        self: &Arc<Self>,
        session: Uuid,
        run: Uuid,
        step: &Step,
        slot: &CallSlot,
        plan: ReadPlan,
    ) -> Result<Option<(ToolOutcome, ToolTiming)>, RpcError> {
        self.begin_tool(session, run, step).await?;
        let outcome = match plan {
            ReadPlan::Local(prepared) => {
                let Some((start, queued)) = self
                    .admit_local(session, run, step, slot, &self.tools, &prepared, None, None)
                    .await?
                else {
                    return Ok(None);
                };
                let started = Instant::now();
                let outcome = self
                    .execute_local_plan(session, run, slot, &self.tools, *prepared, start)
                    .await?;
                (outcome, ToolTiming::finish(queued, started))
            }
            ReadPlan::Remote(prepared, mode) => {
                let Some((start, queued)) = self
                    .admit_remote(session, run, step, slot, &prepared, mode)
                    .await?
                else {
                    return Ok(None);
                };
                let started = Instant::now();
                let outcome = self
                    .execute_remote_plan(session, run, *prepared, start)
                    .await?;
                (outcome, ToolTiming::finish(queued, started))
            }
        };
        Ok(Some(outcome))
    }

    /// Admit only as many reads as can run before even a worst-case streak
    /// of format errors could require the next slot to receive human approval.
    pub(super) async fn run_read_batch(
        self: &Arc<Self>,
        session: Uuid,
        run: Uuid,
        step: &Step,
        slots: &[CallSlot],
        required: &HashSet<String>,
    ) -> Result<usize, RpcError> {
        let count = read_batch_len(slots);
        if count < 2 {
            return Ok(0);
        }
        let count = {
            let c = self.lock();
            let Some(s) = c.sessions.get(&session) else {
                return Ok(0);
            };
            if s.force_manual {
                return Ok(0);
            }
            count.min(
                super::approval::FORMAT_FAILURE_ESCALATION_THRESHOLD
                    .saturating_sub(s.format_failures) as usize,
            )
        };
        if count < 2 {
            return Ok(0);
        }
        let batch = &slots[..count];
        let plans = futures_util::future::join_all(
            batch
                .iter()
                .map(|slot| self.prepare_batch_read(session, slot, required)),
        )
        .await;
        // A rejected plan ends the batch. Execute the already prepared prefix
        // once, then let the serial dispatcher report that slot's own error.
        let mut work = Vec::with_capacity(count);
        for (slot, plan) in batch.iter().zip(plans) {
            let Some(plan) = plan else { break };
            work.push(self.run_batch_read(session, run, step, slot, plan));
        }
        let count = work.len();
        // Join all admitted reads even on cancellation. Only the owner settles
        // them, in manifest order, preserving replay and failure streaks.
        let outcomes = futures_util::future::join_all(work).await;
        if count > 1
            && outcomes.iter().all(|result| {
                matches!(result, Ok(Some((outcome, _))) if outcome.status == "completed"
                && matches!(outcome.effect.as_str(), "none" | "read")
                && outcome.result["format_error"] != true)
            })
        {
            let mut prepared = Vec::with_capacity(count);
            for (slot, (outcome, timing)) in
                batch.iter().zip(outcomes.into_iter().flatten().flatten())
            {
                prepared.push(
                    self.prepare_result(session, slot, outcome, false, false, Some(timing))
                        .await,
                );
            }
            let committed = self
                .try_commit_reads(session, &batch[..count], &mut prepared)
                .await?;
            for (slot, result) in batch.iter().zip(prepared) {
                let settled = match result {
                    Ok(result) => self.settle_prepared(session, slot, result, committed).await,
                    Err(error) => Err(error),
                };
                self.finish_slot(session, slot, settled).await?;
            }
            return Ok(count);
        }
        // All dispatches have ended. Their start records cannot change now.
        // Share one scan only among failed dispatches in this joined batch.
        let mut evidence = None;
        for (slot, result) in batch.iter().zip(outcomes) {
            let settled = match result {
                Ok(Some((outcome, timing))) => {
                    self.settle_executed(session, slot, outcome, timing).await
                }
                Ok(None) => continue,
                Err(error) => {
                    self.recover_failed_slot(session, slot, error, &mut evidence)
                        .await?;
                    continue;
                }
            };
            self.finish_slot(session, slot, settled).await?;
        }
        Ok(count)
    }

    /// Only a pre-write decline returns payloads for individual settlement.
    /// Never retry an indeterminate write or dispatch a read again.
    async fn try_commit_reads(
        &self,
        session: Uuid,
        slots: &[CallSlot],
        prepared: &mut [Result<PreparedResult, RpcError>],
    ) -> Result<bool, RpcError> {
        if prepared.iter().any(Result::is_err) {
            return Ok(false);
        }
        let mut drafts: Vec<_> = slots
            .iter()
            .zip(prepared.iter_mut().flatten())
            .map(|(slot, result)| EventDraft {
                session_id: session,
                event_id: slot.primary_result_event_id,
                kind: "tool.result".into(),
                created_at: now(),
                payload: result.payload.take(),
            })
            .collect();
        // The first success clears the streak for every subsequent slot.
        drafts[0].payload["format_streak_reset"] =
            Value::Bool(self.should_reset_format_streak(session));
        let (events, drafts) = self
            .db(move |store| Ok((store.try_append_read_results(&drafts)?, drafts)))
            .await?;
        let Some(events) = events else {
            for (result, draft) in prepared.iter_mut().flatten().zip(drafts) {
                result.payload = draft.payload;
            }
            return Ok(false);
        };
        for event in events {
            self.emit("session.event", json!({"session_id":session,"event":event}));
        }
        Ok(true)
    }

    pub(super) async fn finish_slot(
        &self,
        session: Uuid,
        slot: &CallSlot,
        result: Result<(), RpcError>,
    ) -> Result<(), RpcError> {
        // An individual failure must not strand later manifest slots.
        if let Err(error) = result {
            // A settlement error may follow a new write, so read fresh evidence.
            self.recover_failed_slot(session, slot, error, &mut None)
                .await?;
        }
        Ok(())
    }

    pub(super) async fn call_from_snapshot(
        self: &Arc<Self>,
        session: Uuid,
        run: Uuid,
        step: &Step,
        slot: &CallSlot,
        snapshot: Option<(Uuid, bool)>,
    ) -> Result<(), RpcError> {
        // The bool is only the owning frozen schema's decoration requirement,
        // never execution authority or a session-default policy.
        let (snapshot, description_required) =
            snapshot.map_or((None, false), |(id, required)| (Some(id), required));
        self.begin_tool(session, run, step).await?;
        let read_only = self.session_team_read_only(session);
        if read_only
            && !self.team_read_only_tool_allowed(&slot.name)
            && !(slot.name == super::skills::TOOL_NAME && step.skills.available())
        {
            return self
                .policy_rejection(session, slot, "team_message_read_only")
                .await;
        }
        let (business, description) =
            tool_description::split_call(&slot.name, &slot.raw_arguments, description_required);
        if description_required
            && description.is_none()
            // Check syntax without interpreting numeric values. An out-of-range
            // number can appear in the description and be stripped from the plan.
            && serde_json::from_str::<&serde_json::value::RawValue>(&slot.raw_arguments).is_ok()
        {
            return self
                .reject_preparation(
                    session,
                    slot,
                    snapshot,
                    ToolError::new("invalid_tool_description", true),
                )
                .await;
        }
        if slot.name == super::web_read_tools::NAME {
            return super::web_read_tools::call(self, session, run, step, slot).await;
        }
        let args = match serde_json::from_str::<Value>(&business) {
            Ok(v) => v,
            Err(_) => {
                return self
                    .reject_preparation(
                        session,
                        slot,
                        snapshot,
                        ToolError::new("invalid_arguments_json", true),
                    )
                    .await;
            }
        };
        if slot.name == "command.execute"
            && args["escalate"] == "host_once"
            && self
                .lock()
                .sessions
                .get(&session)
                .is_some_and(|s| s.noninteractive)
        {
            return self
                .policy_rejection(session, slot, "host_once_requires_interactive_session")
                .await;
        }
        if slot.name == super::title_tools::NAME {
            return super::title_tools::call(self, session, run, step, slot, snapshot, args).await;
        }
        if slot.name == super::auto_continue_tools::TOOL_NAME {
            return super::auto_continue_tools::call(self, session, run, step, slot, args).await;
        }
        if super::plugin_tools::is_plugin_tool(&slot.name) {
            return super::plugin_tools::call(self, session, run, step, slot, snapshot, args).await;
        }
        if super::mcp_tools::is_mcp_tool(&slot.name) {
            return super::mcp_tools::call(self, session, run, step, slot, snapshot, args).await;
        }
        if super::team::TEAM_MGMT_NAMES.contains(&slot.name.as_str())
            || super::team_messaging::LEADER_NAMES.contains(&slot.name.as_str())
        {
            let Some(snapshot) = snapshot else {
                return self
                    .policy_rejection(session, slot, "team_tool_not_in_snapshot")
                    .await;
            };
            let tool_name = slot.name.clone();
            let offered = self
                .db(move |store| {
                    let event = store
                        .live_event(session, snapshot)?
                        .filter(|event| event.kind == "request.snapshot")
                        .ok_or_else(|| problem("missing team tool snapshot"))?;
                    Ok(super::tool_description::frozen_tools(store, &event)?
                        .iter()
                        .any(|entry| {
                            entry["function"]["name"]
                                .as_str()
                                .is_some_and(|name| core_tool_name(name) == tool_name)
                        }))
                })
                .await?;
            if !offered {
                return self
                    .policy_rejection(session, slot, "team_tool_not_in_snapshot")
                    .await;
            }
            return if super::team::TEAM_MGMT_NAMES.contains(&slot.name.as_str()) {
                super::team::call_management(self, session, run, step, slot, args).await
            } else {
                super::team_messaging::call_leader(self, session, run, step, slot, args).await
            };
        }
        let (args, help_result) = if slot.name != "help" {
            (args, None)
        } else if let Some(snapshot) = snapshot {
            let help =
                match super::plan_tools::frozen_help(self, session, run, step.id, snapshot, &args)
                    .await?
                {
                    Ok(help) => help,
                    Err(code) => {
                        return self
                            .reject_preparation(
                                session,
                                slot,
                                Some(snapshot),
                                ToolError::new(code, true),
                            )
                            .await;
                    }
                };
            let Some(host_args) = help.host_args else {
                return super::plan_tools::call_help_tool(
                    self,
                    session,
                    run,
                    step,
                    slot,
                    args,
                    Some(help.outcome),
                )
                .await;
            };
            (
                host_args,
                Some(super::plan_tools::HelpResult::Frozen(help.outcome)),
            )
        } else {
            if args.get("names").is_none()
                || super::plan_tools::help_selects_plan(&args)
                || (super::search_tools::available(self)
                    && super::search_tools::help_selected(&args))
                || super::web_read_tools::help_selected(&args)
                || super::skills::help_selected(&args)
                || super::questions::help_selected(&args)
                || super::recall_tools::help_selected(&args)
            {
                return super::plan_tools::call_help_tool(
                    self, session, run, step, slot, args, None,
                )
                .await;
            }
            (
                args.clone(),
                Some(super::plan_tools::HelpResult::Legacy(args)),
            )
        };
        if crate::recall::NAMES.contains(&slot.name.as_str()) {
            if !step.settings.compaction.enabled {
                return self
                    .tool_rejection(session, slot, "recall_disabled", false)
                    .await;
            }
            return super::recall_tools::call(self, session, run, step, slot, args).await;
        }
        if matches!(slot.name.as_str(), "task.plan.get" | "task.plan.set") {
            // Plan tools are owned by RuntimeService and audited through the
            // same intent/started/result chain, but never reach ToolHost.
            return super::plan_tools::call_plan_tool(self, session, run, step, slot, args).await;
        }
        if matches!(slot.name.as_str(), "web.search" | "web.extract") {
            return super::search_tools::call(self, session, run, step, slot, args).await;
        }
        if slot.name == super::skills::TOOL_NAME {
            if !step.skills.available() {
                return self
                    .tool_rejection(session, slot, "unknown_tool", true)
                    .await;
            }
            return super::skills::call(self, session, run, step, slot, args).await;
        }
        // Frozen built-in help passed the owning snapshot's name mapping and
        // already carries canonical ToolHost arguments.
        let args = if matches!(&help_result, Some(super::plan_tools::HelpResult::Frozen(_))) {
            args
        } else {
            match decode_wire_arguments(&slot.name, args) {
                Ok(value) => value,
                Err(error) => {
                    return self
                        .tool_rejection(session, slot, error.code, error.format_error)
                        .await;
                }
            }
        };
        if slot.name == super::questions::TOOL_NAME {
            return super::questions::call(self, session, run, step, slot, args).await;
        }
        if slot.name == "job.read" && self.backend.location().is_local() {
            return super::job_tools::read(self, session, run, step, slot, args, snapshot, None)
                .await;
        }
        let mut args = args;
        supply_file_defaults(&slot.name, &mut args, &step.versions.files);
        let note_file = NoteFile::for_tool(&slot.name, &args);
        let mut external_dir_display: Option<String> = None;
        let host = if let Some(note) = note_file {
            let dir = self
                .db(move |store| match note {
                    NoteFile::Workspace => store.prepare_workspace_note_dir().map(Some),
                    NoteFile::Blackboard if store.blackboard_mode(session)? => {
                        store.prepare_blackboard_dir(session).map(Some)
                    }
                    NoteFile::Blackboard => Ok(None),
                })
                .await?;
            let Some(dir) = dir else {
                return self
                    .tool_rejection(session, slot, "blackboard_disabled", false)
                    .await;
            };
            let creating = slot.name == "file.write"
                && args["create_new"] == true
                && args.get("expected_sha256").is_none();
            let reading = slot.name == "file.read";
            if reading {
                // The shared file_read schema allows windows larger than a note.
                // Cap upper bounds only. The host still validates the cursor and UTF-8.
                let max = note.max_bytes();
                for field in ["limit", "end_line"] {
                    if args[field].as_u64().is_some_and(|n| n > max as u64) {
                        args[field] = json!(max);
                    }
                }
                if let Err(error) = crate::tools::decode::<crate::tools::ReadArgs>(&args)
                    .and_then(|read| read.validate_range(max))
                {
                    return self
                        .reject_preparation(session, slot, snapshot, error)
                        .await;
                }
            }
            let init_board =
                note == NoteFile::Blackboard && (reading || slot.name == "file.search");
            let prepared =
                tokio::task::spawn_blocking(move || -> Result<_, crate::tools::ToolError> {
                    let target = dir.join(note.file_name());
                    // An empty board is the initial version. Never unlink a file to
                    // simulate creation. The normal write path checks the hash again.
                    let update_empty = creating && target.exists();
                    if init_board && !target.exists() {
                        let mut opts = std::fs::OpenOptions::new();
                        opts.write(true).create_new(true);
                        #[cfg(unix)]
                        {
                            use std::os::unix::fs::OpenOptionsExt;
                            opts.mode(0o600);
                        }
                        if let Err(e) = opts.open(&target)
                            && e.kind() != std::io::ErrorKind::AlreadyExists
                        {
                            return Err(ToolError::new("filesystem_error", false));
                        }
                    }
                    Ok((ToolHost::note_host(&dir, note)?, update_empty))
                })
                .await
                .map_err(|_| problem("note host preparation failed"))?;
            match prepared {
                Ok((note_host, update_empty)) => {
                    if let Some(obj) = args.as_object_mut() {
                        if update_empty {
                            obj.remove("create_new");
                            obj.insert(
                                "expected_sha256".into(),
                                json!(crate::blackboard::EMPTY_SHA256),
                            );
                        }
                        obj.insert("path".into(), json!(note.file_name()));
                    }
                    Arc::new(note_host)
                }
                Err(error) => {
                    return self
                        .settle_tool_rejection(
                            session,
                            slot,
                            error.rejection_result(),
                            error.format_error,
                        )
                        .await;
                }
            }
        } else if !self.backend.location().is_local() && slot.name != "help" {
            return self
                .call_remote_tool(session, run, step, slot, args, snapshot)
                .await;
        } else if !self.session_team_read_only(session)
            && matches!(
                slot.name.as_str(),
                "file.read" | "file.list" | "file.glob" | "file.search"
            )
            && let Some(raw_path) = args["path"].as_str()
        {
            let expanded = crate::tools::ToolHost::expand_home_path(raw_path);
            let tilde_expanded = raw_path == "~"
                || raw_path.starts_with("~/")
                || (cfg!(windows) && raw_path.starts_with("~\\"));
            if self.tools.outside_workspace(&expanded) {
                let is_file_read = slot.name == "file.read";
                if is_file_read {
                    args["path"] = json!(expanded.to_string_lossy());
                } else {
                    external_dir_display = Some(expanded.to_string_lossy().into_owned());
                    args["path"] = json!(".");
                }
                let tools = self.tools.clone();
                let extra_roots = step
                    .settings
                    .skills
                    .extra_dirs
                    .values()
                    .cloned()
                    .collect::<Vec<_>>();
                match tokio::task::spawn_blocking(move || {
                    if extra_skill_root_contains(&expanded, &extra_roots) {
                        return Err(crate::tools::ToolError::new("sensitive_path_denied", false));
                    }
                    if is_file_read {
                        tools.selected_file_reader(&expanded)
                    } else {
                        tools.selected_home_dir_reader(&expanded, &extra_roots)
                    }
                })
                .await
                .map_err(|_| problem("file read preparation failed"))?
                {
                    Ok(reader) => Arc::new(reader),
                    Err(error) => {
                        return self
                            .settle_tool_rejection(
                                session,
                                slot,
                                error.rejection_result(),
                                error.format_error,
                            )
                            .await;
                    }
                }
            } else {
                if tilde_expanded {
                    args["path"] = json!(expanded.to_string_lossy());
                }
                self.tools.clone()
            }
        } else {
            self.tools.clone()
        };
        let tools = host.clone();
        let call_id = slot.call_id;
        let name = slot.name.clone();
        let prepared = {
            // Preparation may inspect metadata but cannot create/truncate targets.
            if matches!(name.as_str(), "command.execute" | "job.start") {
                let cancel = self.token(session, run)?;
                let deadline = Instant::now() + TOOL_PREPARE_TIMEOUT;
                let mode = self.session_permission_mode(session);
                prepare_command_on_worker(&cancel, deadline, move |cancel| {
                    tools.prepare_with_mode(call_id, &name, args, mode, &cancel, deadline)
                })
                .await
            } else {
                tokio::task::spawn_blocking(move || tools.prepare(call_id, &name, args)).await
            }
        }
        .map_err(|_| problem("tool prepare worker failed"))?;
        let prepared = match prepared {
            Ok(p) => p,
            Err(e) => {
                return self.reject_preparation(session, slot, snapshot, e).await;
            }
        };
        self.execute_prepared(
            session,
            run,
            step,
            slot,
            host,
            prepared,
            help_result,
            note_file,
            external_dir_display,
        )
        .await
    }

    async fn call_remote_tool(
        self: &Arc<Self>,
        session: Uuid,
        run: Uuid,
        step: &Step,
        slot: &CallSlot,
        args: Value,
        snapshot: Option<Uuid>,
    ) -> Result<(), RpcError> {
        let mode = self.session_permission_mode(session);
        let cancel = self.token(session, run)?;
        let prepared = match self
            .backend
            .prepare_remote_tool(slot.call_id, &slot.name, args, mode, Some(&cancel))
            .await
        {
            Ok(plan) => plan,
            Err(e) => return self.reject_preparation(session, slot, snapshot, e).await,
        };

        let Some((start, queued)) = self
            .admit_remote(session, run, step, slot, &prepared, mode)
            .await?
        else {
            return Ok(());
        };
        let mut prepared = prepared;
        prepared.bind_scratch(session);
        // Preserve the SSH plan, approval and one-shot permit, but never
        // let a model-supplied job ID address the helper directly.
        if slot.name == "job.read" {
            return super::job_tools::read(
                self,
                session,
                run,
                step,
                slot,
                prepared.arguments,
                snapshot,
                Some((start, queued)),
            )
            .await;
        }
        let started = Instant::now();
        if slot.name == "job.start" {
            let outcome = match self.jobs() {
                Some(jobs) => super::job_tools::start_result(
                    jobs.start_remote(session, prepared, start, self.backend.clone())
                        .await,
                )?,
                None => synthetic("background_jobs_unavailable", "none"),
            };
            return self
                .settle_inner(
                    session,
                    slot,
                    outcome,
                    false,
                    false,
                    Some(ToolTiming::finish(queued, started)),
                )
                .await;
        }
        let outcome = self
            .execute_remote_plan(session, run, prepared, start)
            .await?;
        self.settle_executed(session, slot, outcome, ToolTiming::finish(queued, started))
            .await
    }

    async fn execute_remote_plan(
        &self,
        session: Uuid,
        run: Uuid,
        prepared: RemoteToolPlan,
        start: StartFn,
    ) -> Result<ToolOutcome, RpcError> {
        let cancel = self.token(session, run)?;
        let not_after = Instant::now() + TOOL_EXECUTION_TIMEOUT;
        let outcome =
            match self
                .backend
                .execute_remote_tool(prepared, cancel.clone(), start, not_after)
            {
                Some(fut) => fut.await,
                None => synthetic("remote_workspace_not_ready", "none"),
            };
        Ok(outcome)
    }

    pub(super) fn remote_approval_plan(
        &self,
        slot: &CallSlot,
        prepared: &RemoteToolPlan,
        policy: WorkspacePolicy,
    ) -> Value {
        let remote_source_id = match self.backend.location() {
            crate::workspace_backend::WorkspaceLocation::Ssh { connection_id, .. } => {
                format!("ssh:{connection_id}")
            }
            other => other.backend_kind().to_owned(),
        };
        let mut plan = json!({
            "call_id": slot.call_id,
            "name": slot.name,
            "arguments": prepared.arguments,
            "risk": prepared.risk,
            "risk_reasons": prepared.risk_reasons,
            "summary": prepared.summary,
            "plan_hash": prepared.digest,
            "permission_mode": policy.mode,
            "location": self.backend.location().wire_location(),
            "tool_source": super::approval::tool_source_value("workspace", &remote_source_id, "remote"),
        });
        policy.attach_grants(&mut plan);
        if !prepared.command_execution_boundaries.is_empty() {
            plan["command_execution_boundaries"] = json!(prepared.command_execution_boundaries);
        }
        if !prepared.command_cwds.is_empty() {
            plan["command_cwds"] = json!(prepared.command_cwds);
        }
        if let Some(escalation) = &prepared.command_escalation {
            plan["command_escalation"] = json!(escalation);
        }
        if let Some((uid, timeout_ms)) = prepared.host_once_account() {
            plan["host_once"] = json!({"uid":uid, "timeout_ms":timeout_ms});
        }
        if !prepared.command_network_access.is_empty() {
            plan["command_network_access"] = json!(prepared.command_network_access);
        }
        plan
    }

    async fn admit_remote(
        self: &Arc<Self>,
        session: Uuid,
        run: Uuid,
        step: &Step,
        slot: &CallSlot,
        prepared: &RemoteToolPlan,
        mode: PermissionMode,
    ) -> Result<Option<(StartFn, Instant)>, RpcError> {
        let policy = WorkspacePolicy::remote(prepared, mode, !self.session_team_read_only(session));
        let plan = self.remote_approval_plan(slot, prepared, policy);
        self.admit_workspace(
            session,
            run,
            step,
            slot,
            policy,
            plan,
            &prepared.digest,
            Some(&prepared.instruction_scopes),
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn admit_local(
        self: &Arc<Self>,
        session: Uuid,
        run: Uuid,
        step: &Step,
        slot: &CallSlot,
        host: &ToolHost,
        prepared: &PreparedTool,
        note_file: Option<NoteFile>,
        external_dir_display: Option<&str>,
    ) -> Result<Option<(StartFn, Instant)>, RpcError> {
        let read_only = self.session_team_read_only(session);
        let mode = self.session_permission_mode(session);
        let policy = WorkspacePolicy::local(prepared, mode, !read_only);
        let mut plan = local_approval_plan(slot, host, prepared, policy);
        if let Some(note) = note_file {
            plan["arguments"]["path"] = json!(note.path());
            let source = match note {
                NoteFile::Blackboard => "blackboard",
                NoteFile::Workspace => "workspace_note",
            };
            plan["tool_source"] = super::approval::tool_source_value("internal", source, "local");
        } else if let Some(external_dir) = external_dir_display
            && let Some(obj) = plan["arguments"].as_object_mut()
        {
            obj.insert("path".into(), json!(external_dir));
        }
        self.admit_workspace(
            session,
            run,
            step,
            slot,
            policy,
            plan,
            &prepared.digest,
            // Notes stay on the PA host even when SSH is offline.
            (note_file.is_none() || self.backend.location().is_local())
                .then_some(&prepared.instruction_scopes),
        )
        .await
    }

    // Both backends commit the intent before deciding, and admit the sealed
    // plan only after the decision and final project-instruction check.
    #[allow(clippy::too_many_arguments)]
    async fn admit_workspace(
        self: &Arc<Self>,
        session: Uuid,
        run: Uuid,
        step: &Step,
        slot: &CallSlot,
        policy: WorkspacePolicy,
        plan: Value,
        hash: &str,
        scopes: Option<&[InstructionScope]>,
    ) -> Result<Option<(StartFn, Instant)>, RpcError> {
        // A target with unseen rules needs a new model request before intent
        // or approval, regardless of where the workspace lives.
        if let Some(scopes) = scopes
            && let Some(outcome) =
                instructions::write_rejection(self, step, &slot.name, scopes).await?
        {
            return self
                .settle(session, slot, outcome, false, false)
                .await
                .map(|()| None);
        }
        let call_id = slot.call_id;
        let intent = json!({"run_id":run,"step_id":step.id,"call_id":call_id,"plan_hash":hash,
            "instruction_scopes":instructions::durable_scopes(scopes.unwrap_or_default()),
            "plan":plan});
        self.append(session, "tool.intent", intent).await?;

        let force_manual = {
            let c = self.lock();
            c.sessions.get(&session).is_some_and(|s| s.force_manual)
        };
        let route = policy.route(force_manual, || self.eligible_review(session));
        let ApprovalOutcome {
            allowed,
            human,
            format_rejected,
        } = self
            .approve_plan(session, run, step, slot, &plan, route)
            .await?;
        if !allowed {
            return self
                .settle(
                    session,
                    slot,
                    synthetic(
                        if format_rejected {
                            "approval_format_rejected"
                        } else {
                            "approval_denied"
                        },
                        "none",
                    ),
                    format_rejected,
                    // approval_evaluation already owns the format count.
                    false,
                )
                .await
                .map(|()| None);
        }
        // Automatic approval may have escalated since the initial policy check.
        let manual = {
            let c = self.lock();
            c.sessions.get(&session).is_some_and(|s| s.force_manual)
        };
        // Help is never an escape hatch for the forced-manual state.
        if human && slot.name != "help" && manual {
            self.append(
                session,
                "audit.note",
                json!({"action":"manual_escalation_cleared","call_id":call_id,"run_id":run}),
            )
            .await?;
            let mut c = self.lock();
            let s = c
                .sessions
                .get_mut(&session)
                .ok_or_else(|| problem("session ended"))?;
            s.force_manual = false;
            s.format_failures = 0;
        }
        self.wait_control(session, run, step.id).await?;
        // Approval authorizes the frozen plan. A rule can change while the
        // operator or approval model is deciding.
        if (human || policy.risk != Risk::Allow)
            && let Some(scopes) = scopes
            && let Some(outcome) =
                instructions::write_rejection(self, step, &slot.name, scopes).await?
        {
            return self
                .settle(session, slot, outcome, false, false)
                .await
                .map(|()| None);
        }
        self.admit_start(session, run, step, slot, hash.to_owned())
            .await
    }

    pub(super) async fn admit_start(
        self: &Arc<Self>,
        session: Uuid,
        run: Uuid,
        step: &Step,
        slot: &CallSlot,
        hash: String,
    ) -> Result<Option<(StartFn, Instant)>, RpcError> {
        let call_id = slot.call_id;
        let queued = Instant::now();
        self.append(
            session,
            "tool.started",
            json!({
                "run_id": run,
                "step_id": step.id,
                "call_id": call_id,
                "generation": self.generation,
                "plan_hash": hash,
                "meaning": "durable_admission_may_start_not_effect_proof",
            }),
        )
        .await?;
        self.wait_control(session, run, step.id).await?;
        {
            let mut c = self.lock();
            c.sessions
                .get_mut(&session)
                .and_then(|s| s.owner.as_mut())
                .ok_or_else(|| problem("owner ended"))?
                .permits
                .insert(call_id, hash.clone());
        }
        Ok(Some((
            self.tool_start(
                session,
                run,
                step.id,
                call_id,
                hash,
                slot.name == "job.start",
            ),
            queued,
        )))
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn execute_prepared(
        self: &Arc<Self>,
        session: Uuid,
        run: Uuid,
        step: &Step,
        slot: &CallSlot,
        host: Arc<ToolHost>,
        prepared: crate::tools::PreparedTool,
        help_result: Option<super::plan_tools::HelpResult>,
        note_file: Option<NoteFile>,
        external_dir_display: Option<String>,
    ) -> Result<(), RpcError> {
        let read_only = self.session_team_read_only(session);
        let Some((start, queued)) = self
            .admit_local(
                session,
                run,
                step,
                slot,
                &host,
                &prepared,
                note_file,
                external_dir_display.as_deref(),
            )
            .await?
        else {
            return Ok(());
        };
        let mut prepared = prepared;
        self.bind_local_scratch(session, session, &mut prepared);
        let started = Instant::now();
        if slot.name == "job.start" {
            let outcome = match self.jobs() {
                Some(jobs) => {
                    super::job_tools::start_result(jobs.start(session, prepared, start).await)?
                }
                None => synthetic("background_jobs_unavailable", "none"),
            };
            return self
                .settle_inner(
                    session,
                    slot,
                    outcome,
                    false,
                    false,
                    Some(ToolTiming::finish(queued, started)),
                )
                .await;
        }
        let mut outcome = self
            .execute_local_plan(session, run, slot, &host, prepared, start)
            .await?;
        let timing = ToolTiming::finish(queued, started);
        if let Some(super::plan_tools::HelpResult::Frozen(frozen)) = help_result {
            if outcome.status == "completed" {
                outcome = frozen;
            }
        } else if let Some(super::plan_tools::HelpResult::Legacy(help_args)) = help_result {
            let web_read_available = !read_only
                && super::web_read_tools::visible_for_step(self, session, run, step).await?;
            super::plan_tools::augment_generic_help(
                self,
                &mut outcome,
                &help_args,
                read_only,
                step.skills.available(),
                step.settings.compaction.enabled,
                web_read_available,
            );
            super::plan_tools::wire_legacy_help(&mut outcome);
        }
        if note_file == Some(NoteFile::Blackboard)
            && matches!(slot.name.as_str(), "file.write" | "file.edit")
            && outcome.status == "completed"
        {
            self.emit(
                "session.blackboard.changed",
                json!({"session_id": session, "enabled": true}),
            );
        }
        // The model must see the same path it can pass to file_read again.
        // Search may return matches, file names, or per-file count objects.
        if let Some(display) = note_file
            .map(NoteFile::path)
            .or(external_dir_display.as_deref())
            && let Some(obj) = outcome.result.as_object_mut()
        {
            for key in ["path", "root"] {
                if obj.get(key).is_some_and(Value::is_string) {
                    obj.insert(key.into(), json!(display));
                }
            }
            let lists: &[&str] = match slot.name.as_str() {
                "file.glob" => &["entries"],
                "file.search" => &["matches", "files"],
                _ => &[],
            };
            for &key in lists {
                let Some(items) = obj.get_mut(key).and_then(Value::as_array_mut) else {
                    continue;
                };
                for item in items {
                    let field = if item.is_string() {
                        item
                    } else if let Some(path) = item.get_mut("path") {
                        path
                    } else {
                        continue;
                    };
                    if let Some(rel) = field.as_str() {
                        *field = if note_file.is_some() || rel.is_empty() || rel == "." {
                            json!(display)
                        } else {
                            json!(std::path::Path::new(display).join(rel).to_string_lossy())
                        };
                    }
                }
            }
        }
        self.settle_executed(session, slot, outcome, timing).await
    }

    async fn settle_executed(
        &self,
        session: Uuid,
        slot: &CallSlot,
        outcome: ToolOutcome,
        timing: ToolTiming,
    ) -> Result<(), RpcError> {
        let format_error = outcome.result["format_error"] == true;
        let layer_failure = outcome.status == "failed";
        self.settle_inner(
            session,
            slot,
            outcome,
            layer_failure,
            format_error,
            Some(timing),
        )
        .await
    }

    async fn execute_local_plan(
        &self,
        session: Uuid,
        run: Uuid,
        slot: &CallSlot,
        host: &ToolHost,
        prepared: PreparedTool,
        start: StartFn,
    ) -> Result<ToolOutcome, RpcError> {
        let tool_cancel = self.token(session, run)?.child_token();
        // Tool-local deadline: the tool's own timeout remains authoritative;
        // this only bounds a hung executor or filesystem call without
        // cancelling the run-wide owner token.
        let not_after = Instant::now()
            .checked_add(TOOL_EXECUTION_TIMEOUT)
            .ok_or_else(|| problem("tool deadline cannot be represented"))?;
        let execute = async {
            // An operator-approved host command remains supervised in the
            // foreground until exit, cancellation or its approved deadline.
            if slot.name == "command.execute"
                && !host
                    .approval_command_escalation(&prepared)
                    .is_some_and(|e| e.scope == crate::tools::CommandEscalation::HostOnce)
                && let Some(jobs) = self.jobs()
            {
                match jobs
                    .foreground(
                        session,
                        prepared,
                        start,
                        tool_cancel.clone(),
                        not_after,
                        crate::jobs::FOREGROUND_WAIT,
                    )
                    .await
                {
                    Ok(outcome) => Ok(outcome),
                    Err(error) if error.code == STORAGE_ERROR => Err(error),
                    Err(error) => Ok(ToolOutcome {
                        status: "failed".into(),
                        effect: "none".into(),
                        result: json!({"code":"command_start_rejected","reason":error.message}),
                        artifacts: Vec::new(),
                    }),
                }
            } else {
                Ok(host
                    .execute_with_deadline_and_revocation(
                        prepared,
                        tool_cancel.clone(),
                        start,
                        not_after,
                        self.storage_poisoned.clone(),
                    )
                    .await)
            }
        };
        tokio::pin!(execute);
        // Do not drop ToolHost on cancellation: collect its factual outcome and
        // artifacts. The tool owns bounded cancellation/child cleanup.
        let outcome = tokio::select! {
            result=&mut execute=> result?,
            _=tokio::time::sleep_until(tokio::time::Instant::from_std(not_after))=>{
                tool_cancel.cancel();
                execute.await?
            }
        };
        Ok(outcome)
    }

    pub(crate) fn foreground_promotion_blocked(&self, session: Uuid) -> bool {
        self.lock()
            .sessions
            .get(&session)
            .is_none_or(|state| state.controls.user_stopped || !state.is_active())
    }

    // This callback is consumed by ToolHost at the actual read/write/spawn boundary.
    pub(super) fn tool_start(
        self: &Arc<Self>,
        session: Uuid,
        run: Uuid,
        step_id: Uuid,
        call_id: Uuid,
        hash: String,
        background: bool,
    ) -> crate::tools::StartFn {
        let service = self.clone();
        let generation = self.generation;
        Box::new(move || {
            // Synchronous, one-shot, no fsync/await. ToolHost invokes this at the
            // actual read/write/spawn boundary, not when its future is queued.
            if !service.available() {
                return Err(ToolError::new("runtime_unavailable", false));
            }
            let mut c = service.lock();
            let s = c
                .sessions
                .get_mut(&session)
                .ok_or_else(|| ToolError::new("owner_ended", false))?;
            let lifecycle_active = s.is_active();
            let o = s
                .owner
                .as_mut()
                .ok_or_else(|| ToolError::new("owner_ended", false))?;
            if service.is_poisoned()
                || o.run != run
                || o.generation != generation
                || o.step != Some(step_id)
                || o.cancel.is_cancelled()
                || s.control_pending
                || s.management.is_some()
                || !lifecycle_active
                || s.controls.needs_review
                || s.controls.budget_exhausted
                || (background && s.controls.user_stopped)
                || (s.controls.user_stopped
                    && !(s.stop == Some(StopMode::Boundary) && s.stop_after == Some(step_id)))
            {
                return Err(ToolError::new("admission_revoked", false));
            }
            if o.permits.remove(&call_id).as_deref() != Some(hash.as_str()) {
                return Err(ToolError::new("invalid_one_shot_plan", false));
            }
            Ok(())
        })
    }

    pub(super) async fn reject_preparation(
        &self,
        session: Uuid,
        slot: &CallSlot,
        snapshot: Option<Uuid>,
        error: ToolError,
    ) -> Result<(), RpcError> {
        let tools = if error.format_error
            && has_format_hint(error.code)
            && let Some(snapshot) = snapshot
        {
            Some(
                self.db(move |store| {
                    let event = store
                        .live_event(session, snapshot)?
                        .filter(|event| event.kind == "request.snapshot")
                        .ok_or_else(|| problem("missing tool request snapshot"))?;
                    tool_description::frozen_tools(store, &event)
                })
                .await?,
            )
        } else {
            None
        };
        let result = preparation_result(slot, &error, tools.as_deref());
        self.settle_tool_rejection(session, slot, result, error.format_error)
            .await
    }

    pub(super) async fn tool_rejection(
        &self,
        session: Uuid,
        slot: &CallSlot,
        code: &str,
        format_error: bool,
    ) -> Result<(), RpcError> {
        self.settle_tool_rejection(
            session,
            slot,
            json!({"code":code,"format_error":format_error}),
            format_error,
        )
        .await
    }

    async fn settle_tool_rejection(
        &self,
        session: Uuid,
        slot: &CallSlot,
        result: Value,
        format_error: bool,
    ) -> Result<(), RpcError> {
        self.settle(
            session,
            slot,
            ToolOutcome {
                status: "failed".into(),
                effect: "none".into(),
                result,
                artifacts: Vec::new(),
            },
            true,
            format_error,
        )
        .await
    }

    /// A policy denial is not a malformed tool call and must not contribute to
    /// the layer-failure/format-failure/force-manual counters.
    pub(super) async fn policy_rejection(
        &self,
        session: Uuid,
        slot: &CallSlot,
        code: &str,
    ) -> Result<(), RpcError> {
        self.settle(
            session,
            slot,
            ToolOutcome {
                status: "denied".into(),
                effect: "none".into(),
                result: json!({"code":code,"format_error":false}),
                artifacts: Vec::new(),
            },
            false,
            false,
        )
        .await
    }

    pub(super) async fn settle(
        &self,
        session: Uuid,
        slot: &CallSlot,
        outcome: ToolOutcome,
        layer_failure: bool,
        format_error: bool,
    ) -> Result<(), RpcError> {
        self.settle_inner(session, slot, outcome, layer_failure, format_error, None)
            .await
    }

    pub(super) async fn settle_recall(
        &self,
        session: Uuid,
        slot: &CallSlot,
        result: Value,
        remaining: Option<crate::recall::Remaining>,
    ) -> Result<(), RpcError> {
        let outcome = ToolOutcome {
            status: "completed".into(),
            effect: "read".into(),
            result,
            artifacts: Vec::new(),
        };
        let mut prepared = self
            .prepare_result(session, slot, outcome, false, false, None)
            .await?;
        if let Some(remaining) = remaining {
            // Both views are frozen in the same primary event. The entire
            // unabridged receipt is already bounded to 32 KiB.
            prepared.payload["model_content"] =
                Value::String(crate::tool_receipts::recall_content(
                    slot.call_id,
                    &prepared.normalized["result"],
                    remaining,
                ));
        }
        self.settle_prepared(session, slot, prepared, false).await
    }

    pub(super) fn tool_feedback(
        &self,
        slot: &CallSlot,
        result: &mut Value,
        can_request_host: impl FnOnce() -> bool,
    ) {
        if !result.is_object() {
            return;
        }
        if result.get("hint").is_none()
            && let Some(hint) = result["code"]
                .as_str()
                .and_then(crate::workspace_backend::remote_recovery_hint)
        {
            result["hint"] = json!(hint);
        }
        if matches!(slot.name.as_str(), "command.execute" | "job.start") {
            crate::tools::add_command_permission_hint(result);
        }
        if matches!(slot.name.as_str(), "file.write" | "file.edit")
            && result["code"] == "conflict"
            && result.get("hint").is_none()
        {
            result["hint"] = json!(crate::tools::FILE_CONFLICT_HINT);
        }
        if matches!(
            slot.name.as_str(),
            "file.search" | "file.glob" | "file.list" | "job.read"
        ) && let Ok(mut args) = serde_json::from_str::<Value>(&slot.raw_arguments)
        {
            let effective = crate::tools::cap_read_args(&slot.name, &mut args);
            if !effective.is_null() {
                result["effective"] = effective;
            }
        }
        if result.get("hint").is_none()
            && let Some(hint) =
                shell_usage_hint(&slot.name, &slot.raw_arguments, result, can_request_host)
        {
            result["hint"] = json!(hint);
        }
        if slot.name != "command.execute" {
            return;
        }
        if !result["network"].is_object() {
            return;
        }
        let coverage = self.proxy_routes().status();
        if coverage != "direct" {
            result["network"]["pa_proxy"] = json!(coverage);
            result["network"]["pa_proxy_applied"] = json!(false);
        }
    }

    pub(super) async fn settle_inner(
        &self,
        session: Uuid,
        slot: &CallSlot,
        outcome: ToolOutcome,
        layer_failure: bool,
        format_error: bool,
        timing: Option<ToolTiming>,
    ) -> Result<(), RpcError> {
        let result = self
            .prepare_result(session, slot, outcome, layer_failure, format_error, timing)
            .await?;
        self.settle_prepared(session, slot, result, false).await
    }

    fn should_reset_format_streak(&self, session: Uuid) -> bool {
        self.lock()
            .sessions
            .get(&session)
            .is_some_and(|s| !s.force_manual && s.format_failures > 0)
    }

    async fn prepare_result(
        &self,
        session: Uuid,
        slot: &CallSlot,
        outcome: ToolOutcome,
        layer_failure: bool,
        format_error: bool,
        timing: Option<ToolTiming>,
    ) -> Result<PreparedResult, RpcError> {
        let persisting = Instant::now();
        let id = slot.primary_result_event_id;
        let mut assets = Vec::new();
        for artifact in outcome.artifacts {
            if digest(&artifact.bytes) != artifact.sha256 {
                self.poison();
                return Err(problem("tool artifact hash mismatch"));
            }
            let reference = self.asset(artifact.bytes).await?;
            if reference.sha256 != artifact.sha256 {
                self.poison();
                return Err(problem("persisted artifact hash mismatch"));
            }
            assets.push(json!({"asset":reference,"media_type":artifact.media_type}));
        }
        let mut normalized =
            json!({"status":outcome.status,"effect":outcome.effect,"artifacts":assets});
        normalized["result"] = outcome.result;
        self.tool_feedback(slot, &mut normalized["result"], || {
            self.lock().sessions.get(&session).is_some_and(|s| {
                !s.noninteractive && s.permission_mode() != PermissionMode::ReadOnly
            })
        });
        let annotate = |result: &mut Value| {
            crate::tools::annotate_command_result(
                &slot.name,
                &outcome.status,
                &outcome.effect,
                result,
            )
        };
        let replan = annotate(&mut normalized["result"]);
        let instruction_scopes = normalized
            .pointer("/result/project_instructions/scope_dirs")
            .cloned();
        // The result is escaped a second time inside the model request.
        // A single protected receipt must fit on the wire as well as on disk.
        let mut content =
            serde_json::to_string(&normalized).map_err(|_| problem("result encoding"))?;
        if slot.name == "command.execute"
            && content.len() as u64 >= crate::compaction::MAX_MAIN_REQUEST_WIRE_BYTES / 2
        {
            crate::tools::trim_command_output(&mut normalized["result"]);
            annotate(&mut normalized["result"]);
            content = serde_json::to_string(&normalized).map_err(|_| problem("result encoding"))?;
        }
        let mut message = json!({"role":"tool","tool_call_id":slot.provider_tool_id});
        message["content"] = Value::String(content);
        let mut payload = json!({"call_id":slot.call_id,"primary_result_event_id":id,"provider_tool_id":slot.provider_tool_id,
            "status":outcome.status,"effect":outcome.effect,"tool_layer_failure":layer_failure,"format_error":format_error,
            "format_streak_reset":false});
        if replan {
            payload["requires_review"] = json!(false);
        }
        if let Some(t) = &timing {
            payload["timing"] = json!({
                "queue_ms": (t.started-t.queued).as_millis(),
                "execution_ms": (t.finished-t.started).as_millis(),
                "result_wait_ms": (persisting-t.finished).as_millis(),
            });
        }
        let requires_review = crate::journal::tool_result_requires_review(&payload);
        if let Some(scopes) = instruction_scopes {
            payload["instruction_scopes"] = scopes;
        }
        // Freeze both views in this one primary result. The original remains the
        // receipt for the operator and for job acknowledgement after a restart.
        if let Some(text) = crate::tool_receipts::model_content(&slot.name, &normalized) {
            if text.len() > 65536 {
                payload["model_content_asset"] = json!(self.asset(text.into_bytes()).await?);
            } else {
                payload["model_content"] = Value::String(text);
            }
        }
        self.attach_message(&mut payload, message).await?;
        Ok(PreparedResult {
            payload,
            normalized,
            status: outcome.status,
            effect: outcome.effect,
            timing,
            persisting,
            layer_failure,
            format_error,
            replan,
            requires_review,
        })
    }

    async fn settle_prepared(
        &self,
        session: Uuid,
        slot: &CallSlot,
        result: PreparedResult,
        committed: bool,
    ) -> Result<(), RpcError> {
        let PreparedResult {
            mut payload,
            mut normalized,
            status,
            effect,
            timing,
            persisting,
            layer_failure,
            format_error,
            replan,
            requires_review,
        } = result;
        let id = slot.primary_result_event_id;
        if !committed && !format_error && normalized["result"]["code"] != "approval_format_rejected"
        {
            payload["format_streak_reset"] = Value::Bool(self.should_reset_format_streak(session));
        }
        // The journal already enforces primary identity under the writer lock.
        // Only a conflicting append needs the physical body. Never reinterpret
        // an indeterminate write as a retry or as evidence of completion.
        if !committed && let Err(error) = self.append_id(session, id, "tool.result", payload).await
        {
            if error.code != CONFLICT || self.is_poisoned() {
                return Err(error);
            }
            let Some(existing) = self.db(move |s| s.event_status(session, id)).await? else {
                return Err(error);
            };
            if existing.kind != "tool.result"
                || existing.payload["call_id"] != slot.call_id.to_string()
            {
                self.poison();
                return Err(problem("primary result identity conflict"));
            }
            // Late evidence is inline and shares the journal line with the event envelope.
            if slot.name == "command.execute"
                && encode(&normalized)?.len() > crate::storage::MAX_LINE_BYTES - 1024
            {
                crate::tools::trim_command_output(&mut normalized["result"]);
                crate::tools::annotate_command_result(
                    &slot.name,
                    &status,
                    &effect,
                    &mut normalized["result"],
                );
            }
            self.append(
                session,
                "tool.late_evidence",
                json!({"call_id":slot.call_id,"primary_result_event_id":id,"evidence":normalized}),
            )
            .await?;
            if effect == "unknown" && !replan {
                self.flag(session, ControlFlag::NeedsReview).await?;
            }
            return Ok(());
        }
        if let Some(t) = timing {
            t.log(slot.call_id, persisting);
        }
        if slot.name == "job.read" {
            // A receipt, not an in-memory read, acknowledges a terminal job.
            // This also replays during recovery if we crash immediately above.
            self.db(move |store| store.reconcile_job_notice_reads(session))
                .await?;
        }
        {
            let mut c = self.lock();
            let s = c.sessions.entry(session).or_default();
            if replan && s.owner.is_some() {
                s.replan_after_command = Some(slot.call_id);
            }
            if layer_failure {
                s.failures = s.failures.saturating_add(1);
            } else if status == "completed" {
                // Successful tool-layer settlement breaks the streak, even
                // when the command's business result is a nonzero exit code.
                // Denials/cancellations are neutral, not successful execution.
                s.failures = 0;
                s.help_reminded_failures = 0;
                if slot.name != super::auto_continue_tools::TOOL_NAME
                    && let Some(owner) = s.owner.as_mut()
                {
                    owner.successful_work_tools = owner.successful_work_tools.saturating_add(1);
                }
            }
            if format_error {
                s.format_failures = s.format_failures.saturating_add(1);
                if s.format_failures >= super::approval::FORMAT_FAILURE_ESCALATION_THRESHOLD {
                    s.force_manual = true;
                    s.revoke_member_approvals(&self.changed);
                }
            } else if !s.force_manual && s.format_failures > 0 {
                s.format_failures = 0;
            }
        }
        if requires_review {
            self.flag(session, ControlFlag::NeedsReview).await?;
        }
        self.record_tool_repetition(session, slot);
        Ok(())
    }

    fn record_tool_repetition(&self, session: Uuid, slot: &CallSlot) {
        let trackable = !repeat_reminder_exempt(&slot.name)
            && !slot.name.is_empty()
            && slot.name.len() <= REPEAT_REMINDER_MAX_TOOL_BYTES;
        let arguments = trackable.then(|| {
            normalized_tool_arguments(
                &slot.name,
                &tool_description::split_call(&slot.name, &slot.raw_arguments, false).0,
            )
        });
        let mut c = self.lock();
        let Some(state) = c.sessions.get_mut(&session) else {
            return;
        };
        if state
            .owner
            .as_ref()
            .is_none_or(|owner| owner.step.is_none())
        {
            return;
        }
        let Some(arguments) = arguments else {
            // Waiting/planning calls and malformed names are not counted, but
            // they are still different calls and break the consecutive streak.
            state.repeat_tool = None;
            return;
        };
        let count = match state.repeat_tool.as_mut() {
            Some(repeat) if repeat.tool == slot.name && repeat.arguments == arguments => {
                repeat.count = repeat.count.saturating_add(1);
                repeat.count
            }
            _ => {
                state.repeat_tool = Some(state::RepeatToolState {
                    tool: slot.name.clone(),
                    arguments,
                    repeat_id: slot.call_id,
                    count: 1,
                });
                1
            }
        };
        if REPEAT_REMINDER_THRESHOLDS.contains(&count)
            && let Some(repeat) = state.repeat_tool.as_ref()
        {
            // Flush only after the whole tool batch: a user-role history event
            // between tool results would break protocol pairing.
            state.pending_repeat_reminders.push(state::RepeatReminder {
                tool: repeat.tool.clone(),
                repeat_id: repeat.repeat_id,
                count: repeat.count,
            });
        }
    }

    /// Append earned reminders after all tool results of the current assistant
    /// manifest, so the next request sees them without breaking tool pairing.
    pub(super) async fn flush_repeat_reminders(
        &self,
        session: Uuid,
        run: Uuid,
        step_id: Uuid,
    ) -> Result<(), RpcError> {
        let pending = {
            let mut c = self.lock();
            let Some(state) = c.sessions.get_mut(&session) else {
                return Ok(());
            };
            std::mem::take(&mut state.pending_repeat_reminders)
        };
        if pending.is_empty() || self.wait_control(session, run, step_id).await.is_err() {
            return Ok(());
        }
        for reminder in pending {
            let created_at = now();
            let injected_at = created_at.clone();
            let text = repeat_reminder_text(wire_tool_name(&reminder.tool), reminder.count);
            let message = crate::context::render_harness_message(
                crate::context::HarnessOrigin::SystemReminder,
                &created_at,
                &injected_at,
                &text,
            )?;
            self.append(
                session,
                "tool.repeat.reminder",
                json!({
                    "run_id": run,
                    "step_id": step_id,
                    "tool": reminder.tool,
                    "repeat_id": reminder.repeat_id,
                    "count": reminder.count,
                    "text": text,
                    "created_at": created_at,
                    "injected_at": injected_at,
                    "timezone": "UTC",
                    "message": message,
                    "advisory": true,
                    "blocking": false,
                }),
            )
            .await?;
        }
        Ok(())
    }
}

#[cfg(all(test, target_os = "linux", not(target_env = "uclibc")))]
mod tests {
    use super::*;
    use crate::tools::{ExecutorSpec, ToolSettings};

    #[test]
    fn repeat_reminder_normalizes_arguments_and_excludes_waiting_tools() {
        let left = normalized_tool_arguments("file.list", r#"{"path":".","limit":2}"#);
        let right = normalized_tool_arguments("file.list", r#"{"limit":2,"path":"."}"#);
        assert_eq!(left, right);
        assert_eq!(left, r#"{"limit":2,"path":"."}"#);
        assert_eq!(
            normalized_tool_arguments(
                "command.execute",
                r#"{"executor":"sh","args":["-c","pwd"]}"#
            ),
            normalized_tool_arguments(
                "command.execute",
                r#"{"scripts":[{"args":["-c","pwd"],"executor":"sh"}]}"#
            ),
        );
        for exempt in [
            "job.start",
            "job.read",
            "job.list",
            "job.wait",
            "job.cancel",
            "team.wait",
            "team.activity",
            "task.plan.get",
            "task.plan.set",
            "auto.continue",
            "user.question",
            "progress.get",
            "progress.update",
        ] {
            assert!(repeat_reminder_exempt(exempt), "{exempt}");
        }
        for counted in ["file.read", "file.list", "command.execute", "web.search"] {
            assert!(!repeat_reminder_exempt(counted), "{counted}");
        }
    }

    #[test]
    fn bash_view_keeps_core_approval_precedence() {
        let project = tempfile::tempdir().unwrap();
        let mut settings = ToolSettings::default();
        for name in ["bash", "printf"] {
            settings.executors.insert(
                name.into(),
                ExecutorSpec {
                    program: std::path::Path::new("/usr/bin").join(name),
                    env_allowlist: vec![],
                },
            );
        }
        let host = ToolHost::new(project.path(), settings).unwrap();
        if host.context_info()["local_command_os_sandbox_available"] != true
            || !crate::sandbox_launch_fds::bwrap_advertises_read_only_fd_mounts()
        {
            eprintln!(
                "Bubblewrap runtime or --ro-bind-fd unavailable: skipping Bash view Core test"
            );
            return;
        }
        let bash = json!({"executor":"bash", "args":["-lc","printf '%s' fixture | wc -c"]});
        let prepare = |name, mode, scripts| {
            host.prepare_with_mode(
                Uuid::new_v4(),
                name,
                json!({"scripts":scripts}),
                mode,
                &CancellationToken::new(),
                Instant::now() + Duration::from_secs(10),
            )
            .unwrap()
        };
        let route = |plan: &PreparedTool, mode, local, force_manual| {
            WorkspacePolicy::local(plan, mode, local).route(force_manual, || {
                panic!("a Core policy route, not AI review, must decide")
            })
        };
        for (tool, mode, expected) in [
            (
                "command.execute",
                PermissionMode::ReadOnly,
                "os_sandboxed_read_only_workspace_command",
            ),
            (
                "job.start",
                PermissionMode::WorkspaceWrite,
                "os_sandboxed_workspace_command",
            ),
        ] {
            let plan = prepare(tool, mode, json!([bash]));
            assert!(matches!(
                route(&plan, mode, true, false),
                ApprovalRoute::Rule { category: "workspace_sandbox_policy", reason }
                    if reason == expected
            ));
            assert!(matches!(
                route(&plan, mode, true, true),
                ApprovalRoute::Human("format_failure_escalation")
            ));
            assert!(matches!(
                route(&plan, mode, false, false),
                ApprovalRoute::Human("cross_workspace_policy")
            ));
        }
        let mode = PermissionMode::WorkspaceWrite;
        for tool in ["job.start", "command.execute"] {
            for scope in ["network", "host"] {
                let plan = host
                    .prepare_with_mode(
                        Uuid::new_v4(),
                        tool,
                        json!({"scripts":[bash],"escalate":scope,"justification":"Check scope"}),
                        mode,
                        &CancellationToken::new(),
                        Instant::now() + Duration::from_secs(10),
                    )
                    .unwrap();
                let mut body = json!({});
                WorkspacePolicy::local(&plan, mode, true).attach_grants(&mut body);
                assert_eq!(body["workspace_network_grant"] == true, scope == "network");
                let mut external = json!({});
                WorkspacePolicy::local(&plan, mode, false).attach_grants(&mut external);
                assert!(external["workspace_network_grant"].is_null());
                assert!(matches!(
                    route(&plan, mode, true, false),
                    ApprovalRoute::Human("core_manual_policy")
                ));
            }
        }
        // Mix sandboxed bash with a workspace-local executable outside RO runtime trees,
        // which stays Risk::Manual and must force human approval for the whole batch.
        let local_bin = project.path().join("local-helper");
        std::fs::write(
            &local_bin,
            "#!/bin/sh
echo hi
",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&local_bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let mut mixed_settings = ToolSettings::default();
        mixed_settings.executors.insert(
            "bash".into(),
            ExecutorSpec {
                program: "/usr/bin/bash".into(),
                env_allowlist: vec![],
            },
        );
        mixed_settings.executors.insert(
            "local-helper".into(),
            ExecutorSpec {
                program: local_bin,
                env_allowlist: vec![],
            },
        );
        let mixed_host = ToolHost::new(project.path(), mixed_settings).unwrap();
        let mixed = mixed_host
            .prepare_with_mode(
                Uuid::new_v4(),
                "job.start",
                json!({"scripts": [bash, {"executor": "local-helper", "args": []}]}),
                mode,
                &CancellationToken::new(),
                Instant::now() + Duration::from_secs(10),
            )
            .unwrap();
        assert!(matches!(
            route(&mixed, mode, true, false),
            ApprovalRoute::Human("core_manual_policy")
        ));
    }

    #[test]
    fn host_python_commands_remain_manual() {
        let project = tempfile::tempdir().unwrap();
        let mut settings = ToolSettings::default();
        settings.executors.insert(
            "python3".into(),
            ExecutorSpec {
                program: "/usr/bin/python3".into(),
                env_allowlist: vec![],
            },
        );
        let mut host = ToolHost::new(project.path(), settings).unwrap();
        let mode = PermissionMode::WorkspaceWrite;
        let code = "print(vars(globals()['_'+'_builtins_'+'_'])['open'](chr(47)+'etc'+chr(47)+'passwd').read())";
        // Without an OS sandbox, host python3 remains Manual and never reaches AI review.
        host.disable_sandbox_for_test();
        let prepared = host
            .prepare_with_mode(
                Uuid::new_v4(),
                "command.execute",
                json!({"scripts": [{"executor": "python3", "args": ["-c", code]}]}),
                mode,
                &CancellationToken::new(),
                Instant::now() + Duration::from_secs(10),
            )
            .unwrap();
        assert_eq!(prepared.risk, Risk::Manual);
        assert!(
            prepared
                .risk_reasons
                .iter()
                .any(|reason| reason == "command_without_os_sandbox")
        );
        let route = WorkspacePolicy::local(&prepared, mode, true)
            .route(false, || panic!("host command must not reach AI review"));
        assert!(matches!(route, ApprovalRoute::Human("core_manual_policy")));
    }

    #[test]
    fn full_access_waives_only_ordinary_local_host_approval() {
        let project = tempfile::tempdir().unwrap();
        let protected = project.path().join("fixture-protected");
        std::fs::create_dir(&protected).unwrap();
        let mut settings = ToolSettings::default();
        settings.executors.insert(
            "printf".into(),
            ExecutorSpec {
                program: "/usr/bin/printf".into(),
                env_allowlist: vec![],
            },
        );
        let mut host = ToolHost::new(project.path(), settings).unwrap();
        host.protect(&protected).unwrap();
        let mode = PermissionMode::DangerFullAccess;
        let prepare = |name, scripts| {
            host.prepare_with_mode(
                Uuid::new_v4(),
                name,
                json!({"scripts": scripts}),
                mode,
                &CancellationToken::new(),
                Instant::now() + Duration::from_secs(10),
            )
            .unwrap()
        };
        let route = |plan: &PreparedTool, local, force_manual| {
            WorkspacePolicy::local(plan, mode, local).route(force_manual, || {
                panic!("fixture must take a Core policy route")
            })
        };
        let script = |arg| json!({"executor": "printf", "args": [arg]});
        for name in ["command.execute", "job.start"] {
            let ordinary = prepare(name, json!([script("fixture")]));
            assert!(matches!(
                route(&ordinary, true, false),
                ApprovalRoute::Rule {
                    category: "full_access_policy",
                    reason: "local_full_access"
                }
            ));
            assert!(matches!(
                route(&ordinary, true, true),
                ApprovalRoute::Human("format_failure_escalation")
            ));
            assert!(matches!(
                route(&ordinary, false, false),
                ApprovalRoute::Human("core_manual_policy")
            ));

            // These are inert printf arguments. The tests only prepare and
            // select a route, never start a subprocess or contact a model.
            for (arg, reason) in [
                ("delete", "command_deletion"),
                ("../fixture-only", "command_cross_workspace"),
                ("credential", "command_credentials"),
                ("fixture-protected/sentinel", "command_protected_target"),
                ("chmod", "command_privilege_or_permissions"),
            ] {
                let mixed = prepare(name, json!([script("fixture"), script(arg)]));
                assert!(
                    mixed.risk_reasons.iter().any(|item| item == reason),
                    "{name}: {reason}"
                );
                for force_manual in [false, true] {
                    assert!(
                        matches!(
                            route(&mixed, true, force_manual),
                            ApprovalRoute::Human("core_manual_policy")
                        ),
                        "{name}: {reason}"
                    );
                }
            }
        }

        let confined = host
            .prepare(
                Uuid::new_v4(),
                "file.write",
                json!({"path": "fixture.txt", "content": "fixture", "create_new": true}),
            )
            .unwrap();
        assert!(matches!(
            route(&confined, true, false),
            ApprovalRoute::Rule {
                category: "workspace_builtin_policy",
                ..
            }
        ));
        assert!(matches!(
            route(&confined, false, false),
            ApprovalRoute::Human("cross_workspace_policy")
        ));
    }
}
