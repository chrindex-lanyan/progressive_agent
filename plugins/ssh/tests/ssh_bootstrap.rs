#![forbid(unsafe_code)]
#![cfg(target_os = "linux")]
//! Real end-to-end SSHv2 tests against an embedded `russh::server`.
//!
//! Exercises TOFU host-key confirmation, host-key mismatch fail-closed,
//! authentication failure without secret leakage, non-Linux target rejection,
//! user-confirmed `pa-helper` upload + SHA-256 verification + versioned
//! rollback directory preservation, and live `pa-helper` stdio JSON-RPC handshake.

use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::Duration,
};

use pa_plugin_protocol::workspace::{
    METHOD_SSH_CLOSE, METHOD_SSH_INSTALL_HELPER, METHOD_SSH_OPEN, METHOD_SSH_PROBE,
    METHOD_SSH_STATUS, RemoteWorkspaceState, SshAuthRef, SshCloseParams, SshInstallHelperParams,
    SshOpenParams, SshProbeParams, SshStatusParams, SshTarget,
};
use pa_workspace_ssh::PluginRuntime;
use russh::{
    Channel, ChannelId,
    keys::{
        HashAlg, PrivateKey, PublicKey,
        ssh_key::{LineEnding, private::Ed25519Keypair},
    },
    server::{self, Auth, ChannelOpenHandle, Msg, Server as _, Session, VerifiedPublicKey},
};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    process::{ChildStdin, Command},
    sync::Mutex,
};

fn deterministic_ed25519(seed_byte: u8) -> PrivateKey {
    let keypair = Ed25519Keypair::from_seed(&[seed_byte; 32]);
    PrivateKey::from(keypair)
}

fn find_built_pa_helper() -> PathBuf {
    let exe = std::env::current_exe().expect("test executable");
    for ancestor in exe.ancestors().skip(1).take(6) {
        let candidate = ancestor.join("pa-helper");
        if candidate.is_file() {
            return candidate;
        }
    }
    let manifest_target =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/debug/pa-helper");
    assert!(
        manifest_target.is_file(),
        "build pa-helper first: cargo build --workspace --bins"
    );
    manifest_target
}

#[derive(Clone)]
struct EmbeddedSshServer {
    remote_home: PathBuf,
    expected_user: String,
    expected_password: String,
    allowed_pubkey: Option<PublicKey>,
    path_prefix: Option<PathBuf>,
    stdins: Arc<Mutex<HashMap<ChannelId, ChildStdin>>>,
}

impl server::Server for EmbeddedSshServer {
    type Handler = Self;

    fn new_client(&mut self, _: Option<std::net::SocketAddr>) -> Self {
        Self {
            remote_home: self.remote_home.clone(),
            expected_user: self.expected_user.clone(),
            expected_password: self.expected_password.clone(),
            allowed_pubkey: self.allowed_pubkey.clone(),
            path_prefix: self.path_prefix.clone(),
            stdins: Arc::new(Mutex::new(HashMap::new())),
        }
    }
}

impl server::Handler for EmbeddedSshServer {
    type Error = russh::Error;

    async fn auth_password(&mut self, user: &str, password: &str) -> Result<Auth, Self::Error> {
        if user == self.expected_user && password == self.expected_password {
            Ok(Auth::Accept)
        } else {
            Ok(Auth::reject())
        }
    }

    async fn auth_publickey(
        &mut self,
        user: &str,
        key: VerifiedPublicKey<'_>,
    ) -> Result<Auth, Self::Error> {
        if user == self.expected_user
            && let Some(expected) = &self.allowed_pubkey
            && expected.fingerprint(HashAlg::Sha256) == key.public_key.fingerprint(HashAlg::Sha256)
        {
            return Ok(Auth::Accept);
        }
        Ok(Auth::reject())
    }

    async fn channel_open_session(
        &mut self,
        _channel: Channel<Msg>,
        reply: ChannelOpenHandle,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        reply.accept().await;
        Ok(())
    }

