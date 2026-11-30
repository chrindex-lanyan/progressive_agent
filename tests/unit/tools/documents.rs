use std::sync::atomic::{AtomicU32, AtomicUsize};

fn document_fixture() -> (tempfile::TempDir, ToolHost) {
    let dir = tempfile::tempdir().unwrap();
    let settings = ToolSettings {
        document_python: Some(
            std::env::var_os("PA_DOCUMENT_TEST_PYTHON")
                .map(PathBuf::from)
                .unwrap_or_else(|| "/usr/bin/python3".into()),
        ),
        ..ToolSettings::default()
    };
    let host = ToolHost::new(dir.path(), settings).unwrap();
    (dir, host)
}
fn has_pair(args: &[String], first: &str, second: &str) -> bool {
    args.windows(2)
        .any(|pair| pair[0] == first && pair[1] == second)
}

fn observe_spawn(launch: &mut Launch) -> Arc<AtomicU32> {
    let pid = Arc::new(AtomicU32::new(0));
    let seen = pid.clone();
    launch.spawn_hook = Some(Arc::new(move |value| {
        seen.store(value, Ordering::Release);
    }));
    pid
}

fn wait_for_spawn(pid: &AtomicU32) -> u32 {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let value = pid.load(Ordering::Acquire);
        if value != 0 {
            return value;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "sandboxed plugin did not start"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

async fn wait_for_spawn_async(pid: &AtomicU32) -> u32 {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let value = pid.load(Ordering::Acquire);
        if value != 0 {
            return value;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "sandboxed plugin did not start"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

fn wait_for_reap(pid: u32) {
    let process = PathBuf::from(format!("/proc/{pid}"));
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while process.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "sandboxed plugin was not reaped"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

async fn inspect_file(host: &ToolHost, arguments: Value) -> ToolOutcome {
    let prepared = host
        .prepare(Uuid::new_v4(), "document.inspect", arguments)
        .unwrap();
    host.execute(prepared, CancellationToken::new(), Box::new(|| Ok(())))
        .await
}

#[tokio::test]
async fn document_capabilities_reports_edit_and_generate_separately() {
    let (_, host) = document_fixture();
    let plan = host
        .prepare(Uuid::new_v4(), "document.capabilities", json!({}))
        .unwrap();
    let output = host
        .execute(plan, CancellationToken::new(), Box::new(|| Ok(())))
        .await;
    assert_eq!(output.status, "completed", "{:?}", output.result);
    let hello: Hello = serde_json::from_value(output.result).unwrap();
    assert_eq!(hello.operations, ["document.inspect", "document.write"]);
    hello.validate(&PUBLIC_OPERATIONS).unwrap();
    assert_eq!(
        hello.validate(&WORKER_OPERATIONS).unwrap_err().code,
        "document_plugin_handshake"
    );
    for (name, format) in &hello.formats {
        assert_eq!(format.generate, name != "pdf" && format.inspect);
        assert_eq!(format.edit, format.inspect);
        if std::env::var_os("PA_DOCUMENT_TEST_PYTHON").is_some() {
            assert!(format.inspect);
        }
    }
    assert!(output.artifacts.is_empty());
    assert_eq!(output.effect, "none");
}

#[test]
fn document_inspect_remains_allow_because_the_parser_is_sandboxed() {
    let (dir, host) = document_fixture();
    std::fs::write(dir.path().join("doc"), b"sentinel").unwrap();
    let plan = host
        .prepare(
            Uuid::new_v4(),
            "document.inspect",
            json!({"path":"doc","format":"pdf"}),
        )
        .unwrap();
    // bwrap keeps the parser out of the workspace and off the network, so
    // reading a bounded snapshot does not require a per-call approval.
    assert_eq!(plan.risk, Risk::Allow);
}

#[test]
fn document_arguments_reject_unknown_null_ranges_and_unsupported_formats() {
    let (dir, host) = document_fixture();
    std::fs::write(dir.path().join("doc"), b"sentinel").unwrap();
    for extra in [
        json!({"format":"exe"}),
        json!({"start":0}),
        json!({"limit":65}),
        json!({"format":"pdf","limit":11}),
        json!({"sheet":1}),
        json!({"start":null}),
        json!({"sheet":null}),
        json!({"url":"https://example.invalid"}),
        json!({"expected_sha256":"bad"}),
        json!({"format":"xlsx","column_start":16384,"column_limit":2}),
    ] {
        let mut args = json!({"path":"doc","format":"docx"});
        args.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        assert!(
            host.prepare(Uuid::new_v4(), "document.inspect", args)
                .is_err()
        );
    }
    assert!(
        host.prepare(
            Uuid::new_v4(),
            "document.capabilities",
            json!({"path":"doc"})
        )
        .is_err()
    );
    assert!(
        host.prepare(
            Uuid::new_v4(),
            "document.inspect",
            json!({"path":"../escape","format":"pdf"})
        )
        .is_err()
    );
}

#[tokio::test]
async fn document_snapshot_obeys_protection_version_and_actual_admission() {
    let (dir, mut host) = document_fixture();
    let path = dir.path().join("doc");
    std::fs::write(&path, b"original").unwrap();
    let plan = host
        .prepare(
            Uuid::new_v4(),
            "document.inspect",
            json!({"path":"doc","format":"pdf"}),
        )
        .unwrap();
    let cancelled = CancellationToken::new();
    cancelled.cancel();
    let count = Arc::new(AtomicUsize::new(0));
    let starts = count.clone();
    let result = host
        .execute(
            plan,
            cancelled,
            Box::new(move || {
                starts.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }),
        )
        .await;
    assert_eq!(result.status, "cancelled");
    assert_eq!(count.load(Ordering::SeqCst), 0);
    let result = inspect_file(
        &host,
        json!({"path":"doc","format":"pdf","expected_sha256":"0".repeat(64)}),
    )
    .await;
    assert_eq!(result.result["code"], "conflict");
    assert!(result.artifacts.is_empty());
    let plan = host
        .prepare(
            Uuid::new_v4(),
            "document.inspect",
            json!({"path":"doc","format":"pdf"}),
        )
        .unwrap();
    let changed = path.clone();
    let result = host
        .execute(
            plan,
            CancellationToken::new(),
            Box::new(move || {
                std::fs::write(changed, b"replacement").unwrap();
                Ok(())
            }),
        )
        .await;
    assert_ne!(result.status, "completed");
    assert!(result.artifacts.is_empty());
    assert_eq!(std::fs::read(&path).unwrap(), b"replacement");
    host.protect(&path).unwrap();
    assert!(
        host.prepare(
            Uuid::new_v4(),
            "document.inspect",
            json!({"path":"doc","format":"pdf"})
        )
        .is_err()
    );
}

#[test]
fn document_sandbox_arguments_isolate_network_user_filesystem_and_workspace() {
    let args: Vec<String> = sandbox_args(None)
        .iter()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    for flag in [
        "--die-with-parent",
        "--new-session",
        "--unshare-all",
        "--unshare-user",
        "--unshare-net",
        "--unshare-pid",
        "--disable-userns",
        "--clearenv",
    ] {
        assert!(
            args.iter().any(|arg| arg.as_str() == flag),
            "missing {flag}"
        );
    }
    assert!(has_pair(&args, "--cap-drop", "ALL"));
    assert!(has_pair(&args, "--ro-bind", "/usr"));
    assert!(has_pair(&args, "--ro-bind", "/etc/ld.so.cache"));
    assert!(has_pair(&args, "--tmpfs", "/tmp"));
    assert!(has_pair(&args, "--remount-ro", "/"));
    assert!(has_pair(&args, "--chdir", "/tmp"));
    assert!(!args.iter().any(|arg| arg.as_str() == "--bind"));
    assert!(!args.iter().any(|arg| arg.as_str() == "--dev-bind"));
    for index in 0..args.len().saturating_sub(2) {
        if args[index] == "--ro-bind" {
            assert!(
                matches!(args[index + 2].as_str(), "/usr" | "/etc/ld.so.cache"),
                "unexpected read-only mount {}",
                args[index + 2]
            );
        }
    }
    assert!(
        !args.iter().any(|arg| arg.contains("/workspace")),
        "document sandbox must not bind the workspace"
    );

    let venv: Vec<String> = sandbox_args(Some(Path::new("/home/user/venv")))
        .iter()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    assert!(has_pair(&venv, "--ro-bind", "/home/user/venv"));
    let remount = venv
        .iter()
        .position(|arg| arg.as_str() == "--remount-ro")
        .unwrap();
    let prefix = venv
        .iter()
        .position(|arg| arg.as_str() == "/home/user/venv")
        .unwrap();
    assert!(
        prefix < remount,
        "venv bind must precede the read-only remount"
    );
}

#[test]
fn document_sandbox_refuses_missing_untrusted_or_failing_bwrap() {
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(
        bwrap_stamp(&dir.path().join("missing")).unwrap_err().code,
        "document_sandbox_unavailable"
    );
    let fake = dir.path().join("fake-bwrap");
    std::fs::write(&fake, b"#!/bin/sh\nexit 1\n").unwrap();
    std::fs::set_permissions(&fake, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    // A user-owned executable is not the root-owned /usr/bin/bwrap.
    assert_eq!(
        bwrap_stamp(&fake).unwrap_err().code,
        "document_sandbox_unavailable"
    );
    // Spawn and exit failures are reported before any document bytes are read.
    assert_eq!(
        probe_sandbox(&fake, None).unwrap_err().code,
        "document_sandbox_unavailable"
    );
    if Path::new(BWRAP).is_file() {
        assert!(bwrap_stamp(Path::new(BWRAP)).is_ok());
        assert!(probe_sandbox(Path::new(BWRAP), None).is_ok());
    }
}

#[test]
fn document_sandbox_hides_host_files_and_network() {
    if bwrap_stamp(Path::new(BWRAP)).is_err() || probe_sandbox(Path::new(BWRAP), None).is_err() {
        // The fail-closed path is covered by the test above; without a working
        // bwrap this environment cannot exercise the isolation itself.
        return;
    }
    let script = r#"
import os, socket
visible = any(os.path.exists(path) for path in ('/etc/passwd', '/home', '/workspace'))
try:
    probe = socket.create_connection(('127.0.0.1', 80), timeout=0.2)
    probe.close()
    networked = True
except OSError:
    networked = False
print('isolated' if not visible and not networked else 'leaked')
"#;
    let mut args = sandbox_args(None);
    args.extend(["/usr/bin/python3", "-c", script].map(OsString::from));
    let output = std::process::Command::new(BWRAP)
        .args(args)
        .current_dir("/")
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .unwrap();
    assert!(output.status.success());
    assert_eq!(output.stdout, b"isolated\n");
}

#[test]
fn document_plugin_is_only_launched_through_bwrap() {
    let (_, host) = document_fixture();
    let launch = Launch::freeze(&host.inner.settings).unwrap();
    let (program, argv) = sandbox_argv(&launch);
    assert_eq!(program, PathBuf::from(BWRAP));
    let argv: Vec<String> = argv
        .iter()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    assert!(
        argv.windows(4)
            .any(|pair| pair[0] == "-I" && pair[1] == "-B" && pair[2] == "-u" && pair[3] == "-c"),
        "the plugin must still receive its script through -c"
    );
    assert_eq!(
        argv.last().map(String::as_str),
        Some(launch.script.as_str())
    );
    assert_eq!(
        argv[argv.len() - 6].as_str(),
        launch.program.to_str().unwrap(),
        "the interpreter must be the sandboxed command"
    );
}

#[test]
fn document_interpreter_prefix_accepts_usr_and_standard_virtualenv_only() {
    assert_eq!(
        interpreter_prefix(Path::new("/usr/bin/python3")).unwrap(),
        None
    );
    let dir = tempfile::tempdir().unwrap();
    let prefix = dir.path().join("venv");
    std::fs::create_dir_all(prefix.join("bin")).unwrap();
    std::fs::write(prefix.join("pyvenv.cfg"), "home = /usr/bin\n").unwrap();
    std::os::unix::fs::symlink("/usr/bin/python3", prefix.join("bin/python")).unwrap();
    assert_eq!(
        interpreter_prefix(&prefix.join("bin/python")).unwrap(),
        Some(prefix.clone())
    );

    let standalone = dir.path().join("standalone/bin");
    std::fs::create_dir_all(&standalone).unwrap();
    let python = standalone.join("python");
    std::fs::write(&python, b"#!/bin/sh\n").unwrap();
    std::fs::set_permissions(&python, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    assert_eq!(
        interpreter_prefix(&python).unwrap_err().code,
        "document_python_unsupported"
    );
    assert!(!permitted_prefix(Path::new("/")));
    assert!(!permitted_prefix(Path::new("/home")));
    assert!(!permitted_prefix(Path::new("/etc")));
    assert!(permitted_prefix(Path::new("/home/user/venv")));
    assert!(permitted_prefix(Path::new("/opt/venv")));
}

#[test]
fn document_python_must_not_be_mutable_by_other_users() {
    let dir = tempfile::tempdir().unwrap();
    let python = dir.path().join("python");
    std::fs::write(&python, b"#!/bin/sh\n").unwrap();
    std::fs::set_permissions(&python, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    assert!(program_stamp(&python).is_ok());
    std::fs::set_permissions(&python, std::os::unix::fs::PermissionsExt::from_mode(0o777)).unwrap();
    assert_eq!(
        program_stamp(&python).unwrap_err().code,
        "document_python_unavailable"
    );
}

#[test]
fn document_python_configuration_preserves_virtualenv_path_and_compares_settings() {
    let settings = ToolSettings {
        document_python: Some("/opt/document-env/bin/python".into()),
        ..ToolSettings::default()
    };
    assert!(settings.validate().is_ok());
    assert!(!crate::harness_settings::same_tools(
        &settings,
        &ToolSettings::default()
    ));
    let mut bad = settings.clone();
    bad.document_python = Some("relative/python".into());
    assert_eq!(bad.validate(), Err(ToolSettingsError::DocumentPython));
    let (_, host) = document_fixture();
    let launch = Launch::freeze(&host.inner.settings).unwrap();
    assert_eq!(
        Some(&launch.program),
        host.inner.settings.document_python.as_ref()
    );
}

#[tokio::test]
async fn document_bridge_refuses_wrong_major_and_reaps_timeout_and_cancel() {
    let (_, host) = document_fixture();
    for (script, code, timeout_ms) in [
        (
            "print('{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"protocol_version\":2}}',flush=True)",
            "document_plugin_handshake",
            5000,
        ),
        (
            "print('log is not protocol',flush=True)",
            "document_plugin_frame",
            5000,
        ),
        ("import time;time.sleep(60)", "timeout", 200),
    ] {
        let mut launch = Launch::freeze(&host.inner.settings).unwrap();
        launch.script = script.into();
        let result = call(
            launch,
            None,
            &CancellationToken::new(),
            Instant::now() + Duration::from_millis(timeout_ms),
        )
        .await;
        assert_eq!(result.unwrap_err().code, code);
    }
    let mut launch = Launch::freeze(&host.inner.settings).unwrap();
    launch.script = "import time;time.sleep(60)".into();
    let cancel = CancellationToken::new();
    let trigger = cancel.clone();
    let signal = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(50)).await;
        trigger.cancel();
    });
    let result = call(
        launch,
        None,
        &cancel,
        Instant::now() + Duration::from_secs(10),
    )
    .await;
    assert_eq!(result.unwrap_err().code, "cancelled");
    signal.await.unwrap();
}

#[tokio::test]
async fn document_snapshot_limit_and_symlink_escape_reject_without_plugin_input() {
    let (dir, _) = document_fixture();
    let settings = ToolSettings {
        max_file_bytes: 8,
        ..ToolSettings::default()
    };
    let host = ToolHost::new(dir.path(), settings).unwrap();
    std::fs::write(dir.path().join("big"), [0; 9]).unwrap();
    assert_eq!(
        host.prepare(
            Uuid::new_v4(),
            "document.inspect",
            json!({"path":"big","format":"pdf"})
        )
        .unwrap_err()
        .code,
        "file_too_large"
    );
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join("outside"), b"secret").unwrap();
    std::os::unix::fs::symlink(outside.path().join("outside"), dir.path().join("escape")).unwrap();
    assert!(
        host.prepare(
            Uuid::new_v4(),
            "document.inspect",
            json!({"path":"escape","format":"pdf"})
        )
        .is_err()
    );
}

#[tokio::test]
#[ignore = "requires PA_DOCUMENT_TEST_PYTHON and PA_DOCUMENT_TEST_FIXTURES; run in the pinned plugin environment"]
async fn document_four_real_formats_keep_original_artifacts_and_bound_pagination() {
    assert!(std::env::var_os("PA_DOCUMENT_TEST_PYTHON").is_some());
    let fixtures = PathBuf::from(
        std::env::var_os("PA_DOCUMENT_TEST_FIXTURES").expect("document fixture directory"),
    );
    let (dir, host) = document_fixture();
    for format in ["docx", "xlsx", "pptx", "pdf"] {
        let name = format!("sample.{format}");
        let original = std::fs::read(fixtures.join(&name)).unwrap();
        std::fs::write(dir.path().join(&name), &original).unwrap();
        let outcome = inspect_file(&host, json!({"path":name,"format":format,"limit":1})).await;
        assert_eq!(
            outcome.status, "completed",
            "{format}: {:?}",
            outcome.result
        );
        assert_eq!(outcome.effect, "none");
        assert_eq!(outcome.result["units"].as_array().unwrap().len(), 1);
        assert_eq!(outcome.result["next_start"], 2);
        assert_eq!(outcome.result["source"]["sha256"], hash(&original));
        assert_eq!(outcome.artifacts.len(), 1);
        assert_eq!(outcome.artifacts[0].bytes, original);
        assert_eq!(outcome.artifacts[0].media_type, media_type(format).unwrap());
        assert_eq!(std::fs::read(dir.path().join(&name)).unwrap(), original);
        let next = inspect_file(&host, json!({"path":name,"format":format,"start":2,"limit":1,"expected_sha256":hash(&original)})).await;
        assert_eq!(next.status, "completed", "{format}: {:?}", next.result);
        std::fs::write(dir.path().join(&name), b"changed by outside editor").unwrap();
        let stale = inspect_file(&host, json!({"path":name,"format":format,"start":2,"limit":1,"expected_sha256":hash(&original)})).await;
        assert_eq!(stale.result["code"], "conflict");
        assert_eq!(outcome.artifacts[0].bytes, original);
    }
}

#[test]
fn document_normalized_structure_rejects_nested_unknown_fields_and_invalid_types() {
    let args: InspectArgs = serde_json::from_value(json!({"path":"doc","format":"docx"})).unwrap();
    let table = json!({"kind":"table","index":1,"rows":[[{"column":1,"text":"literal <script>","text_truncated":false}]]});
    assert!(valid_unit(&table, &args));
    for variant in 0..3 {
        let mut changed = table.clone();
        match variant {
            0 => changed["rows"][0][0]["asset"] = json!({"sha256":"forged"}),
            1 => changed["rows"][0][0]["text"] = json!({"html":"not text"}),
            _ => changed["rows"][0][0]["column"] = json!(2),
        }
        assert!(!valid_unit(&changed, &args));
    }
    let args: InspectArgs =
        serde_json::from_value(json!({"path":"doc","format":"xlsx","column_limit":1})).unwrap();
    let row = json!({"kind":"row","index":1,"cells":[{"column":1,"value":"=1+1","type":"f","text_truncated":false}]});
    assert!(valid_unit(&row, &args));
    let mut changed = row;
    changed["cells"][0]["value"] = json!({"execute":true});
    assert!(!valid_unit(&changed, &args));
    let page = json!({"kind":"page","index":1,"text":"body","text_truncated":false,"width":300,"height":400,"rotation":90});
    assert!(valid_unit(&page, &args));
    let mut changed = page;
    changed["rotation"] = json!(1);
    assert!(!valid_unit(&changed, &args));
}

#[tokio::test]
async fn document_wire_frames_reject_duplicate_ids_extra_fields_and_ambiguous_nulls() {
    for raw in [
        r#"{"jsonrpc":"2.0","id":1,"id":1,"result":{}}"#,
        r#"{"jsonrpc":"2.0","id":2,"result":{}}"#,
        r#"{"jsonrpc":"2.0","id":1,"result":{},"method":"unexpected"}"#,
        r#"{"jsonrpc":"2.0","id":1,"result":null,"error":{"code":-32000,"message":"failure","data":{"code":"document_parse_failed"}}}"#,
        r#"{"jsonrpc":"2.0","id":1,"result":{},"error":null}"#,
    ] {
        let reader = std::io::Cursor::new(format!("{raw}\n").into_bytes());
        let mut lines = FramedRead::new(reader, LinesCodec::new_with_max_length(MAX_REPLY));
        assert_eq!(
            frame(&mut lines, 1).await.unwrap_err().code,
            "document_plugin_frame"
        );
    }
}

#[tokio::test]
async fn document_timeout_reaps_the_sandboxed_child_pid() {
    let (_, host) = document_fixture();
    let mut launch = Launch::freeze(&host.inner.settings).unwrap();
    launch.script = "import time;time.sleep(60)".into();
    let pid = observe_spawn(&mut launch);
    let result = call(
        launch,
        None,
        &CancellationToken::new(),
        Instant::now() + Duration::from_millis(300),
    )
    .await;
    assert_eq!(result.unwrap_err().code, "timeout");
    // The bwrap child is the only process id Core can observe; --die-with-parent
    // makes the sandboxed interpreter exit with it.
    wait_for_reap(wait_for_spawn(&pid));
}

fn office_args(path: &str) -> Value {
    json!({"path":path,"format":"docx","operations":[{"op":"append_paragraph","text":"draft"}]})
}

#[tokio::test]
async fn document_write_admission_versions_and_no_clobber_precede_generation() {
    let (dir, mut host) = document_fixture();
    let plan = host
        .prepare(Uuid::new_v4(), "document.write", office_args("output.docx"))
        .unwrap();
    assert_eq!(plan.risk, Risk::Ask);
    assert_eq!(plan.instruction_scopes.len(), 1);
    assert_eq!(plan.instruction_scopes[0].kind, InstructionScopeKind::Write);
    let result = host
        .execute(
            plan,
            CancellationToken::new(),
            Box::new(|| Err(err("admission_revoked"))),
        )
        .await;
    assert_eq!(result.result["code"], "admission_revoked");
    assert_eq!(result.effect, "none");
    assert!(!dir.path().join("output.docx").exists());

    let plan = host
        .prepare(Uuid::new_v4(), "document.write", office_args("output.docx"))
        .unwrap();
    let cancelled = CancellationToken::new();
    cancelled.cancel();
    let result = host
        .execute(
            plan,
            cancelled,
            Box::new(|| panic!("must not admit cancellation")),
        )
        .await;
    assert_eq!(result.status, "cancelled");
    assert!(result.artifacts.is_empty());

    let plan = host
        .prepare(Uuid::new_v4(), "document.write", office_args("output.docx"))
        .unwrap();
    let output = dir.path().join("output.docx");
    let raced = output.clone();
    let result = host
        .execute(
            plan,
            CancellationToken::new(),
            Box::new(move || {
                std::fs::write(raced, b"outside writer").unwrap();
                Ok(())
            }),
        )
        .await;
    assert_ne!(result.status, "completed");
    assert_eq!(result.effect, "none");
    assert!(result.artifacts.is_empty());
    assert_eq!(std::fs::read(&output).unwrap(), b"outside writer");
    assert!(
        host.prepare(Uuid::new_v4(), "document.write", office_args("output.docx"))
            .is_err()
    );

    let source = dir.path().join("source.docx");
    std::fs::write(&source, b"original source").unwrap();
    let mut arguments = office_args("edited.docx");
    arguments["source"] = json!("source.docx");
    arguments["expected_sha256"] = json!("0".repeat(64));
    let plan = host
        .prepare(Uuid::new_v4(), "document.write", arguments.clone())
        .unwrap();
    assert_eq!(plan.instruction_scopes.len(), 2);
    let result = host
        .execute(plan, CancellationToken::new(), Box::new(|| Ok(())))
        .await;
    assert_eq!(result.result["code"], "conflict");
    assert_eq!(result.effect, "none");
    assert!(!dir.path().join("edited.docx").exists());
    arguments["expected_sha256"] = json!(hash(b"original source"));
    let plan = host
        .prepare(Uuid::new_v4(), "document.write", arguments.clone())
        .unwrap();
    let changed = source.clone();
    let result = host
        .execute(
            plan,
            CancellationToken::new(),
            Box::new(move || {
                std::fs::write(changed, b"source changed").unwrap();
                Ok(())
            }),
        )
        .await;
    assert_ne!(result.status, "completed");
    assert_eq!(result.effect, "none");
    assert!(result.artifacts.is_empty());
    assert!(!dir.path().join("edited.docx").exists());
    host.protect(&source).unwrap();
    assert!(
        host.prepare(Uuid::new_v4(), "document.write", arguments)
            .is_err()
    );
}

#[test]
fn document_write_transport_rejects_forged_or_mismatched_binary() {
    let args: DocumentWriteArgs = serde_json::from_value(office_args("output.docx")).unwrap();
    let bytes = b"PK\x03\x04";
    let mut reply = Written {
        format: "docx".into(),
        sha256: hash(bytes),
        data: base64::engine::general_purpose::STANDARD.encode(bytes),
        bytes: bytes.len(),
        operation_count: 1,
        limitations: vec!["No layout rendering".into()],
    };
    assert_eq!(
        reply.bytes(&args, MAX_WRITE).unwrap_err().code,
        "document_plugin_result"
    );
    reply.sha256 = "0".repeat(64);
    assert!(reply.bytes(&args, MAX_WRITE).is_err());
    reply.format = "xlsx".into();
    assert!(reply.bytes(&args, MAX_WRITE).is_err());
    reply.data = "unbounded".repeat(100);
    assert!(reply.bytes(&args, 10).is_err());
}

#[test]
fn document_write_pdf_envelope_rejects_missing_or_misdirected_xref() {
    for bytes in [
        b"".as_slice(),
        b"%PDF-1.3\n%%EOF\n",
        b"%PDF-1.3\nxref\nstartxref\n0\n%%EOF\n",
        b"%PDF-1.3\nxref\nstartxref\n184467440737095516160\n%%EOF\n",
        b"%PDF-1.3\nxxref\nstartxref\n9\n%%EOF\n",
        b"%PDF-1.3\nxref\nstartxref\n9\n%%EOF\ntrailing payload",
    ] {
        assert_eq!(
            validate_written_pdf(bytes).unwrap_err().code,
            "document_plugin_result"
        );
    }
}

async fn write_document_file(host: &ToolHost, arguments: Value) -> ToolOutcome {
    let plan = host
        .prepare(Uuid::new_v4(), "document.write", arguments)
        .unwrap();
    host.execute(plan, CancellationToken::new(), Box::new(|| Ok(())))
        .await
}

#[tokio::test]
#[ignore = "requires PA_DOCUMENT_TEST_PYTHON; run in the pinned plugin environment"]
async fn document_write_three_formats_create_and_edit_copies_keep_originals() {
    assert!(std::env::var_os("PA_DOCUMENT_TEST_PYTHON").is_some());
    let (dir, host) = document_fixture();
    for (format, operations) in [
        ("docx", json!([{"op":"append_paragraph","text":"original"}])),
        (
            "xlsx",
            json!([{"op":"set_cell","sheet":1,"row":1,"column":1,"value":"original"}]),
        ),
        (
            "pptx",
            json!([{"op":"add_slide","title":"original","text":"body"}]),
        ),
    ] {
        let name = format!("new.{format}");
        let outcome = write_document_file(
            &host,
            json!({"path":name,"format":format,"operations":operations}),
        )
        .await;
        assert_eq!(
            outcome.status, "completed",
            "{format}: {:?}",
            outcome.result
        );
        assert_eq!(outcome.effect, "confirmed");
        assert_eq!(outcome.artifacts.len(), 1);
        let original = std::fs::read(dir.path().join(&name)).unwrap();
        assert_eq!(outcome.artifacts[0].bytes, original);
        assert_eq!(outcome.result["sha256"], hash(&original));
        assert_eq!(outcome.result["path"], name);
        assert_eq!(
            std::fs::metadata(dir.path().join(&name)).unwrap().mode() & 0o777,
            0o600
        );
        let inspected = inspect_file(&host, json!({"path":name,"format":format})).await;
        assert_eq!(
            inspected.status, "completed",
            "{format}: {:?}",
            inspected.result
        );
        assert!(inspected.result["units"].to_string().contains("original"));
        let edit = match format {
            "docx" => json!({"op":"replace_paragraph","index":1,"text":"edited"}),
            "xlsx" => json!({"op":"set_cell","sheet":1,"row":1,"column":1,"value":"edited"}),
            _ => {
                json!({"op":"replace_text","slide":1,"shape":inspected.result["units"][0]["shapes"][0]["id"],"text":"edited"})
            }
        };
        let copy = format!("edited.{format}");
        let written = write_document_file(&host,json!({"path":copy,"format":format,"source":name,"expected_sha256":hash(&original),"operations":[edit]})).await;
        assert_eq!(
            written.status, "completed",
            "{format}: {:?}",
            written.result
        );
        assert_eq!(written.result["source"]["sha256"], hash(&original));
        assert_eq!(std::fs::read(dir.path().join(&name)).unwrap(), original);
        assert_ne!(written.artifacts[0].bytes, original);
        let inspected = inspect_file(&host, json!({"path":copy,"format":format})).await;
        assert_eq!(
            inspected.status, "completed",
            "{format}: {:?}",
            inspected.result
        );
        assert!(inspected.result["units"].to_string().contains("edited"));
    }
    let mut settings = host.inner.settings.clone();
    settings.max_output_bytes = 128;
    settings.preview_bytes = 128;
    let limited = ToolHost::new(dir.path(), settings).unwrap();
    let result = write_document_file(&limited, office_args("limited.docx")).await;
    assert_eq!(result.result["code"], "document_output_limit");
    assert_eq!(result.effect, "none");
    assert!(result.artifacts.is_empty());
    assert!(!dir.path().join("limited.docx").exists());
}

#[tokio::test]
#[ignore = "requires PA_DOCUMENT_TEST_PYTHON and PA_DOCUMENT_TEST_FIXTURES; run in the pinned plugin environment"]
async fn document_write_pdf_reorders_then_rotates_an_unchanged_source_copy() {
    assert!(std::env::var_os("PA_DOCUMENT_TEST_PYTHON").is_some());
    let fixtures = PathBuf::from(
        std::env::var_os("PA_DOCUMENT_TEST_FIXTURES").expect("document fixture directory"),
    );
    let (dir, host) = document_fixture();
    let source = "source.pdf";
    let output = "edited.pdf";
    let original = std::fs::read(fixtures.join("sample.pdf")).unwrap();
    let source_sha = hash(&original);
    std::fs::write(dir.path().join(source), &original).unwrap();

    let args = json!({
        "path":output,"format":"pdf","source":source,"expected_sha256":source_sha,
        "operations":[
            {"op":"select_pages","pages":[2,1]},
            {"op":"rotate_pages","pages":[1],"degrees":90}
        ]
    });

    let mut no_source = args.clone();
    let fields = no_source.as_object_mut().unwrap();
    fields.remove("source");
    fields.remove("expected_sha256");
    assert!(
        host.prepare(Uuid::new_v4(), "document.write", no_source)
            .is_err()
    );
    for operation in [
        json!({"op":"select_pages","pages":[1,1]}),
        json!({"op":"select_pages","pages":[0]}),
        json!({"op":"select_pages","pages":[10001]}),
        json!({"op":"select_pages","pages":[1],"unexpected":true}),
        json!({"op":"rotate_pages","pages":[1],"degrees":45}),
    ] {
        let mut invalid = args.clone();
        invalid["operations"] = json!([operation]);
        assert!(
            host.prepare(Uuid::new_v4(), "document.write", invalid)
                .is_err()
        );
    }

    let mut stale = args.clone();
    stale["expected_sha256"] = json!("0".repeat(64));
    let stale = write_document_file(&host, stale).await;
    assert_eq!(stale.result["code"], "conflict");
    assert_eq!(stale.effect, "none");
    assert!(stale.artifacts.is_empty());

    let mut out_of_range = args.clone();
    out_of_range["operations"] = json!([
        {"op":"select_pages","pages":[2]},
        {"op":"rotate_pages","pages":[2],"degrees":90}
    ]);
    let out_of_range = write_document_file(&host, out_of_range).await;
    assert_eq!(out_of_range.result["code"], "invalid_document_range");
    assert_eq!(out_of_range.effect, "none");
    assert!(out_of_range.artifacts.is_empty());
    assert!(!dir.path().join(output).exists());
    assert_eq!(std::fs::read(dir.path().join(source)).unwrap(), original);

    let written = write_document_file(&host, args).await;
    assert_eq!(written.status, "completed", "{:?}", written.result);
    assert_eq!(written.effect, "confirmed");
    assert_eq!(
        written.result["source"],
        json!({
            "path":source,"sha256":source_sha,"bytes":original.len(),"media_type":"application/pdf"
        })
    );
    assert_eq!(written.result["operation_count"], 2);
    assert_eq!(written.artifacts.len(), 1);
    assert_eq!(written.artifacts[0].media_type, "application/pdf");
    let saved = std::fs::read(dir.path().join(output)).unwrap();
    assert_eq!(written.result["sha256"], hash(&saved));
    assert_eq!(written.artifacts[0].bytes, saved);
    assert_ne!(saved, original);
    assert_eq!(std::fs::read(dir.path().join(source)).unwrap(), original);

    let inspected = inspect_file(&host, json!({"path":output,"format":"pdf"})).await;
    assert_eq!(inspected.status, "completed", "{:?}", inspected.result);
    let pages = inspected.result["units"].as_array().unwrap();
    assert_eq!(pages.len(), 2);
    for (index, (text, rotation)) in [("Second PDF page", 90), ("First PDF page", 0)]
        .into_iter()
        .enumerate()
    {
        assert_eq!(pages[index]["index"], index + 1);
        assert_eq!(pages[index]["text"].as_str().unwrap().trim(), text);
        assert_eq!(pages[index]["rotation"], rotation);
    }
}

fn root_document_gate<'a>(
    cancel: &'a CancellationToken,
    check: &'a CheckRootDocument,
) -> RootDocumentSourceGate<'a> {
    RootDocumentSourceGate {
        cancel,
        check,
        not_after: std::time::Instant::now() + Duration::from_secs(2),
    }
}

fn root_document_options(
    gate: &Arc<crate::workspace_gate::WorkspaceGate>,
    cancel: CancellationToken,
    check: CheckRootDocument,
    start: StartFn,
) -> RootDocumentExecution {
    RootDocumentExecution {
        cancel,
        start,
        check,
        run_not_after: std::time::Instant::now() + Duration::from_secs(30),
        workspace: Arc::new(gate.execute().unwrap()),
    }
}

#[tokio::test]
async fn root_document_host_denies_ungranted_legacy_and_stale_paths_before_open() {
    use crate::workspace_roots::RootScope;

    let (_workspace, primary) = document_fixture();
    let root = tempfile::tempdir().unwrap();
    let ordinary = primary.attached_root(root.path(), RootScope::Read).unwrap();
    let host = primary
        .attached_root_with_document_read(root.path(), RootScope::Read)
        .unwrap();
    let gate = crate::workspace_gate::WorkspaceGate::new(false);
    let cancel = CancellationToken::new();
    let check: CheckRootDocument = Arc::new(|| Ok(()));
    let root_id = Uuid::new_v4();
    let args = json!({"path":"original.pdf","format":"pdf"});
    assert_eq!(
        ordinary
            .prepare_root_document_inspect(
                Uuid::new_v4(),
                root_id,
                args.clone(),
                root_document_gate(&cancel, &check),
            )
            .unwrap_err()
            .code,
        "workspace_root_scope_required"
    );
    for bad in [
        json!({"path":root.path().join("original.pdf"),"format":"pdf"}),
        json!({"path":"https://example.invalid/doc","format":"pdf"}),
        json!({"path":"file:original.pdf","format":"pdf"}),
        json!({"document_id":Uuid::new_v4(),"format":"pdf"}),
        json!({"path":"original.pdf","format":"pdf","expected_sha256":null}),
        json!({"path":"original.pdf","format":"pdf","root_id":root_id}),
    ] {
        assert!(
            host.prepare_root_document_inspect(
                Uuid::new_v4(),
                root_id,
                bad,
                root_document_gate(&cancel, &check),
            )
            .unwrap_err()
            .format_error
        );
    }
    let leaf = root.path().join("original.pdf");
    std::fs::write(&leaf, b"unchanged").unwrap();
    let make = || {
        host.prepare_root_document_inspect(
            Uuid::new_v4(),
            root_id,
            args.clone(),
            root_document_gate(&cancel, &check),
        )
        .unwrap()
    };
    assert!(
        host.prepare(Uuid::new_v4(), "document.inspect", args.clone())
            .is_err()
    );
    let generic = host
        .execute(
            make(),
            cancel.clone(),
            Box::new(|| panic!("generic dispatch admitted root document")),
        )
        .await;
    assert_eq!(generic.result["code"], "workspace_root_scope_required");
    let new_host = primary
        .attached_root_with_document_read(root.path(), RootScope::Read)
        .unwrap();
    let error = new_host
        .execute_root_document_inspect(
            make(),
            root_document_options(
                &gate,
                cancel.clone(),
                check.clone(),
                Box::new(|| panic!("changed host admitted stale plan")),
            ),
        )
        .await
        .err()
        .unwrap();
    assert_eq!(error.code, "prepared_plan_changed");
    let missing = make();
    std::fs::remove_file(&leaf).unwrap();
    let worker_cancel = cancel.clone();
    let cancelling: CheckRootDocument = Arc::new(move || {
        worker_cancel.cancel();
        Ok(())
    });
    let error = host
        .execute_root_document_inspect(
            missing,
            root_document_options(
                &gate,
                cancel.clone(),
                cancelling,
                Box::new(|| panic!("cancelled preflight admitted source")),
            ),
        )
        .await
        .err()
        .unwrap();
    assert_eq!(error.code, "cancelled");
}

#[tokio::test]
async fn root_document_dropped_waiter_keeps_workspace_until_active_read_exits() {
    use crate::workspace_roots::RootScope;
    use std::sync::mpsc;

    let (_workspace, primary) = document_fixture();
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("original.pdf"), b"read sentinel").unwrap();
    let host = Arc::new(
        primary
            .attached_root_with_document_read(root.path(), RootScope::Read)
            .unwrap(),
    );
    let gate = crate::workspace_gate::WorkspaceGate::new(false);
    let cancel = CancellationToken::new();
    let started = Arc::new(AtomicBool::new(false));
    let worker_started = started.clone();
    let (entered, waiting) = tokio::sync::oneshot::channel();
    let (resume, release) = mpsc::channel();
    let pause = Mutex::new(Some((entered, release)));
    let check: CheckRootDocument = Arc::new(move || {
        if worker_started.load(Ordering::Acquire) {
            let pause = pause.lock().unwrap().take();
            if let Some((entered, release)) = pause {
                entered.send(()).unwrap();
                release.recv_timeout(Duration::from_secs(5)).unwrap();
            }
        }
        Ok(())
    });
    let plan = host
        .prepare_root_document_inspect(
            Uuid::new_v4(),
            Uuid::new_v4(),
            json!({"path":"original.pdf","format":"pdf"}),
            root_document_gate(&cancel, &check),
        )
        .unwrap();
    let options = root_document_options(
        &gate,
        cancel,
        check,
        Box::new(move || {
            started.store(true, Ordering::Release);
            Ok(())
        }),
    );
    let waiter =
        tokio::spawn(async move { host.execute_root_document_inspect(plan, options).await });
    tokio::time::timeout(Duration::from_secs(5), waiting)
        .await
        .unwrap()
        .unwrap();
    waiter.abort();
    assert!(waiter.await.err().unwrap().is_cancelled());
    assert_eq!(gate.begin_change().err().unwrap().code, crate::wire::BUSY);
    resume.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while gate.begin_change().is_err() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn root_document_dropped_waiter_reaps_path_only_parser() {
    use crate::workspace_roots::RootScope;

    let (_workspace, primary) = document_fixture();
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("original.pdf"), b"parser sentinel").unwrap();
    let host = Arc::new(
        primary
            .attached_root_with_document_read(root.path(), RootScope::Read)
            .unwrap(),
    );
    let gate = crate::workspace_gate::WorkspaceGate::new(false);
    let cancel = CancellationToken::new();
    let check: CheckRootDocument = Arc::new(|| Ok(()));
    let mut plan = host
        .prepare_root_document_inspect(
            Uuid::new_v4(),
            Uuid::new_v4(),
            json!({"path":"original.pdf","format":"pdf"}),
            root_document_gate(&cancel, &check),
        )
        .unwrap();
    let pid = {
        let Plan::RootDocumentInspect(root_plan) = &mut plan.plan else {
            panic!("wrong plan");
        };
        root_plan.launch.script = "import time;time.sleep(60)".into();
        root_plan.launch.script_hash = hash(root_plan.launch.script.as_bytes());
        observe_spawn(&mut root_plan.launch)
    };
    plan.seal = seal(&plan);
    plan.digest = plan.seal.clone();

    let options = root_document_options(&gate, cancel, check, Box::new(|| Ok(())));
    let waiter =
        tokio::spawn(async move { host.execute_root_document_inspect(plan, options).await });
    let pid = wait_for_spawn_async(&pid).await;
    let process = PathBuf::from(format!("/proc/{pid}"));
    assert!(process.exists());
    assert_eq!(gate.begin_change().err().unwrap().code, crate::wire::BUSY);
    waiter.abort();
    assert!(waiter.await.err().unwrap().is_cancelled());
    tokio::time::timeout(Duration::from_secs(5), async {
        while gate.begin_change().is_err() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(
        !process.exists(),
        "workspace was released before parser reap"
    );
}

#[tokio::test]
#[ignore = "requires PA_DOCUMENT_TEST_PYTHON and PA_DOCUMENT_TEST_FIXTURES"]
async fn root_document_inspects_four_formats_without_returning_original_artifacts() {
    use crate::workspace_roots::RootScope;

    let fixtures = PathBuf::from(
        std::env::var_os("PA_DOCUMENT_TEST_FIXTURES").expect("document fixture directory"),
    );
    let (_workspace, primary) = document_fixture();
    let root = tempfile::tempdir().unwrap();
    let host = primary
        .attached_root_with_document_read(root.path(), RootScope::Read)
        .unwrap();
    let gate = crate::workspace_gate::WorkspaceGate::new(false);
    let root_id = Uuid::new_v4();
    for format in ["docx", "xlsx", "pptx", "pdf"] {
        let name = format!("sample.{format}");
        let raw = std::fs::read(fixtures.join(&name)).unwrap();
        let digest = hash(&raw);
        let leaf = root.path().join(&name);
        std::fs::write(&leaf, &raw).unwrap();
        let cancel = CancellationToken::new();
        let check: CheckRootDocument = Arc::new(|| Ok(()));
        let plan = host
            .prepare_root_document_inspect(
                Uuid::new_v4(),
                root_id,
                json!({"path":name,"format":format,"expected_sha256":digest,"limit":1}),
                root_document_gate(&cancel, &check),
            )
            .unwrap();
        let result = host
            .execute_root_document_inspect(
                plan,
                root_document_options(&gate, cancel, check, Box::new(|| Ok(()))),
            )
            .await
            .unwrap();
        assert!(std::time::Instant::now() < result.publish_not_after);
        assert_eq!(result.outcome.status, "completed");
        assert_eq!(result.outcome.effect, "read");
        assert!(result.outcome.artifacts.is_empty());
        assert_eq!(result.outcome.result["format"], format);
        assert_eq!(
            result.outcome.result["source"],
            json!({
                "root_id":root_id,"path":name,"sha256":digest,
                "bytes":raw.len(),"media_type":media_type(format).unwrap(),
            })
        );
        assert!(result.outcome.result.to_string().len() <= 64 * 1024);
        assert_eq!(std::fs::read(leaf).unwrap(), raw);
    }
}

#[tokio::test]
async fn root_document_source_rejects_replacement_links_limits_and_wrong_sha() {
    use crate::workspace_roots::RootScope;

    let (_workspace, primary) = document_fixture();
    let root = tempfile::tempdir().unwrap();
    let host = primary
        .attached_root_with_document_read(root.path(), RootScope::Read)
        .unwrap();
    let gate = crate::workspace_gate::WorkspaceGate::new(false);
    let cancel = CancellationToken::new();
    let check: CheckRootDocument = Arc::new(|| Ok(()));
    let root_id = Uuid::new_v4();
    let prepare = |arguments| {
        host.prepare_root_document_inspect(
            Uuid::new_v4(),
            root_id,
            arguments,
            root_document_gate(&cancel, &check),
        )
    };
    let original = root.path().join("original.pdf");
    std::fs::write(&original, b"original").unwrap();
    let args = json!({"path":"original.pdf","format":"pdf"});
    let plan = prepare(args.clone()).unwrap();
    let replacement = root.path().join("replacement.pdf");
    std::fs::write(&replacement, b"replacement").unwrap();
    std::fs::rename(replacement, &original).unwrap();
    let error = host
        .execute_root_document_inspect(
            plan,
            root_document_options(
                &gate,
                cancel.clone(),
                check.clone(),
                Box::new(|| panic!("replaced source reached StartFn")),
            ),
        )
        .await
        .err()
        .unwrap();
    assert_eq!(error.code, "conflict");

    let alias = root.path().join("alias.pdf");
    std::fs::hard_link(&original, &alias).unwrap();
    assert_eq!(
        prepare(args.clone()).unwrap_err().code,
        "hard_link_unsupported"
    );
    std::fs::remove_file(alias).unwrap();

    let too_large = std::fs::File::create(root.path().join("large.pdf")).unwrap();
    too_large.set_len(ROOT_SOURCE_LIMIT as u64 + 1).unwrap();
    assert_eq!(
        prepare(json!({"path":"large.pdf","format":"pdf"}))
            .unwrap_err()
            .code,
        "file_too_large"
    );

    let plan = prepare(json!({"path":"original.pdf","format":"pdf",
                             "expected_sha256":"0".repeat(64)}))
    .unwrap();
    let started = Arc::new(AtomicBool::new(false));
    let worker_started = started.clone();
    let error = host
        .execute_root_document_inspect(
            plan,
            root_document_options(
                &gate,
                cancel.clone(),
                check.clone(),
                Box::new(move || {
                    worker_started.store(true, Ordering::Release);
                    Ok(())
                }),
            ),
        )
        .await
        .err()
        .unwrap();
    assert!(started.load(Ordering::Acquire));
    assert_eq!(error.code, "conflict");
    assert_eq!(std::fs::read(original).unwrap(), b"replacement");
}

#[tokio::test]
async fn root_document_output_cap_includes_verified_source_envelope() {
    use crate::workspace_roots::RootScope;

    let (_workspace, primary) = document_fixture();
    assert!(primary.inner.settings.max_output_bytes > 64 * 1024);
    let root = tempfile::tempdir().unwrap();
    let host = primary
        .attached_root_with_document_read(root.path(), RootScope::Read)
        .unwrap();
    assert_eq!(host.inner.settings.max_output_bytes, 64 * 1024);
    let leaf = root.path().join("original.docx");
    std::fs::write(&leaf, b"fixture bytes").unwrap();
    let gate = crate::workspace_gate::WorkspaceGate::new(false);
    let cancel = CancellationToken::new();
    let check: CheckRootDocument = Arc::new(|| Ok(()));
    let mut plan = host
        .prepare_root_document_inspect(
            Uuid::new_v4(),
            Uuid::new_v4(),
            json!({"path":"original.docx","format":"docx","limit":5}),
            root_document_gate(&cancel, &check),
        )
        .unwrap();
    let Plan::RootDocumentInspect(root_plan) = &mut plan.plan else {
        panic!("wrong plan");
    };
    let fixture = r#"
def dependency(distribution, module, expected):
    return dict(package=distribution, required_version=expected, version=expected,
                ready=True, code='ready')

def inspect(params, hello):
    units = [dict(index=i, kind='paragraph', text='', text_truncated=False) for i in range(1, 6)]
    result = dict(format='docx', sha256=params['sha256'], unit='block', total_units=5,
                  start=1, next_start=None, units=units, structure={},
                  limitations=hello['formats']['docx']['limitations'], untrusted=True, writes=False)
    target = 64 * 1024 - 1
    remaining = target - len(encode(result))
    for item in units:
        width = min(remaining, MAX_TEXT)
        item['text'] = 'x' * width
        remaining -= width
    assert remaining == 0 and len(encode(result)) == target
    # The raw result fits 64 KiB. Its verified source envelope does not.
    assert params['output_bytes'] < target
    return result
"#;
    let entry = "\nif __name__ == '__main__':";
    assert!(root_plan.launch.script.contains(entry));
    root_plan.launch.script = root_plan
        .launch
        .script
        .replace(entry, &format!("{fixture}{entry}"));
    root_plan.launch.script_hash = hash(root_plan.launch.script.as_bytes());
    plan.seal = seal(&plan);
    plan.digest = plan.seal.clone();

    let result = host
        .execute_root_document_inspect(
            plan,
            root_document_options(&gate, cancel, check, Box::new(|| Ok(()))),
        )
        .await;
    assert_eq!(result.err().unwrap().code, "document_output_limit");
    assert_eq!(std::fs::read(leaf).unwrap(), b"fixture bytes");
}

#[tokio::test]
async fn root_document_parser_launch_rechecks_after_program_stamp() {
    fn inspection<'a>(args: &'a InspectArgs, check: &'a CheckRootDocument) -> Input<'a> {
        Input::Inspect(InspectInput {
            args,
            bytes: b"fixture",
            digest: "unused",
            output_bytes: 4096,
            admission: InspectAdmission::AttachedRoot(check),
        })
    }

    let (_, host) = document_fixture();
    let mut launch = Launch::freeze(&host.inner.settings).unwrap();
    launch.script = "import time;time.sleep(60)".into();
    // Count actual sandbox spawns; an unwritten marker would prove nothing now
    // that the plugin cannot write to the host during preflight checks.
    let spawns = Arc::new(AtomicUsize::new(0));
    let counted = spawns.clone();
    launch.spawn_hook = Some(Arc::new(move |_| {
        counted.fetch_add(1, Ordering::SeqCst);
    }));
    let args: InspectArgs = decode(&json!({"path":"original.pdf","format":"pdf"})).unwrap();
    let cancelled = CancellationToken::new();
    let worker_cancel = cancelled.clone();
    let check: CheckRootDocument = Arc::new(move || {
        worker_cancel.cancel();
        Ok(())
    });
    let invalid = Launch {
        program_stamp: Value::Null,
        ..launch.clone()
    };
    let result = call(
        invalid,
        Some(inspection(&args, &check)),
        &cancelled,
        Instant::now() + Duration::from_secs(2),
    )
    .await;
    assert_eq!(result.unwrap_err().code, "document_python_changed");
    assert!(
        !cancelled.is_cancelled(),
        "preflight ran before interpreter metadata"
    );
    let result = call(
        launch.clone(),
        Some(inspection(&args, &check)),
        &cancelled,
        Instant::now() + Duration::from_secs(2),
    )
    .await;
    assert_eq!(result.unwrap_err().code, "cancelled");
    assert!(cancelled.is_cancelled());
    assert_eq!(spawns.load(Ordering::SeqCst), 0);

    let revoked: CheckRootDocument = Arc::new(|| Err(err("workspace_root_not_granted")));
    let result = call(
        launch,
        Some(inspection(&args, &revoked)),
        &CancellationToken::new(),
        Instant::now() + Duration::from_secs(2),
    )
    .await;
    assert_eq!(result.unwrap_err().code, "workspace_root_not_granted");
    assert_eq!(spawns.load(Ordering::SeqCst), 0);
}
