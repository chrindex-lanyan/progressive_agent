use super::*;
use std::path::{Path, PathBuf};

const STORED_TEST_TOKEN: &str = "synthetic-fallback-token-not-a-secret";

fn auto_login_config(data_dir: &Path) -> Config {
    let mut config = Config {
        data_dir: data_dir.to_owned(),
        ..Config::default()
    };
    // A per-test variable name guarantees the override is absent without
    // mutating the process environment shared by the test runner.
    config.ingress.config["token_env"] =
        json!(format!("PA_TEST_TOKEN_{}", Uuid::new_v4().simple()));
    config
}

#[test]
fn terminal_login_requires_the_preset_and_a_numeric_loopback_bind() {
    for bind in ["127.0.0.1", "127.0.0.2", "::1"] {
        assert!(terminal_login_allowed(true, Some(bind)));
        assert!(!terminal_login_allowed(false, Some(bind)));
    }
    for bind in [
        None,
        Some("localhost"),
        Some("0.0.0.0"),
        Some("::"),
        Some("192.0.2.1"),
    ] {
        assert!(!terminal_login_allowed(true, bind));
    }
}

#[test]
fn terminal_login_uses_a_fresh_token_even_with_an_existing_fallback_file() {
    let root = tempfile::tempdir().unwrap();
    let config = auto_login_config(root.path());
    let first = auto_ingress_token(&config, true).unwrap().unwrap();
    assert!(valid_ingress_token(&first.value));
    let mut stderr = Vec::new();
    first
        .announce(root.path(), "http://127.0.0.1:8787", true, &mut stderr)
        .unwrap();
    let stderr = String::from_utf8(stderr).unwrap();
    assert!(stderr.contains(&format!("login token: {}", first.value)));
    assert!(!root.path().join(INGRESS_TOKEN_FILE).exists());

    let fallback = save_ingress_token(root.path(), STORED_TEST_TOKEN).unwrap();
    let next = auto_ingress_token(&config, true).unwrap().unwrap();
    assert!(first.value != next.value && next.value != STORED_TEST_TOKEN);
    let mut stderr = Vec::new();
    next.announce(root.path(), "http://[::1]:8787", true, &mut stderr)
        .unwrap();
    let stderr = String::from_utf8(stderr).unwrap();
    assert!(stderr.contains(&format!("login token: {}", next.value)));
    assert!(!stderr.contains(STORED_TEST_TOKEN));
    assert!(std::fs::read_to_string(fallback).unwrap().trim() == STORED_TEST_TOKEN);
}

#[test]
fn file_login_reuses_its_protected_token_without_echoing_it() {
    let root = tempfile::tempdir().unwrap();
    let config = auto_login_config(root.path());
    let fallback = save_ingress_token(root.path(), STORED_TEST_TOKEN).unwrap();
    let token = auto_ingress_token(&config, false).unwrap().unwrap();
    assert!(token.value == STORED_TEST_TOKEN);
    let mut stderr = Vec::new();
    // Becoming a foreground job later must not reveal the persistent token.
    token
        .announce(root.path(), "http://127.0.0.1:8787", true, &mut stderr)
        .unwrap();
    let stderr = String::from_utf8(stderr).unwrap();
    assert!(stderr.contains(&format!("token file: {}", fallback.display())));
    assert!(!stderr.contains(STORED_TEST_TOKEN));
}

#[test]
fn terminal_login_saves_the_active_token_if_display_is_no_longer_allowed() {
    for (foreground, endpoint) in [
        (false, "http://127.0.0.1:8787"),
        (true, "http://0.0.0.0:8787"),
    ] {
        let root = tempfile::tempdir().unwrap();
        let config = auto_login_config(root.path());
        let token = auto_ingress_token(&config, true).unwrap().unwrap();
        // Exercise overwriting an old fallback while preserving private permissions.
        let path = save_ingress_token(root.path(), STORED_TEST_TOKEN).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        }
        let mut stderr = Vec::new();
        token
            .announce(root.path(), endpoint, foreground, &mut stderr)
            .unwrap();
        let stderr = String::from_utf8(stderr).unwrap();
        assert!(stderr.contains(&format!("token file: {}", path.display())));
        assert!(!stderr.contains(&token.value));
        assert!(std::fs::read_to_string(&path).unwrap().trim() == token.value);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }
}

