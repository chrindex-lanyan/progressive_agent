const BASH_VIEW_BOUNDARY: &str = "bubblewrap_read_only_workspace_view";
const BASH_VIEW_REASON: &str = "os_sandboxed_read_only_workspace_command";
const BASH_WORKSPACE_BOUNDARY: &str = "bubblewrap_writable_bash_workspace";
const BASH_CWD_BOUNDARY: &str = "bubblewrap_writable_bash_cwd_only";

fn bash_view_host(root: &Path, probe: Option<bool>) -> ToolHost {
    let mut settings = ToolSettings::default();
    for (name, program, env_allowlist) in [
        (
            "trusted-shell",
            PathBuf::from("/usr/bin/bash"),
            vec!["PATH".into()],
        ),
        ("other-shell", PathBuf::from("/usr/bin/sh"), vec![]),
        ("make", PathBuf::from("/usr/bin/make"), vec![]),
        ("printf", PathBuf::from("/usr/bin/printf"), vec![]),
    ] {
        settings.executors.insert(
            name.into(),
            ExecutorSpec {
                program,
                env_allowlist,
            },
        );
    }
    let mut host = ToolHost::new(root, settings).unwrap();
    Arc::get_mut(&mut host.inner).unwrap().sandbox_probe_ready = probe;
    host
}

fn bash_view_item(flag: &str, source: &str, cwd: &str) -> Value {
    json!({"executor":"trusted-shell", "args":[flag,source], "cwd":cwd})
}

fn local_host_once(
    host: &ToolHost,
    mode: PermissionMode,
    args: Value,
) -> Result<PreparedTool, ToolError> {
    host.prepare_with_mode(
        Uuid::new_v4(),
        "command.execute",
        args,
        mode,
        &CancellationToken::new(),
        std::time::Instant::now() + Duration::from_secs(5),
    )
}

#[test]
fn host_once_local_requires_explicit_permission_and_one_foreground_command() {
    let root = tempfile::tempdir().unwrap();
    let host = bash_view_host(root.path(), Some(false));
    let item = bash_view_item("-c", "true", ".");
    let args = json!({
        "scripts":[item], "escalate":"host_once", "justification":"Check account access"
    });
    let mode = PermissionMode::WorkspaceWrite;
    assert_eq!(
        host.prepare(Uuid::new_v4(), "command.execute", args.clone())
            .unwrap_err()
            .code,
        "read_only_host_escalation_denied"
    );
    assert_eq!(
        local_host_once(&host, PermissionMode::ReadOnly, args.clone())
            .unwrap_err()
            .code,
        "read_only_host_escalation_denied"
    );
    assert_eq!(
        host.prepare_with_mode(
            Uuid::new_v4(),
            "job.start",
            args.clone(),
            mode,
            &CancellationToken::new(),
            std::time::Instant::now() + Duration::from_secs(5),
        )
        .unwrap_err()
        .code,
        "host_once_requires_single_command"
    );
    let mut batch = args.clone();
    batch["scripts"] = json!([item, item]);
    let mut with_env = args;
    with_env["scripts"][0]["env"] = json!({"PATH":"/tmp"});
    for (invalid, code) in [
        (batch, "host_once_requires_single_command"),
        (with_env, "host_once_env_unsupported"),
        (
            json!({"scripts":[item], "escalate":"host_once"}),
            "escalation_justification_required",
        ),
    ] {
        assert_eq!(
            local_host_once(&host, mode, invalid).unwrap_err().code,
            code
        );
    }
}

#[test]
fn host_once_local_is_always_manual_and_binds_account_and_timeout() {
    let root = tempfile::tempdir().unwrap();
    let host = bash_view_host(root.path(), Some(false));
    let uid = pa_linux_sandbox::host_env::effective_uid();
    for (mode, outer, item_timeout, expected) in [
        (PermissionMode::WorkspaceWrite, Some(1000), 2000, 1000),
        (PermissionMode::DangerFullAccess, Some(1000), 500, 500),
        (PermissionMode::WorkspaceWrite, None, 240_000, 240_000),
    ] {
        let mut item = bash_view_item("-c", "true", ".");
        item["timeout_ms"] = json!(item_timeout);
        let mut args = json!({
            "scripts":[item],
            "escalate":"host_once", "justification":"Use the local development environment"
        });
        if let Some(timeout) = outer {
            args["timeout_ms"] = json!(timeout);
        }
        let plan = local_host_once(&host, mode, args.clone()).unwrap();
        assert_eq!(plan.arguments, args);
        assert_eq!(plan.risk, Risk::Manual);
        assert!(plan.command_authority().is_none());
        assert!(!plan.allows_full_access_host_command());
        assert_eq!(host.approval_host_once(&plan), Some((uid, expected)));
        assert_eq!(host.approval_command_network_access(&plan).unwrap(), [true]);
        assert_eq!(
            host.approval_command_execution_boundaries(&plan).unwrap(),
            ["host_no_os_sandbox"]
        );
        let sealed = plan_binding(&plan.plan);
        assert_eq!(sealed["scripts"][0]["host_once_uid"], uid);
        assert_eq!(sealed["scripts"][0]["env"], json!({}));
    }
    let ordinary = permission_prepare(
        &host,
        "command.execute",
        PermissionMode::DangerFullAccess,
        json!([bash_view_item("-c", "true", ".")]),
    )
    .unwrap();
    assert_eq!(host.approval_host_once(&ordinary), None);
    assert!(
        plan_binding(&ordinary.plan)["scripts"][0]
            .get("host_once_uid")
            .is_none()
    );
}