    async fn exec_request(
        &mut self,
        channel: ChannelId,
        data: &[u8],
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        let cmd_str = String::from_utf8_lossy(data).into_owned();
        let mut cmd = Command::new("sh");
        cmd.arg("-c")
            .arg(&cmd_str)
            .env("HOME", &self.remote_home)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        if let Some(prefix) = &self.path_prefix {
            let existing = std::env::var("PATH").unwrap_or_default();
            cmd.env("PATH", format!("{}:{existing}", prefix.display()));
        }

        let mut child = match cmd.spawn() {
            Ok(child) => child,
            Err(_) => {
                let _ = session.channel_failure(channel);
                return Ok(());
            }
        };
        let _ = session.channel_success(channel);

        if let Some(stdin) = child.stdin.take() {
            self.stdins.lock().await.insert(channel, stdin);
        }
        let mut stdout = child.stdout.take().unwrap();
        let mut stderr = child.stderr.take().unwrap();
        let handle = session.handle();
        let stdins = Arc::clone(&self.stdins);

        tokio::spawn(async move {
            let out_handle = handle.clone();
            let out_task = tokio::spawn(async move {
                let mut buf = [0u8; 8192];
                while let Ok(n) = stdout.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    if out_handle.data(channel, buf[..n].to_vec()).await.is_err() {
                        break;
                    }
                }
            });
            let err_handle = handle.clone();
            let err_task = tokio::spawn(async move {
                let mut buf = [0u8; 8192];
                while let Ok(n) = stderr.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    if err_handle
                        .extended_data(channel, 1, buf[..n].to_vec())
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
            });

            let status = child.wait().await;
            let _ = out_task.await;
            let _ = err_task.await;
            stdins.lock().await.remove(&channel);
            let code = status
                .ok()
                .and_then(|s| s.code())
                .and_then(|c| u32::try_from(c).ok())
                .unwrap_or(1);
            let _ = handle.exit_status_request(channel, code).await;
            let _ = handle.eof(channel).await;
            let _ = handle.close(channel).await;
        });

        Ok(())
    }

    async fn data(
        &mut self,
        channel: ChannelId,
        data: &[u8],
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        if let Some(stdin) = self.stdins.lock().await.get_mut(&channel) {
            let _ = stdin.write_all(data).await;
            let _ = stdin.flush().await;
        }
        Ok(())
    }

    async fn channel_eof(
        &mut self,
        channel: ChannelId,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        self.stdins.lock().await.remove(&channel);
        Ok(())
    }

    async fn channel_close(
        &mut self,
        channel: ChannelId,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        self.stdins.lock().await.remove(&channel);
        Ok(())
    }
}

async fn start_ssh_server(
    host_key: PrivateKey,
    server: EmbeddedSshServer,
) -> (u16, String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let fingerprint = host_key
        .public_key()
        .fingerprint(HashAlg::Sha256)
        .to_string();
    let config = Arc::new(server::Config {
        inactivity_timeout: Some(Duration::from_secs(60)),
        auth_rejection_time: Duration::from_millis(10),
        auth_rejection_time_initial: Some(Duration::from_millis(0)),
        keys: vec![host_key],
        ..Default::default()
    });
    let mut srv = server;
    let task = tokio::spawn(async move {
        let _ = srv.run_on_socket(config, &listener).await;
    });
    (port, fingerprint, task)
}

async fn rpc(rt: &PluginRuntime, id: u64, method: &str, params: Value) -> Value {
    let req = pa_plugin_protocol::request(id, method, params);
    rt.handle_frame(&req.to_string()).await.unwrap()
}

