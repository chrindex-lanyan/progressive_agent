#[test]
fn frozen_path_keeps_registered_command_policy_without_hiding_environment_risks() {
    let root = tempfile::tempdir().unwrap();
    let mut settings = ToolSettings::default();
    settings.executors.insert(
        "printf".into(),
        ExecutorSpec {
            program: "/usr/bin/printf".into(),
            env_allowlist: vec![],
        },
    );
    let host = ToolHost::new(root.path(), settings).unwrap();
    // Prepare without inherited environment, then freeze only controlled lookup data.
    // This test neither reads nor mutates the process environment and never executes.
    let mut prepared = host
        .prepare(
            Uuid::new_v4(),
            "command.execute",
            json!({"scripts":[{"executor":"printf","args":["%s","ok"]}]}),
        )
        .unwrap();
    let Plan::Command { scripts, .. } = &mut prepared.plan else {
        panic!("expected command plan");
    };
    let script = &mut scripts[0];
    script.spec.env_allowlist = vec!["PATH".into(), "TEST_VALUE".into()];
    script.env = freeze_environment(&script.spec, BTreeMap::new(), |name| {
        Ok((name == "PATH").then(|| "/usr/bin:/bin".into()))
    })
    .unwrap();
    assert_eq!(script.env.get("PATH").unwrap(), "/usr/bin:/bin");
    assert_eq!(
        freeze_environment(
            &script.spec,
            BTreeMap::from([("PATH".into(), "/untrusted".into())]),
            |_| Ok(Some("/usr/bin:/bin".into())),
        )
        .unwrap_err()
        .code,
        "environment_denied"
    );
    script.risk_reasons = command_risks(
        &script.program_path,
        &script.args,
        &script.env,
        &script.cwd,
        &host.inner.root_path,
        &host.inner.protection().unwrap(),
    );
    assert!(script.risk_reasons.is_empty());
    for (name, value) in [
        ("TEST_VALUE", "/usr/bin:/bin"),
        ("TEST_VALUE", "https://example.invalid"),
        ("TEST_VALUE", "$(id)"),
        ("TEST_VALUE", "`id`"),
        ("TEST_VALUE", "../outside"),
        ("PATH", "https://example.invalid"),
        ("PATH", "$(id)"),
        ("PATH", "`id`"),
    ] {
        let mut env = script.env.clone();
        env.insert(name.into(), value.into());
        let reasons = command_risks(
            &script.program_path,
            &script.args,
            &env,
            &script.cwd,
            &host.inner.root_path,
            &host.inner.protection().unwrap(),
        );
        assert!(
            reasons
                .iter()
                .any(|reason| reason == "command_environment_risk"),
            "environment risk lost for {name}: {value}"
        );
    }
    // Host PATH entries containing `..` (e.g. `/opt/foo/../bar`) are not flagged
    // because PATH is frozen/overwritten by the sandbox and not model-controlled.
    {
        let mut env = script.env.clone();
        env.insert("PATH".into(), "/usr/bin:/opt/foo/../bar:/bin".into());
        let reasons = command_risks(
            &script.program_path,
            &script.args,
            &env,
            &script.cwd,
            &host.inner.root_path,
            &host.inner.protection().unwrap(),
        );
        assert!(
            !reasons
                .iter()
                .any(|reason| reason == "command_environment_risk"),
            "host PATH with .. should not trigger command_environment_risk: {reasons:?}"
        );
    }
    assert_eq!(
        plan_policy(&prepared.plan),
        if workspace_sandbox::available() {
            (Risk::Ask, vec!["os_sandboxed_workspace_command".into()])
        } else {
            (
                Risk::Manual,
                vec![
                    "command_without_os_sandbox".into(),
                    "workspace_sandbox_unavailable".into(),
                ],
            )
        }
    );
}