#[tokio::test]
async fn host_once_local_rechecks_after_admission_and_does_not_change_subsequent_plans() {
    let root = tempfile::tempdir().unwrap();
    let host = bash_view_host(root.path(), Some(false));
    let work = root.path().join("src");
    std::fs::create_dir(&work).unwrap();
    let mode = PermissionMode::WorkspaceWrite;
    let item = bash_view_item("-c", "printf '%s' \"$EUID\" > approved", "src");
    let prepare = || {
        local_host_once(
            &host,
            mode,
            json!({
                "scripts":[item], "escalate":"host_once",
                "justification":"Access the user environment"
            }),
        )
        .unwrap()
    };
    let cancel = CancellationToken::new();
    let outcome = host
        .execute(
            prepare(),
            cancel.clone(),
            Box::new(move || {
                cancel.cancel();
                Ok(())
            }),
        )
        .await;
    assert_eq!(outcome.status, "cancelled");
    assert_eq!(outcome.effect, "none");
    assert!(!work.join("approved").exists());
    let moved = root.path().join("moved");
    let src = work.clone();
    let outcome = host
        .execute(
            prepare(),
            CancellationToken::new(),
            Box::new(move || {
                std::fs::rename(&src, moved).unwrap();
                std::fs::create_dir(src).unwrap();
                Ok(())
            }),
        )
        .await;
    assert_eq!(outcome.effect, "none");
    assert_eq!(outcome.result["code"], "conflict");
    assert!(!root.path().join("moved/approved").exists());
    assert!(!work.join("approved").exists());
    let outcome = host
        .execute(prepare(), CancellationToken::new(), Box::new(|| Ok(())))
        .await;
    assert_eq!(
        outcome.result["business_success"], true,
        "{}",
        outcome.result
    );
    assert_eq!(
        outcome.result["scripts"][0]["execution_boundary"],
        "host_no_os_sandbox"
    );
    assert_eq!(
        outcome.result["network"],
        json!({"execution":"local","isolated":false})
    );
    assert_eq!(
        std::fs::read_to_string(work.join("approved")).unwrap(),
        pa_linux_sandbox::host_env::effective_uid().to_string()
    );
    assert_eq!(
        permission_prepare(&host, "command.execute", mode, json!([item]))
            .unwrap_err()
            .code,
        "workspace_sandbox_unavailable"
    );
}

#[tokio::test]
async fn host_once_local_keeps_leader_status_when_a_descendant_holds_the_pipes() {
    let root = tempfile::tempdir().unwrap();
    let host = bash_view_host(root.path(), Some(false));
    for exit in [0, 7] {
        let command = format!("/bin/sleep 2 & printf done; printf note >&2; exit {exit}");
        let plan = local_host_once(
            &host,
            PermissionMode::WorkspaceWrite,
            json!({
                "scripts":[bash_view_item("-c", &command, ".")],
                "timeout_ms":500, "escalate":"host_once",
                "justification":"Check foreground output after the shell exits"
            }),
        )
        .unwrap();
        let outcome = host
            .execute(plan, CancellationToken::new(), Box::new(|| Ok(())))
            .await;
        let row = &outcome.result["scripts"][0];
        assert_eq!(outcome.effect, "confirmed", "{}", outcome.result);
        assert_eq!(row["exit_code"], exit);
        assert_eq!(row["business_success"], exit == 0);
        assert_eq!(row["timed_out"], false);
        assert_eq!(row["reaped"], true);
        assert_eq!(row["stdout"]["preview"], "done");
        assert_eq!(row["stderr"]["preview"], "note");
        assert_eq!(outcome.result["output_complete"], true);
    }
}

#[tokio::test]
async fn host_once_local_marks_only_a_pipe_still_held_by_another_group_incomplete() {
    let root = tempfile::tempdir().unwrap();
    let host = bash_view_host(root.path(), Some(false));
    // Bash job control places this short-lived sleeper in its own group.
    let command = "set -m; /bin/sleep 0.75 2>/dev/null & printf done";
    let plan = local_host_once(
        &host,
        PermissionMode::WorkspaceWrite,
        json!({
            "scripts":[bash_view_item("-c", command, ".")],
            "timeout_ms":500, "escalate":"host_once", "justification":"Check output drain"
        }),
    )
    .unwrap();
    let outcome = host
        .execute(plan, CancellationToken::new(), Box::new(|| Ok(())))
        .await;
    let row = &outcome.result["scripts"][0];
    assert_eq!(outcome.effect, "confirmed", "{}", outcome.result);
    assert_eq!(row["exit_code"], 0);
    assert_eq!(row["stdout"]["preview"], "done");
    assert_eq!(row["stdout"]["complete"], false);
    assert_eq!(row["stdout_truncated"], true);
    assert_eq!(row["stderr"]["complete"], true);
    assert_eq!(row["stderr_truncated"], false);
    assert_eq!(outcome.result["output_complete"], false);
}

#[tokio::test]
async fn host_once_local_deadline_reaps_the_process_without_replay() {
    let root = tempfile::tempdir().unwrap();
    let host = bash_view_host(root.path(), Some(false));
    let plan = local_host_once(
        &host,
        PermissionMode::WorkspaceWrite,
        json!({
            "scripts":[bash_view_item("-c", "printf x >> once; exec /bin/sleep 10", ".")],
            "timeout_ms":500, "escalate":"host_once", "justification":"Test the foreground deadline"
        }),
    )
    .unwrap();
    let outcome = host
        .execute(plan, CancellationToken::new(), Box::new(|| Ok(())))
        .await;
    assert_eq!(outcome.effect, "unknown");
    assert_eq!(outcome.result["code"], "timeout");
    assert_eq!(outcome.result["scripts"][0]["reaped"], true);
    assert_eq!(
        std::fs::read_to_string(root.path().join("once")).unwrap(),
        "x"
    );
}