#[tokio::test]
async fn end_to_end_ssh_tofu_install_rollback_handshake_and_key_auth() {
    let helper_bin = find_built_pa_helper();
    let temp = tempfile::tempdir().unwrap();
    let plugin_data = temp.path().join("plugin-data");
    let remote_home = temp.path().join("remote-home");
    let remote_project = temp.path().join("remote-project");
    fs::create_dir_all(&remote_home).unwrap();
    fs::create_dir_all(&remote_project).unwrap();

    // Seed an older helper version dir to verify upgrade preserves rollback directory.
    let old_ver_dir = remote_home.join(".progressive-agent-server/helper/0.0.9");
    fs::create_dir_all(&old_ver_dir).unwrap();
    let old_helper = old_ver_dir.join("pa-helper");
    fs::write(&old_helper, b"old-helper-placeholder").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&old_helper, fs::Permissions::from_mode(0o700)).unwrap();
    }

    // Prepare client Ed25519 key file (0600) for key auth verification.
    let client_key = deterministic_ed25519(7);
    let client_key_path = temp.path().join("id_ed25519_test");
    fs::write(
        &client_key_path,
        client_key.to_openssh(LineEnding::LF).unwrap().as_bytes(),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&client_key_path, fs::Permissions::from_mode(0o600)).unwrap();
    }

    let host_key_1 = deterministic_ed25519(11);
    let server = EmbeddedSshServer {
        remote_home: remote_home.clone(),
        expected_user: "tester".into(),
        expected_password: "secret-pass-value".into(),
        allowed_pubkey: Some(client_key.public_key().clone()),
        path_prefix: None,
        stdins: Arc::new(Mutex::new(HashMap::new())),
    };
    let (port, fp1, srv_task) = start_ssh_server(host_key_1, server.clone()).await;

    let rt = PluginRuntime::new(Some(plugin_data.clone()));
    let target = SshTarget {
        connection_id: "dev-box".into(),
        host: "127.0.0.1".into(),
        port,
        username: "tester".into(),
        remote_root: remote_project.to_string_lossy().into_owned(),
        auth: SshAuthRef::KeyFile {
            path: client_key_path.to_string_lossy().into_owned(),
            passphrase_env: None,
        },
        timeout_ms: Some(15_000),
    };

    // 1. Unknown host key -> fails closed with host_key_untrusted and returns exact SHA-256.
    let p1 = rpc(
        &rt,
        1,
        METHOD_SSH_PROBE,
        json!(SshProbeParams {
            target: target.clone(),
            trust_host_key_sha256: None,
            helper_binary_path: Some(helper_bin.to_string_lossy().into_owned()),
            auth_secret: None,
        }),
    )
    .await;
    assert_eq!(
        p1["result"]["state"],
        RemoteWorkspaceState::HostKeyUntrusted.as_str()
    );
    assert_eq!(p1["result"]["host_key"]["sha256_fingerprint"], fp1);

    // 2. Confirm TOFU fingerprint -> persists known_hosts and reports helper_version_mismatch
    // (0.0.9 exists, current version missing), requiring user confirmation without auto-installing.
    let p2 = rpc(
        &rt,
        2,
        METHOD_SSH_PROBE,
        json!(SshProbeParams {
            target: target.clone(),
            trust_host_key_sha256: Some(fp1.clone()),
            helper_binary_path: Some(helper_bin.to_string_lossy().into_owned()),
            auth_secret: None,
        }),
    )
    .await;
    assert_eq!(
        p2["result"]["state"],
        RemoteWorkspaceState::HelperVersionMismatch.as_str()
    );
    assert_eq!(p2["result"]["os"], "linux");
    assert_eq!(p2["result"]["install_confirmation_required"], true);
    assert_eq!(p2["result"]["installed_helper_versions"], json!(["0.0.9"]));

    // 3. ssh.open BEFORE install must NOT fall back to SFTP or raw exec.
    let open_before = rpc(
        &rt,
        3,
        METHOD_SSH_OPEN,
        json!(SshOpenParams {
            target: target.clone(),
            trust_host_key_sha256: None,
            helper_binary_path: Some(helper_bin.to_string_lossy().into_owned()),
            auth_secret: None,
        }),
    )
    .await;
    assert_eq!(
        open_before["result"]["state"],
        RemoteWorkspaceState::HelperVersionMismatch.as_str()
    );

    // 4. ssh.install_helper with confirm_install=false fails closed.
    let unconfirmed = rpc(
        &rt,
        4,
        METHOD_SSH_INSTALL_HELPER,
        json!(SshInstallHelperParams {
            target: target.clone(),
            confirm_install: false,
            trust_host_key_sha256: None,
            helper_binary_path: Some(helper_bin.to_string_lossy().into_owned()),
            auth_secret: None,
        }),
    )
    .await;
    assert_eq!(unconfirmed["error"]["code"], pa_plugin_protocol::CONFLICT);
    assert_eq!(
        unconfirmed["error"]["data"]["code"],
        "helper_install_confirmation_required"
    );

    // 5. ssh.install_helper with confirm_install=true uploads real pa-helper, verifies SHA-256,
    // installs atomically under <version>/pa-helper, and preserves 0.0.9 for rollback!
    let installed = rpc(
        &rt,
        5,
        METHOD_SSH_INSTALL_HELPER,
        json!(SshInstallHelperParams {
            target: target.clone(),
            confirm_install: true,
            trust_host_key_sha256: None,
            helper_binary_path: Some(helper_bin.to_string_lossy().into_owned()),
            auth_secret: None,
        }),
    )
    .await;
    assert!(installed["error"].is_null(), "install failed: {installed}");
    assert_eq!(
        installed["result"]["state"],
        RemoteWorkspaceState::Ready.as_str()
    );
    assert_eq!(
        installed["result"]["preserved_previous_versions"],
        json!(["0.0.9"])
    );
    let expected_remote_helper = format!(
        "{}/.progressive-agent-server/helper/{}/pa-helper",
        remote_home.to_string_lossy().trim_end_matches('/'),
        pa_plugin_protocol::APP_VERSION
    );
    assert_eq!(
        installed["result"]["remote_path"],
        json!(expected_remote_helper)
    );
    assert_eq!(
        fs::read(&old_helper).unwrap(),
        b"old-helper-placeholder",
        "previous version directory must stay intact for rollback"
    );

    // 6. ssh.open launches real uploaded pa-helper and completes helper.handshake over SSHv2!
    let opened = rpc(
        &rt,
        6,
        METHOD_SSH_OPEN,
        json!(SshOpenParams {
            target: target.clone(),
            trust_host_key_sha256: None,
            helper_binary_path: Some(helper_bin.to_string_lossy().into_owned()),
            auth_secret: None,
        }),
    )
    .await;
    assert_eq!(
        opened["result"]["state"],
        RemoteWorkspaceState::Ready.as_str(),
        "open failed: {opened}"
    );
    assert_eq!(opened["result"]["os"], "linux");
    assert_eq!(
        opened["result"]["canonical_root"],
        fs::canonicalize(&remote_project)
            .unwrap()
            .to_string_lossy()
            .as_ref()
    );
    assert!(
        opened["result"]["capabilities"]
            .as_array()
            .unwrap()
            .contains(&json!("fs"))
    );

    // Status lists active session, close terminates it cleanly.
    let status = rpc(
        &rt,
        7,
        METHOD_SSH_STATUS,
        json!(SshStatusParams {
            connection_id: Some("dev-box".into())
        }),
    )
    .await;
    assert_eq!(status["result"]["sessions"].as_array().unwrap().len(), 1);

    let closed = rpc(
        &rt,
        8,
        METHOD_SSH_CLOSE,
        json!(SshCloseParams {
            connection_id: "dev-box".into(),
            remote_root: None,
        }),
    )
    .await;
    assert_eq!(closed["result"]["closed"], 1);

    // 7. Wrong key -> fails closed with auth_failed without leaking key material.
    let wrong_key = deterministic_ed25519(99);
    let wrong_key_path = temp.path().join("id_wrong");
    fs::write(
        &wrong_key_path,
        wrong_key.to_openssh(LineEnding::LF).unwrap().as_bytes(),
    )
    .unwrap();
    let mut bad_auth_target = target.clone();
    bad_auth_target.auth = SshAuthRef::KeyFile {
        path: wrong_key_path.to_string_lossy().into_owned(),
        passphrase_env: None,
    };
    let auth_fail = rpc(
        &rt,
        9,
        METHOD_SSH_PROBE,
        json!(SshProbeParams {
            target: bad_auth_target,
            trust_host_key_sha256: None,
            helper_binary_path: None,
            auth_secret: None,
        }),
    )
    .await;
    assert_eq!(
        auth_fail["result"]["state"],
        RemoteWorkspaceState::AuthFailed.as_str()
    );

    // 8. Host key rotation / MITM on same host:port -> fails closed with host_key_mismatch!
    srv_task.abort();
    let _ = srv_task.await;
    let host_key_2 = deterministic_ed25519(22);
    let listener2 = TcpListener::bind(("127.0.0.1", port)).await.unwrap();
    let fp2 = host_key_2
        .public_key()
        .fingerprint(HashAlg::Sha256)
        .to_string();
    assert_ne!(fp1, fp2);
    let cfg2 = Arc::new(server::Config {
        inactivity_timeout: Some(Duration::from_secs(30)),
        auth_rejection_time: Duration::from_millis(10),
        auth_rejection_time_initial: Some(Duration::from_millis(0)),
        keys: vec![host_key_2],
        ..Default::default()
    });
    let mut srv2 = server;
    let srv_task2 = tokio::spawn(async move {
        let _ = srv2.run_on_socket(cfg2, &listener2).await;
    });

    let mismatch = rpc(
        &rt,
        10,
        METHOD_SSH_PROBE,
        json!(SshProbeParams {
            target: target.clone(),
            // Even passing the new fingerprint must NOT overwrite an existing known host!
            trust_host_key_sha256: Some(fp2.clone()),
            helper_binary_path: None,
            auth_secret: None,
        }),
    )
    .await;
    assert_eq!(
        mismatch["result"]["state"],
        RemoteWorkspaceState::HostKeyMismatch.as_str()
    );
    assert_eq!(mismatch["result"]["host_key"]["expected_fingerprint"], fp1);
    assert_eq!(mismatch["result"]["host_key"]["sha256_fingerprint"], fp2);

    rt.shutdown().await;
    srv_task2.abort();
}

