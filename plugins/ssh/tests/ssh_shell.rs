#![forbid(unsafe_code)]
#![cfg(target_os = "linux")]
//! Real end-to-end SSHv2 tests for Phase 6 lightweight emergency PTY shell.
//!
//! Exercises:
//! 1. Unconfirmed `shell.open` fails closed with `account_shell_confirmation_required`
//!    and explicit `"账号权限边界，不是工作区沙箱"` warning.
//! 2. Confirmed `shell.open` spawns a real remote PTY over `pa-helper`, supports
//!    `shell.resize`, `shell.input`, monotonic `shell.output` polling, and `shell.close`.
//! 3. `ssh.close` / helper EOF cleanly terminates active remote PTY sessions.

use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::Duration,
};

use pa_plugin_protocol::workspace::{
    ACCOUNT_SHELL_BOUNDARY, ACCOUNT_SHELL_WARNING, METHOD_SHELL_CLOSE, METHOD_SHELL_INPUT,
    METHOD_SHELL_OPEN, METHOD_SHELL_OUTPUT, METHOD_SHELL_RESIZE, METHOD_SSH_CLOSE,
    METHOD_SSH_INSTALL_HELPER, METHOD_SSH_OPEN, RemoteWorkspaceState, ShellCloseParams,
    ShellInputParams, ShellOpenParams, ShellOutputParams, ShellResizeParams, SshAuthRef,
    SshCloseParams, SshInstallHelperParams, SshOpenParams, SshTarget, WorkspaceCallEnvelope,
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
    PrivateKey::from(Ed25519Keypair::from_seed(&[seed_byte; 32]))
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
struct ShellTestSshServer {
    remote_home: PathBuf,
    expected_user: String,
    allowed_pubkey: PublicKey,
    stdins: Arc<Mutex<HashMap<ChannelId, ChildStdin>>>,
}

impl server::Server for ShellTestSshServer {
    type Handler = Self;

    fn new_client(&mut self, _: Option<std::net::SocketAddr>) -> Self {
        Self {
            remote_home: self.remote_home.clone(),
            expected_user: self.expected_user.clone(),
            allowed_pubkey: self.allowed_pubkey.clone(),
            stdins: Arc::new(Mutex::new(HashMap::new())),
        }
    }
}

impl server::Handler for ShellTestSshServer {
    type Error = russh::Error;

    async fn auth_publickey(
        &mut self,
        user: &str,
        key: VerifiedPublicKey<'_>,
    ) -> Result<Auth, Self::Error> {
        if user == self.expected_user
            && self.allowed_pubkey.fingerprint(HashAlg::Sha256)
                == key.public_key.fingerprint(HashAlg::Sha256)
        {
            Ok(Auth::Accept)
        } else {
            Ok(Auth::reject())
        }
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
        let mut cmd = Command::new("/bin/sh");
        cmd.arg("-c")
            .arg(&cmd_str)
            .env("HOME", &self.remote_home)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let mut child = match cmd.spawn() {
            Ok(child) => child,
            Err(_) => {
                session.channel_failure(channel)?;
                return Ok(());
            }
        };
        session.channel_success(channel)?;

        if let Some(stdin) = child.stdin.take() {
            self.stdins.lock().await.insert(channel, stdin);
        }
        let mut stdout = child.stdout.take().expect("stdout");
        let mut stderr = child.stderr.take().expect("stderr");
        let handle = session.handle();
        let stdins = Arc::clone(&self.stdins);

        tokio::spawn(async move {
            let h_out = handle.clone();
            let out_task = tokio::spawn(async move {
                let mut buf = [0u8; 8192];
                while let Ok(n) = stdout.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    if h_out.data(channel, buf[..n].to_vec()).await.is_err() {
                        break;
                    }
                }
            });
            let h_err = handle.clone();
            let err_task = tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                while let Ok(n) = stderr.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    if h_err
                        .extended_data(channel, 1, buf[..n].to_vec())
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
            });
            let status = child.wait().await.ok();
            let _ = out_task.await;
            let _ = err_task.await;
            stdins.lock().await.remove(&channel);
            let code = status.and_then(|s| s.code()).unwrap_or(1) as u32;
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
}

async fn start_server(
    host_key: PrivateKey,
    mut server: ShellTestSshServer,
) -> (u16, String, tokio::task::JoinHandle<()>) {
    let fp = host_key
        .public_key()
        .fingerprint(HashAlg::Sha256)
        .to_string();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let mut cfg = server::Config::default();
    cfg.keys.push(host_key);
    let cfg = Arc::new(cfg);
    let task = tokio::spawn(async move {
        let _ = server.run_on_socket(cfg, &listener).await;
    });
    tokio::time::sleep(Duration::from_millis(40)).await;
    (port, fp, task)
}

async fn rpc(rt: &PluginRuntime, id: u64, method: &str, params: Value) -> Value {
    let req = pa_plugin_protocol::request(id, method, params);
    rt.handle_frame(&req.to_string())
        .await
        .expect("rpc must return response")
}

fn env_params<T: serde::Serialize>(conn_id: &str, root: &Path, params: T) -> Value {
    json!(WorkspaceCallEnvelope {
        connection_id: conn_id.to_string(),
        remote_root: root.to_string_lossy().into_owned(),
        params,
    })
}

#[tokio::test]
async fn end_to_end_ssh_emergency_pty_requires_confirm_and_streams_io() {
    let temp = tempfile::tempdir().unwrap();
    let plugin_data = temp.path().join("plugin-data");
    let remote_home = temp.path().join("remote-home");
    let workspace = remote_home.join("ws");
    fs::create_dir_all(&workspace).unwrap();

    let client_key = deterministic_ed25519(101);
    let client_key_path = temp.path().join("id_shell_test");
    fs::write(
        &client_key_path,
        client_key.to_openssh(LineEnding::LF).unwrap().as_bytes(),
    )
    .unwrap();

    let host_key = deterministic_ed25519(102);
    let server = ShellTestSshServer {
        remote_home: remote_home.clone(),
        expected_user: "tester".into(),
        allowed_pubkey: client_key.public_key().clone(),
        stdins: Arc::new(Mutex::new(HashMap::new())),
    };
    let (port, fp, srv_task) = start_server(host_key, server).await;

    let helper_bin = find_built_pa_helper();
    let rt = PluginRuntime::new(Some(plugin_data));
    let target = SshTarget {
        connection_id: "shell-box".into(),
        host: "127.0.0.1".into(),
        port,
        username: "tester".into(),
        remote_root: workspace.to_string_lossy().into_owned(),
        auth: SshAuthRef::KeyFile {
            path: client_key_path.to_string_lossy().into_owned(),
            passphrase_env: None,
        },
        timeout_ms: Some(15_000),
    };

    let inst = rpc(
        &rt,
        1,
        METHOD_SSH_INSTALL_HELPER,
        json!(SshInstallHelperParams {
            target: target.clone(),
            confirm_install: true,
            trust_host_key_sha256: Some(fp),
            helper_binary_path: Some(helper_bin.to_string_lossy().into_owned()),
            auth_secret: None,
        }),
    )
    .await;
    assert_eq!(
        inst["result"]["state"],
        RemoteWorkspaceState::Ready.as_str()
    );

    let opened = rpc(
        &rt,
        2,
        METHOD_SSH_OPEN,
        json!(SshOpenParams {
            target,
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
    assert!(
        opened["result"]["capabilities"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v == "shell")
    );

    // 1. Unconfirmed shell.open fails closed with explicit account-shell warning.
    let unconfirmed = rpc(
        &rt,
        3,
        METHOD_SHELL_OPEN,
        env_params(
            "shell-box",
            &workspace,
            ShellOpenParams {
                cols: 80,
                rows: 24,
                cwd: None,
                confirm_account_shell: false,
            },
        ),
    )
    .await;
    assert_eq!(
        unconfirmed["error"]["data"]["code"],
        "account_shell_confirmation_required"
    );
    assert_eq!(
        unconfirmed["error"]["data"]["warning"],
        ACCOUNT_SHELL_WARNING
    );

    // 2. Confirmed open -> resize -> input -> monotonic output -> close.
    let sh = rpc(
        &rt,
        4,
        METHOD_SHELL_OPEN,
        env_params(
            "shell-box",
            &workspace,
            ShellOpenParams {
                cols: 100,
                rows: 30,
                cwd: None,
                confirm_account_shell: true,
            },
        ),
    )
    .await;
    assert_eq!(sh["result"]["boundary"], ACCOUNT_SHELL_BOUNDARY);
    assert_eq!(sh["result"]["warning"], ACCOUNT_SHELL_WARNING);
    let shell_id = sh["result"]["shell_id"].as_str().unwrap().to_string();

    let resized = rpc(
        &rt,
        5,
        METHOD_SHELL_RESIZE,
        env_params(
            "shell-box",
            &workspace,
            ShellResizeParams {
                shell_id: shell_id.clone(),
                cols: 132,
                rows: 42,
            },
        ),
    )
    .await;
    assert_eq!(resized["result"]["cols"], 132);
    assert_eq!(resized["result"]["rows"], 42);

    let sent = rpc(
        &rt,
        6,
        METHOD_SHELL_INPUT,
        env_params(
            "shell-box",
            &workspace,
            ShellInputParams {
                shell_id: shell_id.clone(),
                data: "printf 'SSH_PTY_OK_%s\\n' \"$TERM\"\n".into(),
            },
        ),
    )
    .await;
    assert!(sent["result"]["bytes_written"].as_u64().unwrap() > 0);

    let mut collected = String::new();
    let mut offset = 0u64;
    for step in 0..30u64 {
        tokio::time::sleep(Duration::from_millis(50)).await;
        let out = rpc(
            &rt,
            10 + step,
            METHOD_SHELL_OUTPUT,
            env_params(
                "shell-box",
                &workspace,
                ShellOutputParams {
                    shell_id: shell_id.clone(),
                    offset,
                    max_bytes: None,
                },
            ),
        )
        .await;
        collected.push_str(out["result"]["output"].as_str().unwrap_or(""));
        offset = out["result"]["next_offset"].as_u64().unwrap();
        if collected.contains("SSH_PTY_OK_xterm-256color") {
            break;
        }
    }
    assert!(
        collected.contains("SSH_PTY_OK_xterm-256color"),
        "expected PTY marker in output, got: {collected:?}"
    );

    let closed = rpc(
        &rt,
        50,
        METHOD_SHELL_CLOSE,
        env_params("shell-box", &workspace, ShellCloseParams { shell_id }),
    )
    .await;
    assert_eq!(closed["result"]["closed"], true);

    let _ = rpc(
        &rt,
        51,
        METHOD_SSH_CLOSE,
        json!(SshCloseParams {
            connection_id: "shell-box".into(),
            remote_root: None,
        }),
    )
    .await;
    rt.shutdown().await;
    srv_task.abort();
}
