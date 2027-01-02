//! Read-only model access. Git runs on the workspace host.
use super::*;
pub(crate) use pa_plugin_protocol::git_read::DiffQuery;

pub(crate) fn definition() -> Value {
    json!({"type":"function","function":{"name":GIT_DIFF_TOOL,
        "description":"List changes (optional group) or compare base to head (default HEAD). Pass path for a patch, optionally hunk (1-based @@). Continue with hunk=next_hunk or offset=next_offset.",
        "parameters":{"type":"object","additionalProperties":false,"properties":{
            "base":{"type":"string","minLength":1},
            "head":{"type":"string","minLength":1},
            "group":{"type":"string","enum":["staged","unstaged","untracked"]},
            "path":{"type":"string","minLength":1},
            "offset":{"type":"integer","minimum":0},
            "hunk":{"type":"integer","minimum":1}
        }}
    }})
}

pub(crate) fn parse(arguments: &Value) -> Result<DiffQuery, ToolError> {
    let query: DiffQuery = decode(arguments)?;
    query.validate().map_err(format_err)?;
    if query
        .path
        .as_deref()
        .is_some_and(|p| p.split('/').any(secret_component))
    {
        return Err(err("sensitive_path_denied"));
    }
    Ok(query)
}

pub(crate) fn scopes(query: &DiffQuery) -> Vec<InstructionScope> {
    let dir = query
        .path
        .as_deref()
        .and_then(|p| p.rsplit_once('/'))
        .map_or(".", |(dir, _)| dir);
    vec![InstructionScope {
        kind: InstructionScopeKind::Read,
        dir: dir.into(),
    }]
}

pub(crate) fn success(result: Value) -> ToolOutcome {
    ToolOutcome {
        status: "completed".into(),
        result,
        effect: "read".into(),
        artifacts: Vec::new(),
    }
}

pub(crate) fn feedback(mut outcome: ToolOutcome) -> ToolOutcome {
    let hint = match outcome.result["code"].as_str() {
        Some("git_group_required") => {
            "This path has multiple changes. Pass the group shown by git_diff."
        }
        Some("git_invalid_path") => "List changes without path, then pass the exact returned path.",
        Some("git_invalid_revision") => {
            "Use an existing local commit, branch or tag. Omit group when comparing revisions."
        }
        Some("invalid_range") => {
            "Start at offset 0. Continue with next_offset or next_hunk from the same comparison."
        }
        _ => return outcome,
    };
    outcome.result["hint"] = json!(hint);
    outcome
}

#[cfg(any(all(target_os = "linux", not(target_env = "uclibc")), windows))]
pub(super) async fn execute(
    host: ToolHost,
    query: DiffQuery,
    admit: impl FnOnce() -> Result<(), ToolError> + Send + 'static,
) -> ToolOutcome {
    let result = tokio::task::spawn_blocking(move || {
        admit()?;
        let root = host
            .workspace_root()
            .canonicalize()
            .map_err(|_| err("git_not_repository"))?;
        let protected = host.snapshot_protected_paths()?;
        if protected(&root.join(".git")) {
            return Err(err("harness_path_protected"));
        }
        pa_plugin_protocol::git_read::query_diff(&root, &query, |path| {
            !path.split('/').any(secret_component)
                && crate::workspace_files::check_git_path(&root, path, &|p| Ok(protected(p)))
                    .is_ok()
        })
        .map_err(err)
    })
    .await;
    match result {
        Ok(Ok(value)) => success(value),
        Ok(Err(error)) if error.code == "cancelled" => cancelled("none"),
        Ok(Err(error)) => feedback(failure(error, "none")),
        Err(_) => failure(err("worker_lost"), "none"),
    }
}

#[cfg(all(
    test,
    any(all(target_os = "linux", not(target_env = "uclibc")), windows)
))]
#[tokio::test]
async fn git_diff_respects_read_access_and_does_not_change_the_index() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let init = std::process::Command::new("git")
        .current_dir(root)
        .args(["init", "-q"])
        .output();
    if init
        .as_ref()
        .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
    {
        return;
    }
    assert!(init.unwrap().status.success());
    let secret = root.join("private.txt");
    std::fs::write(&secret, "protected").unwrap();
    std::fs::write(root.join(".env"), "hidden").unwrap();
    std::fs::write(root.join("visible.txt"), "visible\n").unwrap();
    let mut host = ToolHost::new(root, ToolSettings::default()).unwrap();
    host.protect(&secret).unwrap();
    let prepare = |args| host.prepare(Uuid::new_v4(), GIT_DIFF_TOOL, args);
    let read = |args| {
        let plan = prepare(args).unwrap();
        assert_eq!(plan.risk, Risk::Allow);
        host.execute(plan, CancellationToken::new(), Box::new(|| Ok(())))
    };
    let list = read(json!({})).await;
    assert_eq!(list.status, "completed", "{:?}", list.result);
    assert_eq!(list.effect, "read");
    assert_eq!(list.result["files"].as_array().unwrap().len(), 1);
    assert_eq!(list.result["files"][0]["path"], "visible.txt");
    let patch = read(json!({"path":"visible.txt"})).await;
    assert!(patch.result["patch"].as_str().unwrap().contains("+visible"));
    let first = read(json!({"path":"visible.txt","hunk":1})).await;
    assert_eq!(first.result["patch"], patch.result["patch"]);
    assert_eq!(first.result["hunk"], 1);
    assert_eq!(read(json!({"path":"private.txt"})).await.status, "failed");
    assert_eq!(
        read(json!({"path":"private.txt","hunk":1})).await.status,
        "failed"
    );
    assert_eq!(
        prepare(json!({"hunk":1})).unwrap_err().code,
        "invalid_range"
    );
    assert_eq!(
        prepare(json!({"path":"visible.txt","hunk":1,"offset":1}))
            .unwrap_err()
            .code,
        "invalid_range"
    );
    assert_eq!(
        prepare(json!({"path":".env"})).unwrap_err().code,
        "sensitive_path_denied"
    );
    assert_eq!(
        prepare(json!({"head":"HEAD"})).unwrap_err().code,
        "git_invalid_revision"
    );
    assert!(!root.join(".git/index").exists());
}