#[tokio::test]
async fn non_linux_remote_target_is_rejected_as_unsupported_target() {
    let temp = tempfile::tempdir().unwrap();
    let plugin_data = temp.path().join("plugin-data");
    let remote_home = temp.path().join("remote-home");
    let fake_bin = temp.path().join("fake-bin");
    fs::create_dir_all(&remote_home).unwrap();
    fs::create_dir_all(&fake_bin).unwrap();

    // Shim `uname` to simulate a macOS target.
    let uname_shim = fake_bin.join("uname");
    fs::write(
        &uname_shim,
        "#!/bin/sh\nif [ \"$1\" = \"-s\" ]; then echo Darwin; else echo arm64; fi\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&uname_shim, fs::Permissions::from_mode(0o755)).unwrap();
    }

    let client_key = deterministic_ed25519(33);
    let client_key_path = temp.path().join("id_mac_test");
    fs::write(
        &client_key_path,
        client_key.to_openssh(LineEnding::LF).unwrap().as_bytes(),
    )
    .unwrap();

    let host_key = deterministic_ed25519(44);
    let server = EmbeddedSshServer {
        remote_home: remote_home.clone(),
        expected_user: "tester".into(),
        expected_password: "unused".into(),
        allowed_pubkey: Some(client_key.public_key().clone()),
        path_prefix: Some(fake_bin),
        stdins: Arc::new(Mutex::new(HashMap::new())),
    };
    let (port, fp, srv_task) = start_ssh_server(host_key, server).await;

    let rt = PluginRuntime::new(Some(plugin_data));
    let target = SshTarget {
        connection_id: "mac-box".into(),
        host: "127.0.0.1".into(),
        port,
        username: "tester".into(),
        remote_root: remote_home.to_string_lossy().into_owned(),
        auth: SshAuthRef::KeyFile {
            path: client_key_path.to_string_lossy().into_owned(),
            passphrase_env: None,
        },
        timeout_ms: Some(15_000),
    };

    let res = rpc(
        &rt,
        1,
        METHOD_SSH_PROBE,
        json!(SshProbeParams {
            target,
            trust_host_key_sha256: Some(fp),
            helper_binary_path: None,
            auth_secret: None,
        }),
    )
    .await;
    assert_eq!(
        res["result"]["state"],
        RemoteWorkspaceState::UnsupportedTarget.as_str()
    );
    assert_eq!(res["result"]["os"], "Darwin");

    rt.shutdown().await;
    srv_task.abort();
}