#[test]
fn bash_view_exact_shape_and_local_explicit_modes() {
    let root = tempfile::tempdir().unwrap();
    let mut host = bash_view_host(root.path(), Some(true));
    for (tool, mode, flag, reason, boundary) in [
        (
            "command.execute",
            PermissionMode::ReadOnly,
            "-c",
            BASH_VIEW_REASON,
            BASH_VIEW_BOUNDARY,
        ),
        (
            "job.start",
            PermissionMode::WorkspaceWrite,
            "-lc",
            "os_sandboxed_workspace_command",
            BASH_WORKSPACE_BOUNDARY,
        ),
    ] {
        // The sensitive/path/network tokens are only literal Bash data here.
        let item = bash_view_item(flag, "printf '%s' '.git curl' | wc -c", ".");
        let plan = permission_prepare(&host, tool, mode, json!([item])).unwrap();
        assert_eq!(plan.risk, Risk::Ask);
        assert_eq!(plan.workspace_command_rule_reason(), Some(reason));
        assert_eq!(plan.risk_reasons, [reason]);
        assert_eq!(
            host.approval_command_execution_boundaries(&plan).unwrap(),
            [boundary]
        );
    }

    for item in [
        json!({"executor":"trusted-shell", "args":["-cl","printf fixture"]}),
        json!({"executor":"trusted-shell", "args":["-c","printf fixture","extra"]}),
        json!({"executor":"trusted-shell", "args":["-c"]}),
        json!({"executor":"other-shell", "args":["-c","printf fixture | wc -c"]}),
    ] {
        let batch = json!([item]);
        let plan = permission_prepare(
            &host,
            "command.execute",
            PermissionMode::WorkspaceWrite,
            batch.clone(),
        )
        .unwrap();
        assert_eq!(plan.risk, Risk::Ask, "{batch}");
        assert_eq!(single_command_scope(&plan), Some(Scope::Workspace), "{batch}");
        assert_eq!(
            permission_prepare(&host, "command.execute", PermissionMode::ReadOnly, batch)
                .unwrap_err()
                .code,
            "read_only_command_requires_verified_sandbox"
        );
    }
    let mut unapproved_env = bash_view_item("-c", "printf fixture", ".");
    unapproved_env["env"] = json!({"PATH":"/usr/local/bin"});
    assert_eq!(
        permission_prepare(
            &host,
            "command.execute",
            PermissionMode::WorkspaceWrite,
            json!([unapproved_env])
        )
        .unwrap_err()
        .code,
        "environment_denied"
    );

    let batch = json!([bash_view_item("-c", "printf fixture | wc -c", ".")]);
    let legacy = mode_less_prepare(&host, batch.clone());
    let danger = permission_prepare(
        &host,
        "command.execute",
        PermissionMode::DangerFullAccess,
        batch.clone(),
    )
    .unwrap();
    for plan in [legacy, danger] {
        assert_eq!(plan.risk, Risk::Manual);
        assert_eq!(single_command_scope(&plan), None);
        assert_eq!(plan.workspace_command_rule_reason(), None);
    }

    // Operator-allowlisted non-reserved env vars are forwarded inside Bubblewrap.
    let allow_env = |host: &mut ToolHost, name: &str| {
        Arc::get_mut(&mut host.inner)
            .unwrap()
            .settings
            .executors
            .get_mut("trusted-shell")
            .unwrap()
            .env_allowlist
            .push(name.into());
    };
    allow_env(&mut host, "PA_FIXTURE");
    let mut item = bash_view_item("-c", "printf fixture", ".");
    item["env"] = json!({"PA_FIXTURE":"marker"});
    let plan = permission_prepare(
        &host,
        "command.execute",
        PermissionMode::WorkspaceWrite,
        json!([item]),
    )
    .unwrap();
    assert_eq!(plan.risk, Risk::Ask);
    assert_eq!(single_command_scope(&plan), Some(Scope::BashWorkspace));

    // Allowlisting TMPDIR also inherits it from the test runner. Only the
    // reserved-variable case should include it.
    allow_env(&mut host, "TMPDIR");
    let mut reserved_item = bash_view_item("-c", "printf fixture", ".");
    reserved_item["env"] = json!({"TMPDIR":"/tmp/override"});
    let reserved_plan = permission_prepare(
        &host,
        "command.execute",
        PermissionMode::WorkspaceWrite,
        json!([reserved_item]),
    )
    .unwrap();
    assert_eq!(reserved_plan.risk, Risk::Manual);
    assert_eq!(single_command_scope(&reserved_plan), None);

}

#[test]
fn bash_view_batch_preserves_per_item_bounds_and_fails_closed() {
    let root = tempfile::tempdir().unwrap();
    let host = bash_view_host(root.path(), Some(true));
    let bash = bash_view_item("-c", "printf fixture", ".");
    let two_writable = permission_prepare(
        &host,
        "job.start",
        PermissionMode::WorkspaceWrite,
        json!([bash, bash_view_item("-lc", "printf second", ".")]),
    )
    .unwrap();
    assert_eq!(
        two_writable.workspace_command_rule_reason(),
        Some("os_sandboxed_workspace_command")
    );
    let mixed = json!([bash, {"executor":"make", "args":["all"]}]);
    let plan = permission_prepare(
        &host,
        "command.execute",
        PermissionMode::ReadOnly,
        mixed.clone(),
    )
    .unwrap();
    assert_eq!(plan.risk, Risk::Manual);
    assert_eq!(plan.workspace_command_rule_reason(), None);
    assert_eq!(
        host.approval_command_execution_boundaries(&plan).unwrap(),
        [BASH_VIEW_BOUNDARY, "bubblewrap_writable_workspace"]
    );

    let unavailable = bash_view_host(root.path(), Some(false));
    for (mode, batch) in [
        (PermissionMode::ReadOnly, mixed),
        (PermissionMode::WorkspaceWrite, json!([bash])),
    ] {
        assert_eq!(
            permission_prepare(&unavailable, "command.execute", mode, batch)
                .unwrap_err()
                .code,
            "workspace_sandbox_unavailable"
        );
    }
    let omitted = root.path().join("component");
    std::fs::create_dir(&omitted).unwrap();
    std::fs::write(omitted.join(".env"), "synthetic fixture").unwrap();
    // A different cwd in the same batch must not reuse an earlier root verdict.
    let batch = json!([
        bash,
        bash_view_item("-c", "printf not-started", "component")
    ]);
    assert_eq!(
        permission_prepare(&host, "command.execute", PermissionMode::ReadOnly, batch)
            .unwrap_err()
            .code,
        "workspace_sandbox_view_cwd_unavailable"
    );
}

fn bash_view_git(root: &Path, args: &[&str]) {
    let result = std::process::Command::new("/usr/bin/git")
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .current_dir(root)
        .args(args)
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&result.stderr)
    );
}

