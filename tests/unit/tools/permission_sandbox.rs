fn permission_host() -> (tempfile::TempDir, ToolHost) {
    let project = tempfile::tempdir().unwrap();
    let mut settings = ToolSettings::default();
    for name in ["git", "make", "printf"] {
        settings.executors.insert(
            name.into(),
            ExecutorSpec {
                program: Path::new("/usr/bin").join(name),
                env_allowlist: vec![],
            },
        );
    }
    let host = ToolHost::new(project.path(), settings).unwrap();
    (project, host)
}

fn permission_host_with_probe(ready: bool) -> (tempfile::TempDir, ToolHost) {
    let (project, mut host) = permission_host();
    Arc::get_mut(&mut host.inner).unwrap().sandbox_probe_ready = Some(ready);
    (project, host)
}

fn permission_prepare(
    host: &ToolHost,
    name: &str,
    mode: PermissionMode,
    scripts: Value,
) -> Result<PreparedTool, ToolError> {
    host.prepare_with_mode(
        Uuid::new_v4(),
        name,
        json!({"scripts": scripts}),
        mode,
        &CancellationToken::new(),
        std::time::Instant::now() + Duration::from_secs(10),
    )
}

fn sandbox_args(host: &ToolHost, plan: &PreparedTool, index: usize) -> Vec<OsString> {
    let Plan::Command { scripts, .. } = &plan.plan else {
        panic!("expected a command plan");
    };
    let script = &scripts[index];
    let mut command = std::process::Command::new("fixture-bwrap");
    host.inner.configure_sandbox_command(
        &mut command,
        script,
        script.sandbox_scope.unwrap(),
        Default::default(),
    ).unwrap();
    command.get_args().map(OsString::from).collect()
}

#[test]
fn permission_mode_shape_is_narrow_and_distinguishes_query_from_build() {
    let classify = |program, args: &[&str]| {
        scope(
            Path::new(program),
            &args.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>(),
            &BTreeMap::new(),
        )
    };
    assert_eq!(
        classify("/usr/bin/git", &["--version"]),
        Some(Scope::RuntimeOnly)
    );
    assert_eq!(
        classify("/usr/bin/git", &["status", "--short", "--branch"]),
        Some(Scope::ReadOnlyWorkspace)
    );
    assert_eq!(classify("/usr/bin/git", &["status", "--long"]), None);
    assert_eq!(classify("/usr/bin/make", &["all"]), Some(Scope::Workspace));
    assert_eq!(
        classify("/usr/bin/ninja", &["test"]),
        Some(Scope::Workspace)
    );
    for args in [
        &["test"][..],
        &["build"],
        &["check"],
        &["test", "--locked"],
        &["check", "--offline"],
        &["check", "--offline", "--locked"],
        &["check", "--locked", "--offline"],
    ] {
        assert_eq!(
            classify("/usr/bin/cargo", args),
            Some(Scope::Workspace),
            "{args:?}"
        );
    }
    assert_eq!(classify("/usr/bin/cargo", &["fmt"]), Some(Scope::Workspace));
    assert_eq!(
        classify("/usr/bin/cargo", &["check", "--release"]),
        Some(Scope::Workspace)
    );
    assert_eq!(
        classify("/usr/bin/cargo", &["check", "--locked", "--locked"]),
        Some(Scope::Workspace)
    );
    assert_eq!(
        classify("/usr/bin/cargo", &["--version"]),
        Some(Scope::RuntimeOnly)
    );
    // Reserved sandbox env keys still reject static scope classification.
    let mut reserved_env = BTreeMap::new();
    reserved_env.insert("TMPDIR".into(), "/tmp/other".into());
    assert_eq!(
        scope(Path::new("/usr/bin/cargo"), &["check".into()], &reserved_env),
        None
    );
    // Unmounted /tmp binaries are never classified into a runtime scope.
    assert_eq!(classify("/tmp/custom/cargo", &["check"]), None);
}