#[tokio::test]
async fn private_events_route_only_to_the_live_owning_ingress_and_client() {
    let root = tempfile::tempdir().unwrap();
    let workspace = root.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    let core = Core::new(
        crate::storage::Storage::open(&root.path().join("data"), &workspace).unwrap(),
        4,
    );
    core.initialized();
    let owner = Uuid::new_v4();
    let other = Uuid::new_v4();
    let client_ref: Uuid = core
        .handle(owner, "client.open", json!({"key":"first"}))
        .await
        .unwrap()["client_ref"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    core.handle(owner, "client.open", json!({"key":"second"}))
        .await
        .unwrap();
    core.handle(other, "client.open", json!({"key":"third"}))
        .await
        .unwrap();
    let event = wire::CoreEvent {
        client_ref,
        event: wire::notification(
            "grant.revoked",
            json!({"grant_id":Uuid::new_v4(),"scope":"read","target":"global"}),
        ),
    };
    let frame = client_event_frame(&core, owner, event.clone()).unwrap();
    assert_eq!(frame["params"], json!(event));
    assert!(client_event_frame(&core, other, event.clone()).is_none());
    core.handle(owner, "client.close", json!({"client_ref":client_ref}))
        .await
        .unwrap();
    assert!(client_event_frame(&core, owner, event).is_none());
}

// Run the lib-test binary itself as an ingress fixture, so large unframed
// stdout/stderr and authenticated RPC go through the real Host spawn path.
#[tokio::test]
#[ignore = "fixture spawned by managed_ingress_loopback_drains_logs_and_retains_buffered_frames"]
async fn managed_ingress_child_fixture() {
    use crate::wire::loopback as auth;
    use std::io::BufRead;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    if std::env::var_os(auth::ENV).as_deref() != Some(std::ffi::OsStr::new(auth::MODE)) {
        return;
    }
    let mut packet = zeroize::Zeroizing::new(Vec::new());
    std::io::stdin()
        .lock()
        .read_until(b'\n', &mut packet)
        .unwrap();
    let bootstrap: auth::Bootstrap = auth::decode_line(&packet).unwrap();
    drop(packet);
    // Both pipes must be drained before the child can reach the handshake.
    use std::io::Write;
    let noise = vec![b'N'; 256 * 1024];
    std::io::stdout().lock().write_all(&noise).unwrap();
    std::io::stderr().lock().write_all(&noise).unwrap();
    let stream = tokio::net::TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, bootstrap.port))
        .await
        .unwrap();
    let (read, mut write) = stream.into_split();
    let mut read = BufReader::new(read);
    let hello = auth::ClientHello {
        instance: bootstrap.instance,
        challenge: auth::Secret::random().unwrap(),
    };
    write
        .write_all(&auth::encode_line(&hello).unwrap())
        .await
        .unwrap();
    let response: auth::HostProof =
        auth::decode_line(&auth::read_line(&mut read).await.unwrap()).unwrap();
    assert!(auth::verify_host(
        &bootstrap.nonce,
        &hello,
        &response.challenge,
        &response.proof
    ));
    let proof = auth::ClientProof {
        proof: auth::client_proof(&bootstrap.nonce, &hello, &response.challenge),
    };
    write
        .write_all(&auth::encode_line(&proof).unwrap())
        .await
        .unwrap();
    let mut frame = String::new();
    read.read_line(&mut frame).await.unwrap();
    let request: Value = serde_json::from_str(&frame).unwrap();
    assert_eq!(request["method"], "plugin.initialize");
    assert_eq!(
        request["params"]["plugin_instance"],
        json!(bootstrap.instance)
    );
    if request["params"]["config"]["fixture_init_failure"] == true {
        let failure = wire::failure(
            request["id"].clone(),
            RpcError::new(-32082, "private fixture diagnostic")
                .with_data(json!({"detail": "private fixture data"})),
        );
        write
            .write_all(format!("{failure}\n").as_bytes())
            .await
            .unwrap();
        return;
    }
    let ready = PluginReady {
        plugin_type: "access".into(),
        endpoint: "http://127.0.0.1:1".into(),
        authentication: "fixture".into(),
    };
    // Combine Ready and the next valid RPC frame in one write. No reader
    // replacement is allowed to silently discard the second frame.
    let ready = wire::success(request["id"].clone(), json!(ready));
    write
        .write_all(
            format!(
                "{ready}\n{}\n",
                wire::notification("fixture.noise_done", json!({}))
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    frame.clear();
    read.read_line(&mut frame).await.unwrap();
    let request: Value = serde_json::from_str(&frame).unwrap();
    assert_eq!(request["method"], "plugin.shutdown");
}

fn managed_ingress_loopback_fixture_config() -> Config {
    let mut config = Config::default();
    config.ingress.command = Some(std::env::current_exe().unwrap());
    config.ingress.args = [
        "--ignored",
        "--exact",
        "host::tests::managed_ingress_child_fixture",
        "--nocapture",
    ]
    .into_iter()
    .map(String::from)
    .collect();
    config.ingress.transport = IngressTransport::Loopback;
    config.ingress.config = json!({}); // no auto-generated login token
    config
}

#[tokio::test]
async fn managed_ingress_loopback_drains_logs_and_retains_buffered_frames() {
    let mut plugin = start(
        &managed_ingress_loopback_fixture_config(),
        &CancellationToken::new(),
        None,
    )
    .await
    .unwrap();
    let extra = timeout(Duration::from_secs(2), plugin.input.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let extra: Value = serde_json::from_str(&extra).unwrap();
    assert_eq!(extra["method"], "fixture.noise_done");
    plugin
        .output
        .send(wire::request(json!(1), "plugin.shutdown", json!({})).to_string())
        .await
        .unwrap();
    assert!(
        timeout(Duration::from_secs(3), plugin.child.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
}

#[tokio::test]
async fn managed_ingress_loopback_delivers_redacted_failure_after_authentication() {
    let mut config = managed_ingress_loopback_fixture_config();
    config.ingress.config = json!({"fixture_init_failure": true});
    let error = timeout(
        Duration::from_secs(3),
        start(&config, &CancellationToken::new(), None),
    )
    .await
    .unwrap()
    .err()
    .unwrap();
    assert_eq!(
        error.to_string(),
        "plugin initialization failed (code -32082); check its credential reference and bind configuration"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn managed_ingress_never_falls_back_after_loopback_bootstrap_timeout() {
    let mut config = Config::default();
    config.ingress.command = Some(PathBuf::from("/bin/sh"));
    config.ingress.args = ["-c", "read line; exec /bin/sleep 30"]
        .into_iter()
        .map(String::from)
        .collect();
    config.ingress.config = json!({});
    config.ingress.startup_timeout_ms = 250;
    config.ingress.transport = IngressTransport::Loopback;
    let cancel = CancellationToken::new();
    let starting = start(&config, &cancel, None);
    let error = timeout(Duration::from_secs(3), starting)
        .await
        .unwrap()
        .err()
        .unwrap();
    assert!(error.to_string().contains("startup deadline"));
}

#[cfg(unix)]
#[tokio::test]
async fn managed_ingress_deadline_bounds_stdio_initialization_response() {
    let mut config = Config::default();
    config.ingress.command = Some(PathBuf::from("/bin/sh"));
    config.ingress.args = ["-c", "IFS= read -r request || exit 1; exec /bin/sleep 30"]
        .into_iter()
        .map(String::from)
        .collect();
    config.ingress.config = json!({});
    config.ingress.startup_timeout_ms = 250;
    config.ingress.transport = IngressTransport::Stdio;
    let error = timeout(
        Duration::from_secs(3),
        start(&config, &CancellationToken::new(), None),
    )
    .await
    .unwrap()
    .err()
    .unwrap();
    assert_eq!(error.to_string(), "plugin startup deadline elapsed");
}

#[cfg(unix)]
#[tokio::test]
async fn managed_ingress_preserves_buffered_failure_and_rejects_ready_from_exited_child() {
    let id = json!("fixture-init");
    let failure = wire::failure(
        id.clone(),
        RpcError::new(-32082, "private fixture diagnostic")
            .with_data(json!({"detail": "private fixture data"})),
    );
    let ready = wire::success(
        id.clone(),
        json!({"plugin_type":"access", "endpoint":"http://127.0.0.1:1", "authentication":"fixture"}),
    );
    for (frame, status, expected) in [
        (
            failure,
            "1",
            "plugin initialization failed (code -32082); check its credential reference and bind configuration",
        ),
        (ready, "0", "plugin exited before ready"),
    ] {
        let (mut input, writer) = held_write_end_fixture();
        let mut child = Command::new("/bin/sh")
            .args(["-c", r#"printf '%s\n' "$1"; exit "$2""#, "fixture"])
            .arg(frame.to_string())
            .arg(status)
            .stdin(Stdio::null())
            .stdout(writer.try_clone().unwrap())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        // Leave the receipt unread until the child really has exited, rather
        // than depending on scheduling to arrange the startup race.
        let exit = timeout(Duration::from_secs(3), child.wait())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(exit.code(), Some(status.parse().unwrap()));
        let error = timeout(
            Duration::from_secs(3),
            finish_plugin_handshake(
                &mut input,
                &id,
                "fixture",
                &mut child,
                std::future::ready(Ok(())),
            ),
        )
        .await
        .unwrap()
        .unwrap_err();
        assert_eq!(error.to_string(), expected);
        drop(writer);
    }
}

#[cfg(unix)]
fn held_write_end_fixture() -> (Input, std::io::PipeWriter) {
    let (reader, writer) = std::io::pipe().unwrap();
    let reader = tokio::net::unix::pipe::Receiver::from_owned_fd(reader.into()).unwrap();
    let input = FramedRead::new(
        Box::new(reader) as Box<dyn AsyncRead + Send + Unpin>,
        LinesCodec::new_with_max_length(wire::MAX_FRAME_BYTES),
    );
    (input, writer)
}

#[cfg(unix)]
#[tokio::test]
async fn managed_ingress_reports_exit_while_stdio_is_held_open_without_a_reply() {
    use tokio::io::AsyncWriteExt;

    let id = json!("fixture-init");
    for stall_write in [false, true] {
        let (mut input, writer) = held_write_end_fixture();
        let mut child = Command::new("/bin/true")
            .stdin(Stdio::null())
            .stdout(writer.try_clone().unwrap())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let (mut request_writer, _request_reader) = tokio::io::duplex(1);
        let error = timeout(
            Duration::from_secs(2),
            finish_plugin_handshake(&mut input, &id, "fixture", &mut child, async {
                if stall_write {
                    request_writer.write_all(b"fixture initialize").await?;
                }
                Ok(())
            }),
        )
        .await
        .expect("an inherited write end must not hold startup until its deadline")
        .unwrap_err();
        assert!(error.to_string().starts_with("plugin exited before ready"));
        assert!(child.try_wait().unwrap().unwrap().success());
        drop(writer);
    }
}

#[test]
fn managed_ingress_ready_requires_named_fields_and_unique_keys() {
    let ready = r#"{"plugin_type":"access","endpoint":"http://127.0.0.1:1","authentication":"configured_token"}"#;
    let id = json!("test-init");
    let envelope = |body: &str| format!(r#"{{"jsonrpc":"2.0","id":"test-init","result":{body}}}"#);
    assert!(decode_initialization_response(&envelope(ready), &id).is_ok());
    for bad in [
        envelope(r#"["access","http://127.0.0.1:1","configured_token"]"#),
        envelope(
            r#"{"plugin_type":"access","endpoint":"first","endpoint":"second","authentication":"configured_token"}"#,
        ),
        format!(r#"{{"jsonrpc":"2.0","id":"duplicate","id":"test-init","result":{ready}}}"#),
        format!(r#"{{"jsonrpc":"2.0","id":"test-init","result":null,"result":{ready}}}"#),
        format!(r#"["2.0","test-init",{ready},null]"#),
    ] {
        assert!(decode_initialization_response(&bad, &id).is_err());
    }
}

#[test]
fn managed_ingress_initialization_reply_requires_exactly_one_outcome_key() {
    let ready =
        r#"{"plugin_type":"access","endpoint":"http://127.0.0.1:1","authentication":"fixture"}"#;
    let error = r#"{"code":-32082,"message":"fixture failure"}"#;
    let id = json!("test-init");
    for fields in [
        String::new(),
        format!(r#", "result":{ready}, "error":null"#),
        format!(r#", "error":null, "result":{ready}"#),
        format!(r#", "result":null, "error":{error}"#),
    ] {
        let frame = format!(r#"{{"jsonrpc":"2.0","id":"test-init"{fields}}}"#);
        assert_eq!(
            decode_initialization_response(&frame, &id)
                .unwrap_err()
                .to_string(),
            "plugin returned an unexpected initialization response",
            "{frame}"
        );
    }
    let duplicate = format!(r#"{{"jsonrpc":"2.0","id":"test-init","error":null,"error":{error}}}"#);
    assert_eq!(
        decode_initialization_response(&duplicate, &id)
            .unwrap_err()
            .to_string(),
        "invalid initialization response"
    );
}

#[cfg(target_os = "linux")]
fn workbench_control_fixture() -> (Child, Input, tokio::io::DuplexStream) {
    let child = Command::new("/bin/sleep")
        .arg("30")
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let (reader, writer) = tokio::io::duplex(1024);
    let input: Input = FramedRead::new(
        Box::new(reader),
        LinesCodec::new_with_max_length(wire::MAX_FRAME_BYTES),
    );
    (child, input, writer)
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn workbench_ingress_drains_control_frames_until_shutdown() {
    use tokio::io::AsyncWriteExt;

    let (mut child, mut input, mut writer) = workbench_control_fixture();
    for frame in [
        wire::notification("core.status", json!({})),
        wire::request("fixture-status", "core.status", json!({})),
        wire::success(json!("fixture-request"), Value::Null),
        wire::failure(Value::Null, RpcError::new(-32600, "fixture failure")),
    ] {
        writer
            .write_all(format!("{frame}\n").as_bytes())
            .await
            .unwrap();
    }
    let stop = CancellationToken::new();
    {
        let supervision = workspace_ingress_stopping(&mut child, &mut input, &stop);
        tokio::pin!(supervision);
        // The frames are buffered before the first poll. Any valid frame
        // mistaken for a disconnect would complete the supervision here.
        assert!(futures_util::poll!(&mut supervision).is_pending());
        stop.cancel();
        assert!(timeout(Duration::from_secs(2), supervision).await.unwrap());
    }
    assert!(child.try_wait().unwrap().is_none());
    child.kill().await.unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn workbench_ingress_stops_on_control_eof_or_invalid_frame() {
    use tokio::io::AsyncWriteExt;

    let frames: &[&[u8]] = &[
        b"\xff",
        b"{",
        br#"{"level":"info","message":"ordinary plugin log"}"#,
        br#"[{"jsonrpc":"2.0","method":"core.status"}]"#,
        br#"{"jsonrpc":"1.0","method":"core.status"}"#,
        br#"{"jsonrpc":"2.0","method":"core.status","params":null}"#,
        br#"{"jsonrpc":"2.0","method":"core.status","result":null}"#,
        br#"{"jsonrpc":"2.0","id":true,"result":null}"#,
        br#"{"jsonrpc":"2.0","result":null}"#,
        br#"{"jsonrpc":"2.0","id":1,"result":null,"error":null}"#,
        br#"{"jsonrpc":"2.0","id":1,"result":null,"params":{}}"#,
        br#"{"jsonrpc":"2.0","id":1,"error":[-32600,"fixture"]}"#,
        br#"{"jsonrpc":"2.0","id":1,"error":{"message":"fixture"}}"#,
    ];
    for frame in frames.iter().copied().map(Some).chain([None]) {
        let (mut child, mut input, mut writer) = workbench_control_fixture();
        if let Some(frame) = frame {
            writer.write_all(frame).await.unwrap();
            writer.write_all(b"\n").await.unwrap();
        } else {
            writer.shutdown().await.unwrap();
        }
        assert!(
            !timeout(
                Duration::from_secs(2),
                workspace_ingress_stopping(&mut child, &mut input, &CancellationToken::new()),
            )
            .await
            .unwrap_or_else(|_| panic!("ignored invalid control frame: {frame:?}"))
        );
        assert!(child.try_wait().unwrap().is_none());
        child.kill().await.unwrap();
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn workbench_ingress_observes_child_exit_even_with_control_channel_open() {
    let mut child = Command::new("/bin/true")
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let (reader, _writer) = tokio::io::duplex(1024);
    let mut input: Input = FramedRead::new(Box::new(reader), LinesCodec::new());
    assert!(
        !timeout(
            Duration::from_secs(2),
            workspace_ingress_stopping(&mut child, &mut input, &CancellationToken::new()),
        )
        .await
        .unwrap()
    );
    assert!(child.try_wait().unwrap().unwrap().success());
}

#[test]
fn configured_command_is_used_verbatim() {
    let mut config = Config::default();
    config.ingress.command = Some(PathBuf::from("/custom/webui.sh"));
    assert_eq!(
        executable(&config).unwrap(),
        PathBuf::from("/custom/webui.sh")
    );
}

#[test]
fn auto_ingress_token_is_stable_private_and_valid() {
    let temp = tempfile::tempdir().unwrap();
    let (first, path) = load_or_create_ingress_token(temp.path()).unwrap();
    let (second, second_path) = load_or_create_ingress_token(temp.path()).unwrap();
    assert_eq!(first, second);
    assert_eq!(path, second_path);
    assert!(valid_ingress_token(&first));
    assert!(first.len() >= 32);
    assert_eq!(std::fs::read_to_string(&path).unwrap().trim(), first);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
}

#[test]
fn weak_ingress_tokens_are_rejected() {
    for weak in [
        "".to_owned(),
        "a".to_owned(),
        "short-token".to_owned(),
        "x".repeat(31),
        "x".repeat(32) + " y",
        "\u{e9}".repeat(32),
        "x".repeat(4097),
    ] {
        assert!(!valid_ingress_token(&weak), "accepted weak token: {weak:?}");
    }
    assert!(valid_ingress_token(&"x".repeat(32)));
    // The generated default is 32 hex digits (128 bits).
    assert!(valid_ingress_token("0123456789abcdef0123456789abcdef"));
}

#[test]
fn invalid_or_weak_existing_ingress_token_is_replaced() {
    let temp = tempfile::tempdir().unwrap();
    for weak in ["bad token", "short-token"] {
        std::fs::write(temp.path().join(INGRESS_TOKEN_FILE), weak.as_bytes()).unwrap();
        let (token, path) = load_or_create_ingress_token(temp.path()).unwrap();
        assert!(valid_ingress_token(&token));
        assert_ne!(token, weak);
        assert_eq!(std::fs::read_to_string(&path).unwrap().trim(), token);
    }
}

#[test]
fn missing_webui_returns_the_expected_path_for_startup_failure() {
    let temp = tempfile::tempdir().unwrap();
    let expected = if cfg!(windows) {
        temp.path().join("webui.exe")
    } else {
        temp.path().join("webui")
    };
    assert_eq!(default_ingress(temp.path()), expected);
}

#[cfg(unix)]
fn executable_script(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::write(path, b"#!/bin/sh\nexit 0\n").unwrap();
    let mut permissions = std::fs::metadata(path).unwrap().permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(path, permissions).unwrap();
}

#[cfg(unix)]
#[test]
fn compiled_webui_is_preferred_without_source_tree_lookup() {
    let temp = tempfile::tempdir().unwrap();
    executable_script(&temp.path().join("webui"));
    assert_eq!(default_ingress(temp.path()), temp.path().join("webui"));
}

#[cfg(unix)]
#[test]
fn packaged_webui_requires_an_executable_file_without_alternate_fallback() {
    use std::os::unix::fs::PermissionsExt;
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let webui = root.join("plugins/webui/webui");
    let missing = root.join("webui");
    std::fs::create_dir_all(webui.parent().unwrap()).unwrap();
    assert_eq!(default_ingress(root), missing);
    executable_script(&webui);
    assert_eq!(default_ingress(root), webui);
    std::fs::set_permissions(&webui, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(default_ingress(root), missing);
}

#[cfg(unix)]
#[test]
fn ingress_symlink_retarget_does_not_change_a_prepared_launch() {
    use std::os::unix::{fs::PermissionsExt, fs::symlink};

    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let [packaged, sibling] = webui_install_paths(&root);
    std::fs::create_dir_all(packaged.parent().unwrap()).unwrap();
    executable_script(&packaged);
    executable_script(&sibling);
    let custom = root.join("custom/webui");
    std::fs::create_dir(custom.parent().unwrap()).unwrap();
    std::fs::write(&custom, b"#!/bin/sh\nprintf custom\n").unwrap();
    std::fs::set_permissions(&custom, std::fs::Permissions::from_mode(0o755)).unwrap();
    let configured = root.join("configured");
    symlink(&custom, &configured).unwrap();

    let (program, operator) = resolve_ingress_launch(&configured, "webui", Some(&root)).unwrap();
    let replacement = root.join("replacement");
    symlink(&sibling, &replacement).unwrap();
    std::fs::rename(&replacement, &configured).unwrap();

    assert!(!operator);
    assert_eq!(program, custom);
    let output = std::process::Command::new(program).output().unwrap();
    assert!(output.status.success());
    assert_eq!(output.stdout, b"custom");
    assert_eq!(
        resolve_ingress_launch(&configured, "webui", Some(&root)).unwrap(),
        (sibling.clone(), true),
    );
    assert!(
        resolve_ingress_launch(&sibling, "webui", Some(&root))
            .unwrap()
            .1
    );
    assert!(
        !resolve_ingress_launch(&sibling, "custom", Some(&root))
            .unwrap()
            .1
    );
}

#[cfg(unix)]
#[test]
fn installed_webui_symlink_does_not_trust_an_external_target() {
    use std::os::unix::fs::symlink;

    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let installed = root.join("install");
    std::fs::create_dir(&installed).unwrap();
    let custom = root.join("webui");
    executable_script(&custom);
    let [_, sibling] = webui_install_paths(&installed);
    symlink(&custom, &sibling).unwrap();

    assert_eq!(
        resolve_ingress_launch(&sibling, "webui", Some(&installed)).unwrap(),
        (custom, false),
    );
}

fn dispatch_params(request: Value) -> Value {
    json!({"client_ref": Uuid::new_v4(), "request": request})
}

fn restart_request(id: Value) -> Value {
    wire::request(id, "plugin.restart", json!({"confirm": true}))
}

fn accepted_result(id: Value) -> Result<Value, RpcError> {
    Ok(json!({"response": wire::success(id, json!({"accepted": true}))}))
}

#[test]
fn only_validated_accepted_restart_is_recognized() {
    let params = dispatch_params(restart_request(json!(7)));
    let accepted = accepted_result(json!(7));
    assert!(accepted_explicit_restart(
        "rpc.dispatch",
        &params,
        &accepted
    ));

    // Direct outer methods and other forwarded RPCs never restart.
    assert!(!accepted_explicit_restart(
        "plugin.restart",
        &json!({"confirm": true}),
        &accepted
    ));
    let other = dispatch_params(wire::request(8, "system.info", json!({})));
    assert!(!accepted_explicit_restart(
        "rpc.dispatch",
        &other,
        &accepted
    ));

    // accepted=false, a business error, and a transport error are rejections.
    let not_accepted = Ok(json!({
        "response": wire::success(json!(7), json!({"accepted": false}))
    }));
    assert!(!accepted_explicit_restart(
        "rpc.dispatch",
        &params,
        &not_accepted
    ));
    let business_error = Ok(json!({
        "response": json!({
            "jsonrpc": "2.0",
            "id": 7,
            "error": {"code": -32602, "message": "invalid"},
            "result": {"accepted": true},
        })
    }));
    assert!(!accepted_explicit_restart(
        "rpc.dispatch",
        &params,
        &business_error
    ));
    let transport_error: Result<Value, RpcError> =
        Err(RpcError::new(wire::NOT_READY, "core is not ready"));
    assert!(!accepted_explicit_restart(
        "rpc.dispatch",
        &params,
        &transport_error
    ));

    // The accepted result must belong to this request id and a real response.
    let other_id = Ok(json!({"response": wire::success(json!(9), json!({"accepted": true}))}));
    assert!(!accepted_explicit_restart(
        "rpc.dispatch",
        &params,
        &other_id
    ));
    let no_id = dispatch_params(json!({
        "jsonrpc": "2.0",
        "method": "plugin.restart",
        "params": {"confirm": true},
    }));
    assert!(!accepted_explicit_restart(
        "rpc.dispatch",
        &no_id,
        &Ok(json!({"response": Value::Null}))
    ));
    assert!(!accepted_explicit_restart(
        "rpc.dispatch",
        &params,
        &Ok(json!({}))
    ));
}

#[test]
fn accepted_restart_is_recognized_inside_a_batch_response() {
    let params = dispatch_params(json!([
        wire::request(1, "system.info", json!({})),
        wire::request(2, "plugin.restart", json!({"confirm": true})),
    ]));
    let accepted = Ok(json!({
        "response": [
            wire::success(json!(1), json!({"ready": true})),
            wire::success(json!(2), json!({"accepted": true})),
        ]
    }));
    assert!(accepted_explicit_restart(
        "rpc.dispatch",
        &params,
        &accepted
    ));

    let missing = Ok(json!({
        "response": [wire::success(json!(1), json!({"ready": true}))]
    }));
    assert!(!accepted_explicit_restart(
        "rpc.dispatch",
        &params,
        &missing
    ));
}

#[tokio::test]
async fn managed_writer_bounds_fallbacks_and_keeps_sending_frames() {
    let (sink, source) = tokio::io::duplex(4096);
    let output: Output = FramedWrite::new(
        Box::new(sink),
        LinesCodec::new_with_max_length(wire::MAX_FRAME_BYTES),
    );
    let mut input = FramedRead::new(
        source,
        LinesCodec::new_with_max_length(wire::MAX_FRAME_BYTES),
    );
    let large_text = || Value::String("x".repeat(wire::MAX_FRAME_BYTES));
    let next = wire::success(json!("next"), json!({"ok": true}));
    let frames = [
        wire::success(json!("summary"), large_text()),
        wire::success(large_text(), json!({})),
        wire::notification("core.event", json!({"detail": large_text()})),
        next.clone(),
    ];
    let (tx, rx) = mpsc::channel(frames.len());
    for frame in frames {
        tx.try_send(frame).unwrap();
    }
    drop(tx);

    let connection = CancellationToken::new();
    let read = async {
        let mut replies = Vec::<Value>::new();
        while let Some(line) = input.next().await {
            let line = line.expect("Host reply must fit the plugin decoder");
            replies.push(serde_json::from_str(&line).unwrap());
        }
        replies
    };
    let ((), replies) = timeout(Duration::from_secs(10), async {
        tokio::join!(write_plugin_frames(output, rx, connection.clone()), read)
    })
    .await
    .unwrap();

    assert_eq!(replies.len(), 3);
    for (reply, id) in replies.iter().zip([json!("summary"), Value::Null]) {
        assert_eq!(reply["jsonrpc"], "2.0");
        assert_eq!(reply.get("id"), Some(&id));
        assert_eq!(reply["error"]["code"], wire::RESPONSE_TOO_LARGE);
        assert!(reply.get("result").is_none());
    }
    assert_eq!(replies[2], next);
    assert!(!connection.is_cancelled());
}

async fn run_forward(
    id: Option<Value>,
    method: &str,
    params: Value,
    result: Result<Value, RpcError>,
) -> (Vec<Value>, bool, bool) {
    let (tx, mut rx) = mpsc::channel::<Value>(4);
    let disconnected = CancellationToken::new();
    let explicit = AsyncMutex::new(false);
    let shutdown = wire::request("core:restart:test", "plugin.shutdown", json!({}));
    let deadline = forward_dispatch_result(
        &tx,
        id,
        method,
        &params,
        result,
        shutdown,
        &explicit,
        Duration::from_millis(50),
        &disconnected,
    )
    .await;
    let mut queued = Vec::new();
    while let Ok(value) = rx.try_recv() {
        queued.push(value);
    }
    (queued, *explicit.lock().await, deadline.is_some())
}

#[tokio::test]
async fn accepted_restart_response_precedes_shutdown_in_the_writer_fifo() {
    let params = dispatch_params(restart_request(json!(7)));
    let (queued, explicit, deadline) = run_forward(
        Some(json!(7)),
        "rpc.dispatch",
        params,
        accepted_result(json!(7)),
    )
    .await;
    assert!(explicit);
    assert!(deadline);
    assert_eq!(queued.len(), 2);
    assert_eq!(queued[0]["id"], 7);
    assert_eq!(queued[0]["result"]["response"]["result"]["accepted"], true);
    assert_eq!(queued[1]["method"], "plugin.shutdown");
    assert_eq!(queued[1]["params"], json!({}));
}

#[tokio::test]
async fn shutdown_enqueue_failure_restores_the_prior_restart_intent() {
    for previously_committed in [false, true] {
        let (tx, rx) = mpsc::channel::<Value>(1);
        let capacity = tx.clone();
        let disconnected = CancellationToken::new();
        let task_disconnected = disconnected.clone();
        let explicit = Arc::new(AsyncMutex::new(previously_committed));
        let task_explicit = explicit.clone();
        let task = tokio::spawn(async move {
            forward_dispatch_result(
                &tx,
                Some(json!(7)),
                "rpc.dispatch",
                &dispatch_params(restart_request(json!(7))),
                accepted_result(json!(7)),
                wire::request("core:restart:test", "plugin.shutdown", json!({})),
                &task_explicit,
                Duration::from_millis(50),
                &task_disconnected,
            )
            .await
        });

        // The one-slot queue proves the accepted response was queued and leaves
        // no room for shutdown. Dropping the receiver fails that second send.
        while capacity.capacity() != 0 {
            tokio::task::yield_now().await;
        }
        drop(rx);
        assert!(task.await.unwrap().is_none());
        assert_eq!(*explicit.lock().await, previously_committed);
        assert!(disconnected.is_cancelled());
    }

    // With no earlier commitment, the failed send must not reset or bypass the
    // unexpected budget. A later failure must not undo an earlier commit either.
    let mut budget = RestartBudget::new(0);
    assert_eq!(plan_restart(false, &mut budget), RestartPlan::Stop);
}

#[tokio::test]
async fn rejected_or_failed_dispatch_never_queues_a_shutdown() {
    let params = dispatch_params(restart_request(json!(7)));

    // A forwarded business error.
    let (queued, explicit, deadline) = run_forward(
        Some(json!(7)),
        "rpc.dispatch",
        params.clone(),
        Ok(json!({
            "response": wire::failure(json!(7), RpcError::invalid_params("invalid"))
        })),
    )
    .await;
    assert!(!explicit);
    assert!(!deadline);
    assert_eq!(queued.len(), 1);
    assert!(queued[0]["result"]["response"]["error"].is_object());

    // A transport error from Core.
    let (queued, explicit, deadline) = run_forward(
        Some(json!(7)),
        "rpc.dispatch",
        params.clone(),
        Err(RpcError::new(wire::NOT_READY, "core is not ready")),
    )
    .await;
    assert!(!explicit);
    assert!(!deadline);
    assert_eq!(queued.len(), 1);
    assert!(queued[0]["error"].is_object());

    // A direct outer method must never be treated as a validated forward.
    let (queued, explicit, deadline) = run_forward(
        Some(json!(7)),
        "plugin.restart",
        json!({"confirm": true}),
        Ok(json!({"accepted": true})),
    )
    .await;
    assert!(!explicit);
    assert!(!deadline);
    assert_eq!(queued.len(), 1);

    // Another forwarded RPC is unaffected.
    let other = dispatch_params(wire::request(8, "system.info", json!({})));
    let (queued, explicit, deadline) = run_forward(
        Some(json!(8)),
        "rpc.dispatch",
        other,
        accepted_result(json!(8)),
    )
    .await;
    assert!(!explicit);
    assert!(!deadline);
    assert_eq!(queued.len(), 1);

    // A notification has no response to prove acceptance, so it cannot restart.
    let (queued, explicit, deadline) =
        run_forward(None, "rpc.dispatch", params, accepted_result(json!(7))).await;
    assert!(!explicit);
    assert!(!deadline);
    assert!(queued.is_empty());
}

#[test]
fn explicit_restart_bypasses_an_exhausted_zero_restart_budget() {
    let mut budget = RestartBudget::new(0);
    assert_eq!(plan_restart(false, &mut budget), RestartPlan::Stop);
    assert_eq!(plan_restart(true, &mut budget), RestartPlan::Explicit);
    assert_eq!(budget.attempts(), 0);
    // Once the explicit attempt is over, unexpected exits are bounded again.
    assert_eq!(plan_restart(false, &mut budget), RestartPlan::Stop);
}

#[test]
fn unexpected_exit_budget_counts_and_resets_after_a_running_instance() {
    let mut budget = RestartBudget::new(2);
    assert_eq!(
        plan_restart(false, &mut budget),
        RestartPlan::Retry(Duration::from_millis(200))
    );
    assert_eq!(budget.attempts(), 1);
    assert_eq!(
        plan_restart(false, &mut budget),
        RestartPlan::Retry(Duration::from_millis(400))
    );
    assert_eq!(budget.attempts(), 2);
    assert_eq!(plan_restart(false, &mut budget), RestartPlan::Stop);
    budget.reset();
    assert_eq!(
        plan_restart(false, &mut budget),
        RestartPlan::Retry(Duration::from_millis(200))
    );
}