#[tokio::test]
async fn bash_view_live_git_checkout_and_linked_worktree() {
    if !available() || !crate::sandbox_launch_fds::bwrap_advertises_read_only_fd_mounts() {
        eprintln!("Bubblewrap runtime or --ro-bind-fd unavailable: skipping live Bash view");
        return;
    }
    use std::os::unix::{fs::symlink, net::UnixListener};
    let checkout = tempfile::tempdir().unwrap();
    bash_view_git(checkout.path(), &["init", "--quiet"]);
    std::fs::create_dir(checkout.path().join("src")).unwrap();
    std::fs::write(checkout.path().join("src/source.txt"), "source fixture\n").unwrap();
    bash_view_git(checkout.path(), &["add", "src/source.txt"]);
    bash_view_git(
        checkout.path(),
        &[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "commit",
            "--quiet",
            "-m",
            "fixture",
        ],
    );
    let linked = tempfile::tempdir().unwrap();
    let linked_root = linked.path().join("worktree");
    bash_view_git(
        checkout.path(),
        &[
            "worktree",
            "add",
            "--quiet",
            "--detach",
            linked_root.to_str().unwrap(),
        ],
    );
    assert!(checkout.path().join(".git").is_dir());
    assert!(linked_root.join(".git").is_file());

    for root in [checkout.path(), linked_root.as_path()] {
        let mut host = bash_view_host(root, None);
        std::fs::write(root.join("seed.txt"), "public fixture\n").unwrap();
        std::fs::write(root.join(".env"), "synthetic fixture").unwrap();
        std::fs::create_dir_all(root.join("settings/private")).unwrap();
        std::fs::write(root.join("settings/public.txt"), "synthetic fixture").unwrap();
        host.protect(&root.join("settings/private")).unwrap();
        symlink("src", root.join("alias")).unwrap();
        symlink("source.txt", root.join("src/reference.txt")).unwrap();
        std::fs::create_dir(root.join("linked-entry")).unwrap();
        std::fs::write(root.join("linked-entry/original"), "synthetic fixture").unwrap();
        std::fs::hard_link(
            root.join("linked-entry/original"),
            root.join("linked-entry/second"),
        )
        .unwrap();
        let _socket = UnixListener::bind(root.join("special.sock")).unwrap();
        std::fs::create_dir(root.join("nested-sensitive")).unwrap();
        std::fs::write(root.join("nested-sensitive/.env"), "synthetic fixture").unwrap();

        let root_item = bash_view_item(
            "-lc",
            r#"
set -euo pipefail
[[ "$PWD" == /workspace && ":$PATH:" == *":/usr/bin:/bin:" ]]
[[ -f seed.txt && -L src/reference.txt ]]
cmp src/source.txt src/reference.txt
for entry in .git .env settings alias linked-entry special.sock nested-sensitive; do
    [[ ! -e "$entry" && ! -L "$entry" ]]
done
if (printf denied > root-write.txt); then exit 21; fi
if (printf denied > src/new.txt); then exit 22; fi
if (printf denied > src/source.txt); then exit 23; fi
printf '%s\n' 'temporary file' > /tmp/bash-view-fixture
cat /tmp/bash-view-fixture
cat src/source.txt | grep -Fx 'source fixture'
"#,
            ".",
        );
        let child_item = bash_view_item(
            "-c",
            r#"[[ "$PWD" == /workspace/src && ! -e /tmp/bash-view-fixture ]] && cat source.txt"#,
            "src",
        );
        let plan = permission_prepare(
            &host,
            "command.execute",
            PermissionMode::ReadOnly,
            json!([root_item, child_item]),
        )
        .unwrap();
        assert_eq!(plan.workspace_command_rule_reason(), Some(BASH_VIEW_REASON));
        let outcome = host
            .execute(plan, CancellationToken::new(), Box::new(|| Ok(())))
            .await;
        assert_eq!(
            outcome.result["business_success"], true,
            "{}",
            outcome.result
        );
        let scripts = outcome.result["scripts"].as_array().unwrap();
        assert_eq!(scripts.len(), 2);
        for script in scripts {
            assert_eq!(script["execution_boundary"], BASH_VIEW_BOUNDARY);
            assert_eq!(script["exit_code"], 0);
        }
        assert_eq!(
            scripts[0]["stdout"]["preview"],
            "temporary file\nsource fixture\n"
        );
        assert_eq!(scripts[1]["stdout"]["preview"], "source fixture\n");
        let stderr = scripts[0]["stderr"]["preview"].as_str().unwrap();
        assert_eq!(
            stderr.matches("Read-only file system").count(),
            3,
            "{stderr}"
        );
        assert!(!root.join("root-write.txt").exists());
        assert!(!root.join("src/new.txt").exists());
        assert_eq!(
            std::fs::read_to_string(root.join("src/source.txt")).unwrap(),
            "source fixture\n"
        );

        let plan = permission_prepare(
            &host,
            "command.execute",
            PermissionMode::ReadOnly,
            json!([bash_view_item("-c", "printf not-started", "src")]),
        )
        .unwrap();
        std::fs::write(root.join("src/.env"), "synthetic fixture").unwrap();
        let outcome = host
            .execute(
                plan,
                CancellationToken::new(),
                Box::new(|| panic!("invalidated view must not admit the command")),
            )
            .await;
        assert_eq!(outcome.effect, "none");
        assert_eq!(
            outcome.result["code"], "workspace_sandbox_view_cwd_unavailable",
            "{}",
            outcome.result
        );
        assert_eq!(outcome.result["not_started"][0]["status"], "not_started");
    }
}