#[test]
fn permission_mode_rule_requires_real_isolation_and_standing_authority() {
    let (_project, host) = permission_host_with_probe(true);
    let printf = json!([{"executor":"printf","args":["sample"]}]);
    let make = json!([{"executor":"make","args":["all"]}]);
    let prepare = |name, mode, scripts| permission_prepare(&host, name, mode, scripts);
    let danger = prepare(
        "command.execute",
        PermissionMode::DangerFullAccess,
        printf.clone(),
    )
    .unwrap();
    assert_eq!(danger.risk, Risk::Manual);
    assert_eq!(danger.workspace_command_rule_reason(), None);
    assert!(danger.allows_full_access_host_command());
    assert!(
        danger
            .risk_reasons
            .iter()
            .any(|reason| reason == "danger_full_access_host_execution")
    );
    assert!(danger.summary.contains("host_no_os_sandbox"));
    assert!(
        danger
            .summary
            .contains("service account's host filesystem and network permissions")
    );
    assert_eq!(
        host.approval_command_execution_boundaries(&danger).unwrap(),
        ["host_no_os_sandbox"]
    );
    let unknown = json!([{"executor":"make","args":["--just-print"]}]);
    assert_eq!(
        prepare("job.start", PermissionMode::ReadOnly, unknown.clone())
            .unwrap_err()
            .code,
        "read_only_command_requires_verified_sandbox",
    );
    // In WorkspaceWrite, any registered runtime executable runs inside Bubblewrap
    // without per-flag argv whitelisting.
    let sandboxed_make = prepare("job.start", PermissionMode::WorkspaceWrite, unknown).unwrap();
    assert_eq!(sandboxed_make.risk, Risk::Ask);
    assert_eq!(
        sandboxed_make.workspace_command_rule_reason(),
        Some("os_sandboxed_workspace_command")
    );
    assert_eq!(
        host.approval_command_execution_boundaries(&sandboxed_make)
            .unwrap(),
        ["bubblewrap_writable_workspace"]
    );
    // A workspace-local executable outside read-only runtime trees remains Manual.
    let local_bin = _project.path().join("local-tool");
    std::fs::write(&local_bin, "#!/bin/sh
echo local
").unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&local_bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let mut local_cfg = ToolSettings::default();
    local_cfg.executors.insert(
        "local-tool".into(),
        ExecutorSpec {
            program: local_bin,
            env_allowlist: vec![],
        },
    );
    let mut local_host = ToolHost::new(_project.path(), local_cfg).unwrap();
    Arc::get_mut(&mut local_host.inner).unwrap().sandbox_probe_ready = Some(true);
    let default_manual = permission_prepare(
        &local_host,
        "job.start",
        PermissionMode::WorkspaceWrite,
        json!([{"executor":"local-tool","args":[]}]),
    )
    .unwrap();
    assert_eq!(default_manual.risk, Risk::Manual);
    assert_eq!(default_manual.workspace_command_rule_reason(), None);
    assert!(!default_manual.allows_full_access_host_command());
    assert!(default_manual.summary.contains("host_no_os_sandbox"));
    assert!(default_manual.summary.contains("require human approval"));
    let legacy = host
        .prepare(
            Uuid::new_v4(),
            "command.execute",
            json!({"scripts": printf}),
        )
        .unwrap();
    assert_eq!(legacy.workspace_command_rule_reason(), None);
    assert!(!legacy.allows_full_access_host_command());

    let read_only = prepare("command.execute", PermissionMode::ReadOnly, printf);
    let one_shot = prepare("job.start", PermissionMode::ReadOnly, make.clone());
    let default_build = prepare("job.start", PermissionMode::WorkspaceWrite, make.clone()).unwrap();
    let (_unavailable_project, unavailable) = permission_host_with_probe(false);
    let unavailable_read_only = permission_prepare(
        &unavailable,
        "job.start",
        PermissionMode::ReadOnly,
        make.clone(),
    );
    assert_eq!(
        unavailable_read_only.unwrap_err().code,
        "workspace_sandbox_unavailable"
    );
    let unavailable_default = permission_prepare(
        &unavailable,
        "job.start",
        PermissionMode::WorkspaceWrite,
        make,
    )
    .unwrap();
    assert_eq!(unavailable_default.risk, Risk::Manual);
    assert!(unavailable_default.summary.contains("host_no_os_sandbox"));
    assert_eq!(unavailable_default.workspace_command_rule_reason(), None);

    let read_only = read_only.unwrap();
    assert_eq!(read_only.risk, Risk::Ask);
    assert_eq!(
        read_only.workspace_command_rule_reason(),
        Some("os_sandboxed_read_only_workspace_command")
    );
    assert!(
        sandbox_args(&host, &read_only, 0)
            .windows(3)
            .any(|items| items == ["--ro-bind", ".", PROJECT])
    );
    let mut one_shot = one_shot.unwrap();
    assert_eq!(one_shot.risk, Risk::Manual);
    assert_eq!(
        one_shot.risk_reasons,
        ["read_only_workspace_write_requires_approval"]
    );
    assert_eq!(one_shot.workspace_command_rule_reason(), None);
    assert!(one_shot.summary.contains("one-time human approval"));
    assert!(
        sandbox_args(&host, &one_shot, 0)
            .windows(3)
            .any(|items| items == ["--bind", ".", PROJECT])
    );
    one_shot.risk = Risk::Ask;
    assert_eq!(one_shot.workspace_command_rule_reason(), None);
    assert_eq!(
        default_build.workspace_command_rule_reason(),
        Some("os_sandboxed_workspace_command")
    );
}

#[test]
fn permission_mode_danger_host_rule_requires_only_ordinary_reasons() {
    let project = tempfile::tempdir().unwrap();
    let program = project.path().join("sh");
    std::fs::copy("/bin/sh", &program).unwrap();
    let mut settings = ToolSettings::default();
    settings.executors.insert(
        "fixture-shell".into(),
        ExecutorSpec {
            program,
            env_allowlist: vec![],
        },
    );
    let host = ToolHost::new(project.path(), settings).unwrap();
    let mut prepared = permission_prepare(
        &host,
        "job.start",
        PermissionMode::DangerFullAccess,
        json!([{"executor":"fixture-shell","args":["-c","printf '%s' fixture > output.txt"]}]),
    )
    .unwrap();
    assert_eq!(
        prepared.risk_reasons,
        [
            "command_opaque_interpreter",
            "command_without_os_sandbox",
            "command_workspace_program",
            "danger_full_access_host_execution",
        ]
    );
    assert!(prepared.allows_full_access_host_command());

    // Future reasons must not inherit the standing rule merely because the
    // same frozen plan also declares ordinary unsandboxed execution.
    let Plan::Command { scripts, .. } = &mut prepared.plan else {
        panic!("expected a command plan");
    };
    scripts[0]
        .risk_reasons
        .push("fixture_future_manual_rule".into());
    (prepared.risk, prepared.risk_reasons) = plan_policy(&prepared.plan);
    assert!(!prepared.allows_full_access_host_command());
}

#[test]
fn permission_mode_danger_still_requires_registered_executor_and_structural_limits() {
    let (project, host) = permission_host();
    let danger = PermissionMode::DangerFullAccess;
    let unregistered = permission_prepare(
        &host,
        "command.execute",
        danger,
        json!([{"executor":"fixture-not-registered","args":[]}]),
    );
    assert_eq!(unregistered.unwrap_err().code, "unknown_executor");
    let cancel = CancellationToken::new();
    let prepare = |name, args| {
        host.prepare_with_mode(
            Uuid::new_v4(),
            name,
            args,
            danger,
            &cancel,
            std::time::Instant::now() + Duration::from_secs(10),
        )
    };
    let valid_cmd_timeout = prepare(
        "command.execute",
        json!({"timeout_ms":120_000,"scripts":[{"executor":"printf","args":[]}]}),
    );
    assert!(valid_cmd_timeout.is_ok());
    let oversized_timeout = prepare(
        "command.execute",
        json!({"timeout_ms":300_001,"scripts":[{"executor":"printf","args":[]}]}),
    );
    assert_eq!(oversized_timeout.unwrap_err().code, "invalid_batch");
    let valid_job_timeout = prepare(
        "job.start",
        json!({"timeout_ms":1_200_000,"scripts":[{"executor":"printf","args":[]}]}),
    );
    assert!(valid_job_timeout.is_ok());
    let oversized_job_timeout = prepare(
        "job.start",
        json!({"timeout_ms":1_800_001,"scripts":[{"executor":"printf","args":[]}]}),
    );
    assert_eq!(oversized_job_timeout.unwrap_err().code, "invalid_batch");
    let protected = prepare(
        "file.write",
        json!({"path":".git/config","content":"synthetic data","create_new":true}),
    );
    assert_eq!(protected.unwrap_err().code, "sensitive_path_denied");
    assert!(!project.path().join(".git").exists());
}

#[test]
fn permission_mode_gitfile_and_private_data_never_enter_a_mount() {
    let (project, mut host) = permission_host_with_probe(true);
    let git = json!([{"executor":"git","args":["status","--short"]}]);
    // A linked worktree records its administrative location in a .git file;
    // discovery of that file must reject the bind without opening its contents.
    std::fs::write(project.path().join(".git"), "gitdir: synthetic-metadata\n").unwrap();
    let result = permission_prepare(
        &host,
        "command.execute",
        PermissionMode::ReadOnly,
        git.clone(),
    );
    assert_eq!(
        result.unwrap_err().code,
        "workspace_sandbox_git_metadata_requires_approval"
    );
    let private = project.path().join(".progressive-agent");
    std::fs::create_dir(&private).unwrap();
    std::fs::write(private.join("sentinel"), "synthetic private data").unwrap();
    host.protect(&private).unwrap();
    let root_git = permission_prepare(
        &host,
        "command.execute",
        PermissionMode::WorkspaceWrite,
        git,
    )
    .unwrap();
    assert_eq!(root_git.risk, Risk::Manual);
    assert_eq!(root_git.workspace_command_rule_reason(), None);
    assert!(
        root_git
            .risk_reasons
            .iter()
            .any(|reason| reason == "workspace_sandbox_protected_workspace_overlap")
    );
    let root_build = permission_prepare(
        &host,
        "job.start",
        PermissionMode::ReadOnly,
        json!([{"executor":"make","args":["all"]}]),
    );
    assert_eq!(
        root_build.unwrap_err().code,
        "workspace_sandbox_protected_workspace_overlap"
    );

    let component = project.path().join("component");
    std::fs::create_dir(&component).unwrap();
    let standalone = permission_prepare(
        &host,
        "job.start",
        PermissionMode::WorkspaceWrite,
        json!([{"executor":"make","args":["all"],"cwd":"component"}]),
    )
    .unwrap();
    assert_eq!(
        standalone.workspace_command_rule_reason(),
        Some("os_sandboxed_working_directory_command")
    );
    assert!(standalone.summary.contains("bubblewrap_writable_cwd_only"));
    let args = sandbox_args(&host, &standalone, 0);
    assert!(
        args.windows(5)
            .any(|items| items == ["--bind", ".", PROJECT, "--chdir", PROJECT])
    );

    std::fs::create_dir(component.join(".git")).unwrap();
    let denied = permission_prepare(
        &host,
        "job.start",
        PermissionMode::ReadOnly,
        json!([{"executor":"make","args":["all"],"cwd":"component"}]),
    );
    assert_eq!(
        denied.unwrap_err().code,
        "workspace_sandbox_git_metadata_requires_approval"
    );

    let runtime_only = permission_prepare(
        &host,
        "command.execute",
        PermissionMode::ReadOnly,
        json!([{"executor":"git","args":["--version"]}]),
    )
    .unwrap();
    assert_eq!(
        runtime_only.workspace_command_rule_reason(),
        Some("os_sandboxed_runtime_only_command")
    );
    assert!(
        !sandbox_args(&host, &runtime_only, 0)
            .iter()
            .any(|item| item == PROJECT)
    );
}

#[tokio::test]
async fn permission_mode_execution_preflight_rejects_new_sensitive_entry() {
    let (project, host) = permission_host_with_probe(true);
    let plan = permission_prepare(
        &host,
        "command.execute",
        PermissionMode::ReadOnly,
        json!([{"executor":"printf","args":["sample"]}]),
    )
    .unwrap();
    let Plan::Command { scripts, .. } = &plan.plan else {
        panic!("expected a command plan");
    };
    let script = &scripts[0];
    std::fs::write(project.path().join(".env"), "synthetic marker").unwrap();
    let err = prepare_launch(
        &host.inner,
        script,
        script.sandbox_scope.unwrap(),
        &CancellationToken::new(),
        Instant::now() + Duration::from_secs(10),
        None,
    )
    .await
    .unwrap_err();
    assert_eq!(err.code, "workspace_sandbox_sensitive_workspace_path");
}

#[tokio::test]
async fn permission_mode_rechecks_a_frozen_scope_instead_of_switching_to_host() {
    let (project, host) = permission_host();
    let plan = permission_prepare(
        &host,
        "command.execute",
        PermissionMode::ReadOnly,
        json!([{"executor":"printf","args":["sample"]}]),
    );
    if !available() {
        assert_eq!(plan.unwrap_err().code, "workspace_sandbox_unavailable");
        eprintln!("Bubblewrap runtime unavailable: live read-only fixture not launched");
        return;
    }
    let plan = plan.unwrap();
    assert!(plan.workspace_command_rule_reason().is_some());
    let succeeded = host
        .execute(plan, CancellationToken::new(), Box::new(|| Ok(())))
        .await;
    assert_eq!(
        succeeded.result["business_success"], true,
        "{:?}",
        succeeded.result
    );
    assert_eq!(
        succeeded.result["scripts"][0]["execution_boundary"],
        "bubblewrap_read_only_workspace"
    );

    let plan = permission_prepare(
        &host,
        "command.execute",
        PermissionMode::ReadOnly,
        json!([{"executor":"printf","args":["sample"]}]),
    )
    .unwrap();
    std::fs::write(project.path().join(".env"), "synthetic marker").unwrap();
    let outcome = host
        .execute(
            plan,
            CancellationToken::new(),
            Box::new(|| panic!("rejected preflight must not admit a command")),
        )
        .await;
    assert_eq!(outcome.effect, "none");
    assert_eq!(
        outcome.result["code"],
        "workspace_sandbox_sensitive_workspace_path"
    );
    assert_eq!(outcome.result["not_started"][0]["status"], "not_started");
}

fn mode_less_prepare(host: &ToolHost, scripts: Value) -> PreparedTool {
    host.prepare_with_limits(
        Uuid::new_v4(),
        "command.execute",
        json!({"scripts": scripts}),
        &CancellationToken::new(),
        std::time::Instant::now() + Duration::from_secs(10),
    )
    .unwrap()
}

fn single_command_scope(plan: &PreparedTool) -> Option<Scope> {
    let Plan::Command { scripts, .. } = &plan.plan else {
        panic!("expected a command plan");
    };
    assert_eq!(scripts.len(), 1);
    scripts[0].sandbox_scope
}


#[tokio::test]
async fn frozen_read_only_mount_rejects_a_write_while_the_writable_control_succeeds() {
    if !available() {
        eprintln!("skipped: no verified local OS sandbox on this platform");
        return;
    }
    use std::os::unix::fs::MetadataExt;
    let (project, host) = permission_host();
    std::fs::write(project.path().join("seed.txt"), "seed").unwrap();
    // The probe below is built directly, so it never enters the product
    // candidate list: only the production mount flag differs between the two
    // launches of the same frozen script.
    let program = std::fs::canonicalize("/usr/bin/sh").unwrap();
    let metadata = std::fs::metadata(&program).unwrap();
    let script = Script {
        scratch: None,
        continue_on_error: false,
        spec: ExecutorSpec {
            program: program.clone(),
            env_allowlist: Vec::new(),
        },
        args: vec![
            "-c".into(),
            "cat /workspace/seed.txt; printf probe > /workspace/blocked.txt".into(),
        ],
        program_id: (metadata.dev(), metadata.ino()),
        program_stamp: (
            metadata.len(),
            metadata.mode(),
            metadata.mtime(),
            metadata.mtime_nsec(),
            metadata.ctime(),
            metadata.ctime_nsec(),
        ),
        program_path: program,
        cwd: host.inner.directory(".").unwrap(),
        timeout_ms: 10_000,
        env: BTreeMap::new(),
        risk_reasons: Vec::new(),
        sandbox_scope: Some(Scope::ReadOnlyWorkspace),
        host_once_uid: None,
        root_rejection: None,
        allow_network: false,
    };
    let readonly = prepare_launch(
        &host.inner,
        &script,
        Scope::ReadOnlyWorkspace,
        &CancellationToken::new(),
        Instant::now() + Duration::from_secs(10),
        None,
    )
    .await
    .unwrap()
    .command
    .output()
    .await
    .unwrap();
    let stdout = String::from_utf8_lossy(&readonly.stdout);
    let stderr = String::from_utf8_lossy(&readonly.stderr).to_lowercase();
    // The mount itself is usable for reading, so the failure below is the
    // mount refusal and not a launcher or path error.
    assert!(stdout.contains("seed"), "{stdout}");
    assert!(!readonly.status.success(), "{stdout}");
    assert!(stderr.contains("read-only file system"), "{stderr}");
    assert!(!project.path().join("blocked.txt").exists());
    let writable = prepare_launch(
        &host.inner,
        &script,
        Scope::Workspace,
        &CancellationToken::new(),
        Instant::now() + Duration::from_secs(10),
        None,
    )
    .await
    .unwrap()
    .command
    .output()
    .await
    .unwrap();
    assert!(
        writable.status.success(),
        "{}",
        String::from_utf8_lossy(&writable.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(project.path().join("blocked.txt")).unwrap(),
        "probe"
    );
}

#[test]
fn workspace_write_sandboxes_root_git_and_requests_nested_git_access() {
    let (project, host) = permission_host_with_probe(true);
    let make = json!([{"executor":"make","args":["--just-print"]}]);

    // Normal checkout (.git directory at repo root) stays sandboxed in WorkspaceWrite.
    std::fs::create_dir(project.path().join(".git")).unwrap();
    let in_git = permission_prepare(&host, "command.execute", PermissionMode::WorkspaceWrite, make.clone()).unwrap();
    assert_eq!(in_git.risk, Risk::Ask);
    assert_eq!(
        host.approval_command_execution_boundaries(&in_git).unwrap(),
        ["bubblewrap_writable_workspace"]
    );

    let git = json!([{"executor":"git","args":["status","--short"]}]);
    let status = permission_prepare(&host,"command.execute",PermissionMode::WorkspaceWrite,git.clone()).unwrap();
    assert_eq!(host.approval_command_execution_boundaries(&status).unwrap(), ["bubblewrap_writable_workspace"]);
    // Nested repositories stay inside the sandbox and need a separate grant.
    std::fs::create_dir_all(project.path().join("sub/.git")).unwrap();
    let status = permission_prepare(&host, "command.execute", PermissionMode::WorkspaceWrite, git).unwrap();
    assert_eq!(status.workspace_command_rule_reason(), Some("workspace_sandbox_git_metadata_requires_approval"));
    let nested = permission_prepare(&host, "command.execute", PermissionMode::WorkspaceWrite, make).unwrap();
    assert_eq!(nested.risk, Risk::Ask);
    assert_eq!(host.approval_command_execution_boundaries(&nested).unwrap(), ["bubblewrap_workspace_repositories"]);
    assert!(
        nested
            .risk_reasons
            .iter()
            .any(|reason| reason == "workspace_sandbox_git_metadata_requires_approval")
    );
}