#[test]
fn credential_protection_rechecks_original_alias_and_retains_registered_target() {
    use std::{fs, os::unix::fs::symlink};

    let parent = tempfile::tempdir().unwrap();
    let project = parent.path().join("project");
    fs::create_dir(&project).unwrap();
    let outside = parent.path().join("outside-fixture");
    let inside = project.join("inside-fixture");
    for path in [&outside, &inside] {
        fs::write(path, "ordinary fixture").unwrap();
    }
    let alias = parent.path().join("alias");
    symlink(&outside, &alias).unwrap();
    let host = ToolHost::new(&project, ToolSettings::default()).unwrap();
    host.protect_credentials([alias.as_path()]).unwrap();
    assert!(host.inner.verify_sandbox_protected_paths().is_ok());
    fs::remove_file(&alias).unwrap();
    symlink(&inside, &alias).unwrap();
    assert_eq!(
        host.inner
            .verify_sandbox_protected_paths()
            .unwrap_err()
            .code,
        "workspace_sandbox_protected_workspace_overlap"
    );

    // The registration-time target is still protected even after a successful
    // re-resolution to a different file.
    let mut static_host = ToolHost::new(&project, ToolSettings::default()).unwrap();
    static_host.protect(&alias).unwrap();
    fs::remove_file(&alias).unwrap();
    symlink(&outside, &alias).unwrap();
    assert_eq!(
        static_host
            .inner
            .verify_sandbox_protected_paths()
            .unwrap_err()
            .code,
        "workspace_sandbox_protected_workspace_overlap"
    );
    fs::remove_file(&alias).unwrap();
    symlink(parent.path().join("absent"), &alias).unwrap();
    for host in [&host, &static_host] {
        assert_eq!(
            host.inner
                .verify_sandbox_protected_paths()
                .unwrap_err()
                .code,
            "workspace_sandbox_protected_path_unavailable"
        );
    }
}

#[test]
fn staged_failure_and_managed_rotations_do_not_accumulate_guards() {
    use std::fs;

    let temp = tempfile::tempdir().unwrap();
    let project = temp.path().join("project");
    let private = project.join("private-data");
    fs::create_dir_all(&private).unwrap();
    let mut host = ToolHost::new(&project, ToolSettings::default()).unwrap();
    host.protect(&private).unwrap();
    let failure = temp.path().join("unpublished-fixture");
    let staged = host.stage_credential_protection([&*failure]).unwrap();
    assert!(host.inner.protection().unwrap().contains(&failure));
    drop(staged);
    assert!(!host.inner.protection().unwrap().contains(&failure));

    // Simulate thousands of ordinary managed path generations without the
    // cost of disk writes; the secure directory itself is never unprotected.
    for index in 0..8200 {
        let path = private.join(format!("synthetic-{index}.key"));
        host.publish_credential_protection(host.stage_credential_protection([&*path]).unwrap());
    }
    assert_eq!(host.inner.protection().unwrap().snapshot().len(), 2);
}

#[test]
fn path_with_parent_dir_is_not_flagged_as_environment_risk() {
    let root = tempfile::tempdir().unwrap();
    let program = Path::new("/usr/bin/printf");
    let ok_path = BTreeMap::from([("PATH".into(), "/usr/bin:/opt/foo/../bar:/bin".into())]);
    assert!(
        command_context_risks(program, &ok_path, root.path()).is_empty(),
        "host PATH with .. must not trigger command_environment_risk"
    );
    for (name, value) in [
        ("TEST_VALUE", "../outside"),
        ("TEST_VALUE", "/etc/passwd"),
        ("PATH", "https://example.invalid"),
        ("PATH", "$(id)"),
        ("PATH", "`id`"),
    ] {
        let env = BTreeMap::from([(name.into(), value.into())]);
        let reasons = command_context_risks(program, &env, root.path());
        assert!(
            reasons.iter().any(|r| r == "command_environment_risk"),
            "{name}={value} must still trigger command_environment_risk"
        );
    }
}

#[test]
fn dangling_symlink_inside_home_is_rejected_by_is_non_sensitive_home_path() {
    use std::os::unix::fs::symlink;
    let Some(home) = user_home_dir() else {
        return;
    };
    let tmp = tempfile::tempdir_in(&home).unwrap();
    let dangling = tmp.path().join("dangling-etc");
    symlink("/etc/nonexistent-pa-dangling-target", &dangling).unwrap();
    let protection = Protection::default();
    assert!(!is_non_sensitive_home_path(&dangling, &protection));
    assert!(!is_non_sensitive_home_path(
        &dangling.join("child.txt"),
        &protection
    ));
}