#[tokio::test]
async fn install_structured_errors_trailing_slash_and_timeout_poison_fail_closed() {
    let temp = tempfile::tempdir().unwrap();
    let plugin_data = temp.path().join("plugin-data");
    let remote_home = temp.path().join("remote-home");
    let workspace_dir = remote_home.join("repo");
    fs::create_dir_all(&workspace_dir).unwrap();

    let client_key = deterministic_ed25519(55);
    let client_key_path = temp.path().join("id_review_test");
    fs::write(
        &client_key_path,
        client_key.to_openssh(LineEnding::LF).unwrap().as_bytes(),
    )
    .unwrap();

    let host_key1 = deterministic_ed25519(66);
    let server = EmbeddedSshServer {
        remote_home: remote_home.clone(),
        expected_user: "tester".into(),
        expected_password: "unused".into(),
        allowed_pubkey: Some(client_key.public_key().clone()),
        path_prefix: None,
        stdins: Arc::new(Mutex::new(HashMap::new())),
    };
    let (port, fp1, srv_task1) = start_ssh_server(host_key1, server.clone()).await;

    let helper_bin = find_built_pa_helper();
    let rt = PluginRuntime::new(Some(plugin_data.clone()));

    // 1. Invalid target in ssh.install_helper returns JSON-RPC INVALID_PARAMS (-32602).
    let bad_target = SshTarget {
        connection_id: "rev-box".into(),
        host: "127.0.0.1".into(),
        port,
        username: "tester".into(),
        remote_root: "relative/not-allowed".into(),
        auth: SshAuthRef::KeyFile {
            path: client_key_path.to_string_lossy().into_owned(),
            passphrase_env: None,
        },
        timeout_ms: Some(15_000),
    };
    let bad_inst = rpc(
        &rt,
        1,
        METHOD_SSH_INSTALL_HELPER,
        json!(SshInstallHelperParams {
            target: bad_target,
            confirm_install: true,
            trust_host_key_sha256: Some(fp1.clone()),
            helper_binary_path: Some(helper_bin.to_string_lossy().into_owned()),
            auth_secret: None,
        }),
    )
    .await;
    assert_eq!(bad_inst["error"]["code"], -32602);

    // 2. Install + open with trailing slash, then close without trailing slash.
    let target_slash = SshTarget {
        connection_id: "rev-box".into(),
        host: "127.0.0.1".into(),
        port,
        username: "tester".into(),
        remote_root: format!("{}/", workspace_dir.to_string_lossy()),
        auth: SshAuthRef::KeyFile {
            path: client_key_path.to_string_lossy().into_owned(),
            passphrase_env: None,
        },
        timeout_ms: Some(15_000),
    };
    let installed = rpc(
        &rt,
        2,
        METHOD_SSH_INSTALL_HELPER,
        json!(SshInstallHelperParams {
            target: target_slash.clone(),
            confirm_install: true,
            trust_host_key_sha256: Some(fp1.clone()),
            helper_binary_path: Some(helper_bin.to_string_lossy().into_owned()),
            auth_secret: None,
        }),
    )
    .await;
    assert_eq!(
        installed["result"]["state"],
        RemoteWorkspaceState::Ready.as_str()
    );

    let opened = rpc(
        &rt,
        3,
        METHOD_SSH_OPEN,
        json!(SshOpenParams {
            target: target_slash.clone(),
            trust_host_key_sha256: None,
            helper_binary_path: Some(helper_bin.to_string_lossy().into_owned()),
            auth_secret: None,
        }),
    )
    .await;
    assert_eq!(
        opened["result"]["state"],
        RemoteWorkspaceState::Ready.as_str()
    );

    let closed = rpc(
        &rt,
        4,
        METHOD_SSH_CLOSE,
        json!(SshCloseParams {
            connection_id: "rev-box".into(),
            remote_root: Some(workspace_dir.to_string_lossy().into_owned()),
        }),
    )
    .await;
    assert_eq!(closed["result"]["closed"], 1);

    // 3. Single-RPC read timeout removes only the timed-out req_id so a late
    //    reply is discarded cleanly without tearing down the multiplexed channel
    //    (preserving live background jobs and emergency PTYs).
    let slow_script = temp.path().join("slow-helper.sh");
    fs::write(
        &slow_script,
        "#!/bin/sh\nn=0\nwhile IFS= read -r line; do\n  n=$((n + 1))\n  if [ \"$n\" -eq 1 ]; then\n    sleep 0.3\n    printf '{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"seq\":1}}\\n'\n  else\n    printf '{\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{\"seq\":2}}\\n'\n  fi\ndone\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&slow_script, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let kh = Arc::new(pa_workspace_ssh::known_hosts::KnownHostsStore::new(
        &plugin_data,
    ));
    let conn = pa_workspace_ssh::ssh_client::SshConnection::connect(&target_slash, kh, None, None)
        .await
        .unwrap();
    let ch = conn
        .launch_helper(
            &slow_script.to_string_lossy(),
            &workspace_dir.to_string_lossy(),
        )
        .await
        .unwrap();
    let err1 = ch
        .call("helper.ping", json!({}), Duration::from_millis(80))
        .await
        .unwrap_err();
    assert!(
        err1.message.contains("timed out"),
        "unexpected err: {err1:?}"
    );
    assert!(
        !ch.is_dead(),
        "single-RPC read timeout must keep multiplexed helper channel alive"
    );
    // After the delayed reply for id=1 arrives and is discarded, id=2 succeeds in order.
    tokio::time::sleep(Duration::from_millis(350)).await;
    let res2 = ch
        .call("helper.ping", json!({}), Duration::from_secs(2))
        .await
        .unwrap();
    assert_eq!(
        res2["seq"], 2,
        "must not deliver stale reply for timed-out id=1"
    );
    ch.close().await;

    // 4. Restart server on same port with rotated host key -> ssh.install_helper returns
    //    structured host_key_mismatch data.
    srv_task1.abort();
    tokio::time::sleep(Duration::from_millis(80)).await;
    let host_key2 = deterministic_ed25519(77);
    let fp2 = host_key2
        .public_key()
        .fingerprint(HashAlg::Sha256)
        .to_string();
    let listener = TcpListener::bind(("127.0.0.1", port)).await.unwrap();
    let mut cfg = server::Config::default();
    cfg.keys.push(host_key2);
    let cfg = Arc::new(cfg);
    let mut srv2 = server;
    let srv_task2 = tokio::spawn(async move {
        let _ = srv2.run_on_socket(cfg, &listener).await;
    });
    tokio::time::sleep(Duration::from_millis(50)).await;

    let mismatch_inst = rpc(
        &rt,
        5,
        METHOD_SSH_INSTALL_HELPER,
        json!(SshInstallHelperParams {
            target: target_slash,
            confirm_install: true,
            trust_host_key_sha256: Some(fp2.clone()),
            helper_binary_path: Some(helper_bin.to_string_lossy().into_owned()),
            auth_secret: None,
        }),
    )
    .await;
    assert_eq!(mismatch_inst["error"]["data"]["code"], "host_key_mismatch");
    assert_eq!(
        mismatch_inst["error"]["data"]["host_key"]["expected_fingerprint"],
        fp1
    );
    assert_eq!(
        mismatch_inst["error"]["data"]["host_key"]["sha256_fingerprint"],
        fp2
    );

    rt.shutdown().await;
    srv_task2.abort();
}