#[tokio::test]
async fn bash_03_view_jobs_preserve_collector_failures_and_signal_ambiguity() {
    if !available() || !crate::sandbox_launch_fds::bwrap_advertises_read_only_fd_mounts() {
        eprintln!("Bubblewrap runtime or --ro-bind-fd unavailable: skipping Bash view job test");
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let host = bash_view_host(root.path(), None);
    for (command, expected_code, expected_status, expected_effect) in [
        ("printf started; exit 7", None, "completed", "confirmed"),
        (
            "printf started; exit 7",
            Some("output_persistence_failed"),
            "unknown",
            "unknown",
        ),
        (
            "printf started; sleep 4",
            Some("cancelled"),
            "cancelled",
            "unknown",
        ),
        (
            "printf started; kill -TERM \"$$\"",
            Some("workspace_sandbox_exit_status_ambiguous"),
            "unknown",
            "unknown",
        ),
    ] {
        let plan = permission_prepare(
            &host,
            "job.start",
            PermissionMode::WorkspaceWrite,
            json!([bash_view_item("-c", command, ".")]),
        )
        .unwrap();
        let cancel = CancellationToken::new();
        let observed = Arc::new(Mutex::new(Vec::new()));
        let captured = observed.clone();
        let callback_cancel = cancel.clone();
        let outcome = host
            .execute_background(
                plan,
                cancel,
                Box::new(|| Ok(())),
                Arc::new(AtomicBool::new(false)),
                Box::new(move |stdout, chunk| {
                    assert!(stdout, "unexpected diagnostic: {chunk:?}");
                    let mut bytes = captured.lock().unwrap();
                    bytes.extend_from_slice(chunk);
                    if bytes.as_slice() == b"started" {
                        match expected_code {
                            Some("output_persistence_failed") => {
                                return Err(err("output_persistence_failed"));
                            }
                            Some("cancelled") => callback_cancel.cancel(),
                            _ => {}
                        }
                    }
                    Ok(())
                }),
            )
            .await;
        assert_eq!(outcome.status, expected_status, "{}", outcome.result);
        assert_eq!(outcome.effect, expected_effect, "{}", outcome.result);
        assert_eq!(outcome.result["code"], json!(expected_code));
        assert_eq!(outcome.result["business_success"], false);
        assert_eq!(observed.lock().unwrap().as_slice(), b"started");
        assert_eq!(outcome.result["scripts"][0]["reaped"], true);
        assert_eq!(
            outcome.result["scripts"][0]["execution_boundary"],
            BASH_WORKSPACE_BOUNDARY
        );
        if expected_code.is_none() {
            assert_eq!(outcome.result["scripts"][0]["exit_code"], 7);
            assert_eq!(outcome.result["output_complete"], true);
        }
    }
}

#[test]
fn bash_writable_preflights_keep_git_builds_and_private_paths_separate() {
    let root = tempfile::tempdir().unwrap();
    let mut host = bash_view_host(root.path(), Some(true));
    std::fs::create_dir(root.path().join(".git")).unwrap();
    std::fs::create_dir(root.path().join("src")).unwrap();
    let bash = bash_view_item("-c", "printf fixture > example.txt", ".");
    let build = json!({"executor":"make","args":["all"]});
    for (batch, boundaries) in [
        (
            json!([bash, build]),
            [BASH_WORKSPACE_BOUNDARY, "bubblewrap_writable_workspace"],
        ),
        (
            json!([build, bash]),
            ["bubblewrap_writable_workspace", BASH_WORKSPACE_BOUNDARY],
        ),
    ] {
        let plan = permission_prepare(
            &host,
            "command.execute",
            PermissionMode::WorkspaceWrite,
            batch,
        )
        .unwrap();
        assert_eq!(plan.risk, Risk::Ask); // Root .git dir is supported in both writable scopes.
        assert_eq!(
            host.approval_command_execution_boundaries(&plan).unwrap(),
            boundaries
        );
    }
    std::fs::create_dir_all(root.path().join("module/.git")).unwrap();
    let nested = permission_prepare(
        &host, "command.execute", PermissionMode::WorkspaceWrite,
        json!([bash_view_item("-c", "printf child", "src"), bash, build]),
    ).unwrap();
    assert_eq!(nested.risk, Risk::Ask);
    assert_eq!(nested.workspace_command_rule_reason(), Some("workspace_sandbox_git_metadata_requires_approval"));
    assert_eq!(host.approval_command_execution_boundaries(&nested).unwrap(), [
        "bubblewrap_bash_workspace_repositories", "bubblewrap_bash_workspace_repositories", "bubblewrap_workspace_repositories",
    ]);
    std::fs::write(root.path().join("module/.git/.env"), "private").unwrap();
    let masked = permission_prepare(&host, "command.execute", PermissionMode::WorkspaceWrite, json!([bash])).unwrap();
    assert_eq!(masked.workspace_command_rule_reason(), Some("workspace_project_files_and_git"));
    std::fs::hard_link(root.path().join("module/.git/.env"), root.path().join("alias")).unwrap();
    assert_eq!(permission_prepare(&host, "command.execute", PermissionMode::WorkspaceWrite, json!([bash]))
        .unwrap_err().code, "workspace_sandbox_sensitive_workspace_path");

    let private = root.path().join(".git/private");
    std::fs::write(&private, "protected synthetic data").unwrap();
    host.protect(&private).unwrap();
    let denied = permission_prepare(&host, "command.execute", PermissionMode::WorkspaceWrite,
        json!([bash_view_item("-c", "git log", "module")])).unwrap_err();
    assert_eq!(denied.code, "workspace_sandbox_protected_workspace_overlap");
    assert_eq!(
        permission_prepare(
            &host,
            "command.execute",
            PermissionMode::WorkspaceWrite,
            json!([bash])
        )
        .unwrap_err()
        .code,
        "workspace_sandbox_protected_workspace_overlap"
    );
    let narrower = permission_prepare(
        &host,
        "job.start",
        PermissionMode::WorkspaceWrite,
        json!([bash_view_item("-c", "printf fixture", "src")]),
    )
    .unwrap();
    assert_eq!(
        narrower.workspace_command_rule_reason(),
        Some("os_sandboxed_working_directory_command")
    );
    assert_eq!(
        host.approval_command_execution_boundaries(&narrower)
            .unwrap(),
        [BASH_CWD_BOUNDARY]
    );
}

#[test]
fn bash_workspace_root_scan_budget_does_not_rule_out_a_verified_explicit_cwd() {
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir(root.path().join("src")).unwrap();
    let host = bash_view_host(root.path(), Some(true));
    let cancel = CancellationToken::new();
    let cwd = host.inner.directory("src").unwrap();
    let verify = |code, cwd: &DirectoryTarget, deadline| {
        let mut preflight = BatchPreflight {
            bash_workspace: Some(Err(err(code))),
            ..Default::default()
        };
        preflight.verify(
            &host.inner,
            Scope::BashWorkspace,
            cwd,
            Some(PermissionMode::WorkspaceWrite),
            false,
            &cancel,
            deadline,
        )
    };
    let deadline = std::time::Instant::now() + Duration::from_secs(4);
    assert_eq!(
        verify("workspace_sandbox_scan_timeout", &cwd, deadline).unwrap(),
        Scope::BashWorkingDirectory
    );
    let root = host.inner.directory(".").unwrap();
    assert_eq!(
        verify("workspace_sandbox_scan_timeout", &root, deadline)
            .unwrap_err()
            .code,
        "workspace_sandbox_scan_timeout"
    );
    assert_eq!(
        verify(
            "workspace_sandbox_scan_timeout",
            &cwd,
            std::time::Instant::now()
        )
        .unwrap_err()
        .code,
        "timeout"
    );
    assert_eq!(
        verify("cancelled", &cwd, deadline).unwrap_err().code,
        "cancelled"
    );
}

#[tokio::test]
async fn workspace_build_links_keep_git_and_manifest_visible_only_when_all_links_are_local() {
    if !available() {
        eprintln!("Bubblewrap unavailable: skipping live workspace link test");
        return;
    }
    let checkout = tempfile::tempdir().unwrap();
    let root = checkout.path();
    bash_view_git(root, &["init", "--quiet"]);
    std::fs::create_dir(root.join("member")).unwrap();
    std::fs::write(root.join(".env"), "private").unwrap();
    std::fs::write(root.join("Cargo.toml"), "[workspace]\nmembers = [\"member\"]\n").unwrap();
    // A Cargo build links its executable into both debug/ and debug/deps/.
    let output = root.join("target/debug");
    std::fs::create_dir_all(output.join("deps")).unwrap();
    std::fs::write(output.join("deps/demo-123"), "binary").unwrap();
    std::fs::hard_link(output.join("deps/demo-123"), output.join("demo")).unwrap();
    let host = bash_view_host(root, None);
    let prepare = |cwd| {
        let check = "test -f ../Cargo.toml && test -d ../.git && git rev-parse --show-toplevel";
        permission_prepare(&host, "command.execute", PermissionMode::WorkspaceWrite,
            json!([bash_view_item("-c", check, cwd)]))
    };
    let plan = prepare("member").unwrap();
    let result = host.execute(plan, CancellationToken::new(), Box::new(|| Ok(()))).await;
    let script = &result.result["scripts"][0];
    assert_eq!(script["execution_boundary"], "bubblewrap_project_files", "{}", result.result);
    assert_eq!(script["stdout"]["preview"], "/workspace\n");
    assert_eq!(result.result["business_success"], true);

    let outside = tempfile::tempdir().unwrap();
    std::fs::hard_link(output.join("demo"), outside.path().join("alias")).unwrap();
    assert_eq!(prepare(".").unwrap_err().code, "workspace_sandbox_scope_unsupported");
    assert_eq!(host.approval_command_execution_boundaries(&prepare("member").unwrap()).unwrap(), [BASH_CWD_BOUNDARY]);
}

#[tokio::test]
async fn git_branch_from_child_keeps_workspace_root_and_nested_repositories_sandboxed() {
    if !available() {
        eprintln!("Bubblewrap runtime unavailable: skipping live Git branch test");
        return;
    }
    let checkout = tempfile::tempdir().unwrap();
    let root = checkout.path();
    bash_view_git(root, &["init", "--quiet"]);
    bash_view_git(
        root,
        &[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "commit",
            "--allow-empty",
            "--quiet",
            "-m",
            "fixture",
        ],
    );
    std::fs::create_dir(root.join("src")).unwrap();
    let host = bash_view_host(root, None);
    let mode = PermissionMode::WorkspaceWrite;
    let branch = |name: &str, cwd| {
        bash_view_item(
            "-c",
            &format!("git -c core.hooksPath=/dev/null branch {name}"),
            cwd,
        )
    };
    let prepare = |item| permission_prepare(&host, "command.execute", mode, json!([item]));
    let execute = |plan| host.execute(plan, CancellationToken::new(), Box::new(|| Ok(())));
    let normal = execute(prepare(branch("normal", "src")).unwrap()).await;
    assert_eq!(normal.result["business_success"], true, "{}", normal.result);
    assert!(
        normal.result["scripts"][0]
            .get("workspace_root_rejection")
            .is_none()
    );
    bash_view_git(root, &["rev-parse", "--verify", "refs/heads/normal"]);

    std::fs::create_dir_all(root.join("vendor/.git")).unwrap();
    let nested = prepare(branch("sandboxed", "src")).unwrap();
    assert_eq!(nested.risk, Risk::Ask);
    let outcome = execute(nested).await;
    assert_eq!(outcome.result["business_success"], true, "{}", outcome.result);
    assert_eq!(outcome.result["scripts"][0]["execution_boundary"], "bubblewrap_bash_workspace_repositories");
    bash_view_git(root, &["rev-parse", "--verify", "refs/heads/sandboxed"]);
    let item = branch("requested", ".");
    let request = |permission| {
        host.prepare_with_mode(
            Uuid::new_v4(),
            "command.execute",
            json!({
                "scripts":[item], "escalate":"host",
                "justification":"Create the requested branch at the repository root"
            }),
            permission,
            &CancellationToken::new(),
            std::time::Instant::now() + Duration::from_secs(10),
        )
    };
    assert_eq!(
        request(PermissionMode::ReadOnly).unwrap_err().code,
        "read_only_host_escalation_denied"
    );
    let approved = request(mode).unwrap();
    assert_eq!(approved.risk, Risk::Manual);
    assert_eq!(approved.workspace_command_rule_reason(), None);
    let result = execute(approved).await;
    assert_eq!(result.result["business_success"], true, "{}", result.result);
    bash_view_git(root, &["rev-parse", "--verify", "refs/heads/requested"]);
}

#[test]
fn unavailable_host_protection_is_not_reported_as_a_git_permission_problem() {
    let project = tempfile::tempdir().unwrap();
    let private = tempfile::tempdir().unwrap();
    let path = private.path().join("protected");
    std::fs::write(&path, "fixture").unwrap();
    let mut host = bash_view_host(project.path(), Some(true));
    host.protect(&path).unwrap();
    std::fs::remove_file(&path).unwrap();
    let error = host
        .prepare_with_mode(
            Uuid::new_v4(),
            "command.execute",
            json!({
                "scripts":[bash_view_item("-c", "git log", ".")],
                "escalate":"host", "justification":"Read repository history"
            }),
            PermissionMode::WorkspaceWrite,
            &CancellationToken::new(),
            std::time::Instant::now() + Duration::from_secs(5),
        )
        .unwrap_err();
    assert_eq!(error.code, "workspace_sandbox_protected_path_unavailable");
    let result = error.rejection_result();
    assert!(
        result["preflight"]["hint"]
            .as_str()
            .unwrap()
            .contains("protected host path")
    );
    assert!(
        !result
            .to_string()
            .contains(private.path().to_str().unwrap())
    );
}

#[tokio::test]
async fn project_files_added_after_planning_are_not_implicitly_authorized() {
    if !available() {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let host = bash_view_host(root.path(), None);
    let plan = permission_prepare(
        &host, "command.execute", PermissionMode::WorkspaceWrite,
        json!([bash_view_item("-c", "test ! -r .env", ".")]),
    ).unwrap();
    assert_eq!(plan.workspace_command_rule_reason(), Some("os_sandboxed_workspace_command"));
    std::fs::write(root.path().join(".env"), "fixture").unwrap();
    let out = host.execute(plan, CancellationToken::new(), Box::new(|| Ok(()))).await;
    assert_eq!(out.result["business_success"], true, "{}", out.result);

    // A separate network approval must not inherit project file access.
    let network = host.prepare_with_mode(
        Uuid::new_v4(), "command.execute",
        json!({
            "scripts":[bash_view_item("-c", "test ! -r .env", ".")],
            "escalate":"network", "justification":"Check network sandbox boundary"
        }),
        PermissionMode::WorkspaceWrite,
        &CancellationToken::new(),
        std::time::Instant::now() + Duration::from_secs(10),
    ).unwrap();
    assert_eq!(network.risk, Risk::Manual);
    assert_eq!(network.workspace_command_rule_reason(), None);
    let out = host.execute(network, CancellationToken::new(), Box::new(|| Ok(()))).await;
    assert_eq!(out.result["business_success"], true, "{}", out.result);
}

#[tokio::test]
async fn approved_project_files_preserve_real_git_state_and_private_masks() {
    if !available() {
        eprintln!("Bubblewrap unavailable: skipping workspace mask test");
        return;
    }
    let checkout = tempfile::tempdir().unwrap();
    let root = checkout.path();
    bash_view_git(root, &["init", "--quiet"]);
    std::fs::create_dir_all(root.join("docs/site")).unwrap();
    std::fs::create_dir(root.join(".ssh")).unwrap();
    std::fs::write(root.join(".ssh/config"), "private").unwrap();
    std::fs::create_dir(root.join("credentials")).unwrap();
    std::fs::write(root.join("credentials/example.txt"), "demo").unwrap();
    std::fs::write(root.join("credentials/id_rsa"), "private").unwrap();
    std::fs::write(root.join(".npmrc"), "save-exact=true").unwrap();
    std::fs::write(root.join(".env.example"), "EXAMPLE=demo").unwrap();
    std::fs::write(
        root.join("Makefile"),
        "all:\n\t@test -f .git/HEAD && test -r .env.example\n",
    )
    .unwrap();
    std::fs::write(root.join(".gitignore"), ".ssh/\ncredentials/id_rsa\ndocs/.env\n").unwrap();
    std::fs::write(root.join("test.pem"), "public fixture").unwrap();
    bash_view_git(root, &["add", ".env.example", "test.pem", "Makefile", ".gitignore", ".npmrc", "credentials/example.txt"]);
    bash_view_git(
        root,
        &[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "-qm",
            "fixture",
        ],
    );
    let host = bash_view_host(root, None);
    let prepare = |source, cwd| {
        permission_prepare(
            &host,
            "command.execute",
            PermissionMode::WorkspaceWrite,
            json!([bash_view_item("-c", source, cwd)]),
        )
    };
    let execute = |plan| host.execute(plan, CancellationToken::new(), Box::new(|| Ok(())));
    let plan = prepare(
        r#"
set -eu
git --no-pager log --oneline -n 8
test -z "$(git status --short)"
git diff --exit-code
test "$(cat .env.example)" = EXAMPLE=demo
test "$(cat .npmrc)" = save-exact=true
test "$(cat credentials/example.txt)" = demo
if cat .ssh/config || cat credentials/id_rsa; then exit 1; fi
if (echo changed > .ssh/config); then exit 2; fi
git add -A
git diff --cached --quiet
git switch -c topic
echo ordinary > docs/file.txt
git add -A
test "$(git diff --cached --name-only)" = docs/file.txt
git -c user.name=Fixture -c user.email=test@example.invalid commit -qm ordinary
test -z "$(git status --short)"
echo changed > .env.example
git diff -- .env.example | grep -q '^+changed'
git restore -- .env.example
"#,
        ".",
    )
    .unwrap();
    assert_eq!(plan.workspace_command_rule_reason(), Some("workspace_project_files"));
    let out = execute(plan).await;
    assert_eq!(out.result["business_success"], true, "{}", out.result);
    assert_eq!(
        out.result["scripts"][0]["execution_boundary"],
        "bubblewrap_project_files"
    );
    bash_view_git(
        root,
        &["diff", "--exit-code", "HEAD^", "HEAD", "--", ".env.example"],
    );
    assert_eq!(
        std::fs::read_to_string(root.join(".env.example")).unwrap(),
        "EXAMPLE=demo"
    );
    assert_eq!(
        std::fs::read_to_string(root.join(".ssh/config")).unwrap(),
        "private"
    );
    let build = permission_prepare(
        &host,
        "command.execute",
        PermissionMode::WorkspaceWrite,
        json!([{"executor":"make","args":["all"]}]),
    )
    .unwrap();
    let out = execute(build).await;
    assert_eq!(
        out.result["scripts"][0]["execution_boundary"],
        "bubblewrap_project_files"
    );
    assert_eq!(out.result["business_success"], true, "{}", out.result);

    bash_view_git(&root.join("docs/site"), &["init", "--quiet"]);
    for cwd in [".", "docs"] {
        let nested = prepare(
            "git --no-pager log --oneline -n 4 && git status --short",
            cwd,
        )
        .unwrap();
        assert_eq!(
            nested.workspace_command_rule_reason(),
            Some("workspace_project_files_and_git")
        );
        let out = execute(nested).await;
        assert_eq!(out.result["business_success"], true, "{}", out.result);
    }
    std::fs::hard_link(root.join(".ssh/config"), root.join("alias")).unwrap();
    assert_eq!(
        prepare("true", ".").unwrap_err().code,
        "workspace_sandbox_scope_unsupported"
    );
}

#[tokio::test]
async fn bash_writable_live_git_workspace_and_narrow_cwd() {
    if !available() {
        eprintln!("Bubblewrap runtime unavailable: skipping live workspace-write Bash");
        return;
    }
    let checkout = tempfile::tempdir().unwrap();
    let root = checkout.path();
    bash_view_git(root, &["init", "--quiet"]);
    std::fs::create_dir(root.join("src")).unwrap();
    std::fs::write(root.join("before.txt"), "old fixture").unwrap();
    // /tmp is private in the sandbox. The runner's TMPDIR may be in read-only HOME.
    let outside = tempfile::tempdir_in("/tmp").unwrap();
    let outside_marker = outside.path().join("sentinel");
    std::fs::write(&outside_marker, "outside fixture").unwrap();
    std::os::unix::fs::symlink(&outside_marker, root.join("external-link")).unwrap();
    let mut host = bash_view_host(root, None);
    let plan = permission_prepare(
        &host,
        "command.execute",
        PermissionMode::WorkspaceWrite,
        json!([bash_view_item(
            "-lc",
            r#"
set -euo pipefail
[[ "$PWD" == /workspace && -d .git && ! -e external-link ]]
printf 'new fixture' > created.txt
mv created.txt renamed.txt
rm before.txt
"#,
            "."
        )]),
    )
    .unwrap();
    let outcome = host
        .execute(plan, CancellationToken::new(), Box::new(|| Ok(())))
        .await;
    assert_eq!(
        outcome.result["business_success"], true,
        "{}",
        outcome.result
    );
    assert_eq!(
        outcome.result["scripts"][0]["execution_boundary"],
        BASH_WORKSPACE_BOUNDARY
    );
    assert!(!root.join("before.txt").exists());
    assert!(!root.join("created.txt").exists());
    assert_eq!(
        std::fs::read_to_string(root.join("renamed.txt")).unwrap(),
        "new fixture"
    );
    assert_eq!(
        std::fs::read_to_string(&outside_marker).unwrap(),
        "outside fixture"
    );

    let scheduled_before_protection = permission_prepare(
        &host,
        "command.execute",
        PermissionMode::WorkspaceWrite,
        json!([bash_view_item("-c", "printf bad > denied.txt", ".")]),
    )
    .unwrap();
    host.protect(&root.join("renamed.txt")).unwrap();
    let rejected = host
        .execute(
            scheduled_before_protection,
            CancellationToken::new(),
            Box::new(|| panic!("changed protection must prevent admission")),
        )
        .await;
    assert_eq!(
        rejected.result["code"],
        "workspace_sandbox_protected_workspace_overlap"
    );
    assert_eq!(rejected.effect, "none");
    assert!(!root.join("denied.txt").exists());

    let narrower = permission_prepare(
        &host,
        "command.execute",
        PermissionMode::WorkspaceWrite,
        json!([bash_view_item(
            "-c",
            r#"
set -euo pipefail
[[ "$PWD" == /workspace && ! -e .git && ! -e renamed.txt ]]
printf 'cwd fixture' > child.txt
"#,
            "src"
        )]),
    )
    .unwrap();
    let result = host
        .execute(narrower, CancellationToken::new(), Box::new(|| Ok(())))
        .await;
    assert_eq!(result.result["business_success"], true, "{}", result.result);
    assert_eq!(
        result.result["scripts"][0]["execution_boundary"],
        BASH_CWD_BOUNDARY
    );
    assert_eq!(
        result.result["scripts"][0]["workspace_root_rejection"],
        "workspace_sandbox_protected_workspace_overlap"
    );
    assert!(result.result["scripts"][0].get("hint").is_none());
    assert_eq!(
        std::fs::read_to_string(root.join("src/child.txt")).unwrap(),
        "cwd fixture"
    );
    assert!(!root.join("child.txt").exists());
}

#[tokio::test]
async fn bash_writable_gitdir_file_does_not_mount_the_external_target() {
    if !available() {
        eprintln!("Bubblewrap runtime unavailable: skipping live gitdir boundary");
        return;
    }
    let project = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir_in("/tmp").unwrap();
    bash_view_git(outside.path(), &["init", "--quiet"]);
    let gitdir = outside.path().join(".git");
    std::fs::write(
        project.path().join(".git"),
        format!("gitdir: {}\n", gitdir.display()),
    )
    .unwrap();
    let host = bash_view_host(project.path(), None);
    let plan = permission_prepare(
        &host,
        "command.execute",
        PermissionMode::WorkspaceWrite,
        json!([bash_view_item(
            "-c",
            r#"
set -euo pipefail
IFS=' ' read -r prefix external < .git
[[ "$prefix" == gitdir: && -n "$external" && ! -e "$external" ]]
if git rev-parse --git-dir >/dev/null 2>&1; then exit 13; fi
printf 'local fixture' > local.txt
"#,
            "."
        )]),
    )
    .unwrap();
    let result = host
        .execute(plan, CancellationToken::new(), Box::new(|| Ok(())))
        .await;
    assert_eq!(result.result["business_success"], true, "{}", result.result);
    assert_eq!(
        result.result["scripts"][0]["execution_boundary"],
        BASH_WORKSPACE_BOUNDARY
    );
    assert_eq!(
        std::fs::read_to_string(project.path().join("local.txt")).unwrap(),
        "local fixture"
    );
    assert!(gitdir.join("HEAD").is_file());
}
