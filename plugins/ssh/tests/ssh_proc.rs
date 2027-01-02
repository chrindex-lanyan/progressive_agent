#![forbid(unsafe_code)]
#![cfg(target_os = "linux")]
//! Real end-to-end SSHv2 tests for Phase 5 remote `bwrap` commands and jobs.
//!
//! Exercises:
//! 1. Sandboxed `proc.exec` over SSH: workspace rw, private identity, external host path
//!    inaccessible, `read_only: true` denies writes, and command timeout terminates cleanly.
//! 2. Concurrent `proc.cancel` cancelling a 30s remote command in real time over the
//!    same `HelperChannel`.
//! 3. Background job lifecycle (`job.start` -> incremental `job.read` -> `job.cancel`).
//! 4. ADR-094 hard gate negative test: hiding `bwrap` from remote `PATH` causes
//!    `bwrap_available: false`, keeps `fs.list` working, and fails closed (`bwrap_required`)
//!    for both `proc.exec` and `job.start`.
//! 5. Mid-exec helper crash surfaces structured `effect: "unknown"` (never retried).

use std::{
    collections::{BTreeMap, HashMap},
    fs,
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::{Duration, Instant},
};

use pa_plugin_protocol::workspace::{
    FsListParams, JobCancelParams, JobReadParams, JobStartParams, METHOD_FS_LIST,
    METHOD_JOB_CANCEL, METHOD_JOB_READ, METHOD_JOB_START, METHOD_PROC_CANCEL, METHOD_PROC_EXEC,
    METHOD_PROC_PREPARE, METHOD_SSH_INSTALL_HELPER, METHOD_SSH_OPEN, ProcCancelParams,
    ProcExecParams, RemoteEffect, RemoteWorkspaceState, SshAuthRef, SshInstallHelperParams,
    SshOpenParams, SshTarget, WorkspaceCallEnvelope,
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
struct ProcTestSshServer {
    remote_home: PathBuf,
    expected_user: String,
    allowed_pubkey: PublicKey,
    override_path: Option<String>,
    stdins: Arc<Mutex<HashMap<ChannelId, ChildStdin>>>,
    children_pids: Arc<Mutex<Vec<u32>>>,
}

impl server::Server for ProcTestSshServer {
    type Handler = Self;

    fn new_client(&mut self, _: Option<std::net::SocketAddr>) -> Self {
        Self {
            remote_home: self.remote_home.clone(),
            expected_user: self.expected_user.clone(),
            allowed_pubkey: self.allowed_pubkey.clone(),
            override_path: self.override_path.clone(),
            stdins: Arc::new(Mutex::new(HashMap::new())),
            children_pids: Arc::clone(&self.children_pids),
        }
    }
}

impl server::Handler for ProcTestSshServer {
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
            .current_dir(&self.remote_home)
            .env("HOME", &self.remote_home)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        if let Some(ref p) = self.override_path {
            cmd.env("PATH", p);
        }
        let mut child = match cmd.spawn() {
            Ok(child) => child,
            Err(_) => {
                session.channel_failure(channel)?;
                return Ok(());
            }
        };
        if let Some(pid) = child.id() {
            self.children_pids.lock().await.push(pid);
        }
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
    mut server: ProcTestSshServer,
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
async fn end_to_end_ssh_bwrap_exec_cancel_jobs_and_disconnect_unknown() {
    let temp = tempfile::tempdir().unwrap();
    let plugin_data = temp.path().join("plugin-data");
    let remote_home = temp.path().join("remote-home");
    let workspace = remote_home.join("ws");
    let outside = temp.path().join("outside");
    fs::create_dir_all(&workspace).unwrap();
    fs::create_dir_all(&outside).unwrap();
    fs::write(outside.join("secret.txt"), "host-only-secret").unwrap();

    let client_key = deterministic_ed25519(91);
    let client_key_path = temp.path().join("id_proc_test");
    fs::write(
        &client_key_path,
        client_key.to_openssh(LineEnding::LF).unwrap().as_bytes(),
    )
    .unwrap();

    // Resolve a login PATH relative to the SSH home before Bubblewrap changes cwd.
    fs::create_dir(remote_home.join("bin")).unwrap();
    std::os::unix::fs::symlink("/usr/bin/bwrap", remote_home.join("bin/bwrap")).unwrap();
    let path = std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into());
    let host_key = deterministic_ed25519(92);
    let pids = Arc::new(Mutex::new(Vec::new()));
    let server = ProcTestSshServer {
        remote_home: remote_home.clone(),
        expected_user: "tester".into(),
        allowed_pubkey: client_key.public_key().clone(),
        override_path: Some(format!("./bin:{path}")),
        stdins: Arc::new(Mutex::new(HashMap::new())),
        children_pids: Arc::clone(&pids),
    };
    let (port, fp, srv_task) = start_server(host_key, server).await;

    let helper_bin = find_built_pa_helper();
    let rt = Arc::new(PluginRuntime::new(Some(plugin_data)));
    let target = SshTarget {
        connection_id: "proc-box".into(),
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
    assert_eq!(opened["result"]["bwrap_available"], true);

    // Probe the actual SSH transport, filtered view and launch-time recheck.
    fs::create_dir(workspace.join("src")).unwrap();
    fs::create_dir(workspace.join(".git")).unwrap();
    fs::write(workspace.join("src/input"), "visible").unwrap();
    fs::write(workspace.join(".env.example"), "sample").unwrap();
    // A separately prepared host command runs with the SSH account's home
    // and verified physical cwd. The following ordinary command stays isolated.
    let host = rpc(
        &rt,
        110,
        METHOD_PROC_PREPARE,
        env_params(
            "proc-box",
            &workspace,
            json!({
                "cwds":["src"], "read_only":false, "allow_network":true, "host_once":true
            }),
        ),
    )
    .await;
    assert_eq!(host["result"][0]["scope"], "host_once", "{host}");
    assert!(host["result"][0]["host_uid"].is_u64());
    let executed = rpc(&rt, 111, METHOD_PROC_EXEC, env_params("proc-box", &workspace, json!({
        "mount":host["result"][0], "cwd":"src", "allow_network":true, "program":"/bin/sh",
        "args":["-c", "test -f input && test -d ../.git && test \"$HOME/ws/src\" = \"$PWD\" && pwd"]
    }))).await;
    assert_eq!(executed["result"]["exit_code"], 0, "{executed}");
    assert_eq!(executed["result"]["sandbox"], "host_no_os_sandbox");
    assert_eq!(
        executed["result"]["stdout"],
        format!("{}\n", workspace.join("src").display())
    );
    let prepare = async |id: u64, read_only: bool, allow_network: bool, cwds: Value| {
        rpc(
            &rt,
            id,
            METHOD_PROC_PREPARE,
            env_params(
                "proc-box",
                &workspace,
                json!({ "cwds": cwds, "read_only": read_only, "allow_network": allow_network }),
            ),
        )
        .await
    };
    let ro = prepare(100, true, false, json!(["src", "src", "."])).await;
    assert_eq!(ro["result"][0]["scope"], "read_only_view", "{ro}");
    assert_eq!(ro["result"][0], ro["result"][1]);
    assert_ne!(ro["result"][0]["cwd"], ro["result"][2]["cwd"]);
    let read = rpc(&rt, 101, METHOD_PROC_EXEC, env_params("proc-box", &workspace, json!({
        "mount": ro["result"][0], "cwd":"src", "read_only":true, "program":"/bin/sh",
        "args":["-c", "test -f input && test ! -w . && test ! -e ../.git && test ! -e ../.env.example"]
    }))).await;
    assert_eq!(read["result"]["exit_code"], 0, "{read}");
    assert_eq!(read["result"]["sandbox"], "bwrap");
    let rw = prepare(102, false, false, json!([".", "src"])).await;
    assert_eq!(rw["result"][0]["scope"], "project_files", "{rw}");
    assert_eq!(rw["result"][1]["scope"], "project_files");
    let network = prepare(103, false, true, json!(["."])).await;
    assert_eq!(network["result"][0]["scope"], "workspace", "{network}");
    let invalid = prepare(104, false, false, json!(["src", "missing"])).await;
    assert_eq!(invalid["error"]["data"]["ordinal"], 1, "{invalid}");
    fs::rename(workspace.join("src"), workspace.join("old-src")).unwrap();
    fs::create_dir(workspace.join("src")).unwrap();
    for (id, method) in [(105, METHOD_PROC_EXEC), (106, METHOD_JOB_START)] {
        let stale = rpc(
            &rt,
            id,
            method,
            env_params(
                "proc-box",
                &workspace,
                json!({
                    "mount":rw["result"][1], "cwd":"src", "program":"/bin/true"
                }),
            ),
        )
        .await;
        assert_eq!(stale["error"]["data"]["code"], "conflict", "{stale}");
        assert_eq!(stale["error"]["data"]["effect"], "none");
    }

    // 1. Sandboxed proc.exec uses the helper's private identity and can write only inside the mounted project.
    let outside_file = outside.join("secret.txt");
    let exec_res = rpc(
        &rt,
        3,
        METHOD_PROC_EXEC,
        env_params(
            "proc-box",
            &workspace,
            ProcExecParams {
                scratch_id: Some(uuid::Uuid::from_u128(17)),
                mount: Some(serde_json::from_value(rw["result"][0].clone()).unwrap()),
                exec_id: Some("e-1".into()),
                program: "/bin/sh".into(),
                args: vec![
                    "-c".into(),
                    format!(
                        r#"set -e
                        pwd
                        test -s .env.example
                        test "$PA_SCRATCH" = /scratch
                        test -w "$PA_SCRATCH"
                        test -d .git
                        echo hello_bwrap > greeting.txt
                        test ! -e '{}' && echo NO_OUTSIDE
                        test "$(wc -l < /etc/passwd)" -eq 1
                        test "$(wc -l < /etc/group)" -eq 1
                        id -un >/dev/null
                        id -gn >/dev/null
                        test "$(getent passwd "$(id -u)" | cut -d: -f6)" = "$HOME"
                        test "$HOME" = /tmp/home
                        test ! -e /run/docker.sock
                        echo PRIVATE_ACCOUNT"#,
                        outside_file.display()
                    ),
                ],
                cwd: None,
                env: BTreeMap::from([("PA_ENV".into(), "ok".into())]),
                timeout_ms: Some(10_000),
                max_output_bytes: None,
                read_only: false,
                allow_network: false,
            },
        ),
    )
    .await;
    assert_eq!(exec_res["result"]["exit_code"], 0);
    assert_eq!(exec_res["result"]["sandbox"], "bwrap");
    let stdout = exec_res["result"]["stdout"].as_str().unwrap();
    assert!(stdout.contains("/workspace"));
    assert!(stdout.contains("NO_OUTSIDE"));
    assert!(stdout.contains("PRIVATE_ACCOUNT"));
    assert!(!stdout.contains("host-only-secret"));
    assert_eq!(
        fs::read_to_string(workspace.join("greeting.txt")).unwrap(),
        "hello_bwrap\n"
    );

    // 2. Concurrent proc.cancel cancels a 30s sleep in real time over the same HelperChannel.
    let started = Instant::now();
    let rt_exec = Arc::clone(&rt);
    let ws_exec = workspace.clone();
    let exec_task = tokio::spawn(async move {
        rpc(
            &rt_exec,
            4,
            METHOD_PROC_EXEC,
            env_params(
                "proc-box",
                &ws_exec,
                ProcExecParams {
                    scratch_id: None,
                    mount: None,
                    exec_id: Some("cancel-target".into()),
                    program: "/bin/sh".into(),
                    args: vec!["-c".into(), "sleep 30".into()],
                    cwd: None,
                    env: BTreeMap::new(),
                    timeout_ms: Some(30_000),
                    max_output_bytes: None,
                    read_only: true,
                    allow_network: false,
                },
            ),
        )
        .await
    });
    tokio::time::sleep(Duration::from_millis(120)).await;
    let cancel_res = rpc(
        &rt,
        5,
        METHOD_PROC_CANCEL,
        env_params(
            "proc-box",
            &workspace,
            ProcCancelParams {
                exec_id: "cancel-target".into(),
            },
        ),
    )
    .await;
    assert_eq!(cancel_res["result"]["cancelled"], true);
    let cancelled_exec = exec_task.await.unwrap();
    assert_eq!(cancelled_exec["result"]["cancelled"], true);
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "proc.cancel took too long: {:?}",
        started.elapsed()
    );

    // 3. Cancel and timeout must remain distinct over the same SSH session.
    let job = JobStartParams {
        scratch_id: None,
        mount: None,
        program: "/bin/sh".into(),
        args: vec![
            "-c".into(),
            "id -un >/dev/null && id -gn >/dev/null && echo job_boot; sleep 20".into(),
        ],
        cwd: None,
        env: BTreeMap::new(),
        timeout_ms: None,
        read_only: true,
        allow_network: false,
    };
    let job_start = rpc(
        &rt,
        6,
        METHOD_JOB_START,
        env_params("proc-box", &workspace, &job),
    )
    .await;
    let job_id = job_start["result"]["job_id"].as_str().unwrap().to_string();
    assert_eq!(job_start["result"]["sandbox"], "bwrap");
    tokio::time::sleep(Duration::from_millis(150)).await;

    let read1 = rpc(
        &rt,
        7,
        METHOD_JOB_READ,
        env_params(
            "proc-box",
            &workspace,
            JobReadParams {
                job_id: job_id.clone(),
                offset: 0,
                max_bytes: None,
            },
        ),
    )
    .await;
    assert!(
        read1["result"]["output"]
            .as_str()
            .unwrap()
            .contains("job_boot")
    );
    assert_eq!(read1["result"]["state"], "running");

    let job_cancel = rpc(
        &rt,
        8,
        METHOD_JOB_CANCEL,
        env_params("proc-box", &workspace, JobCancelParams { job_id }),
    )
    .await;
    assert_eq!(job_cancel["result"]["cancelled"], true);

    let timeout_job = rpc(
        &rt,
        10,
        METHOD_JOB_START,
        env_params(
            "proc-box",
            &workspace,
            JobStartParams {
                mount: None,
                timeout_ms: Some(750),
                ..job
            },
        ),
    )
    .await;
    assert_eq!(timeout_job["result"]["state"], "running", "{timeout_job}");
    let read = env_params(
        "proc-box",
        &workspace,
        json!({"job_id":timeout_job["result"]["job_id"]}),
    );
    let finished = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let reply = rpc(&rt, 11, METHOD_JOB_READ, read.clone()).await;
            if reply["result"]["state"] != "running" {
                break reply;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("job must time out before sleep exits");
    assert_eq!(finished["result"]["state"], "failed", "{finished}");
    assert_eq!(finished["result"]["reason"], "timeout");
    assert_eq!(finished["result"]["output"], "job_boot\n");

    // 4. Mid-exec helper kill surfaces structured effect: "unknown" (never auto-retried).
    let rt_kill = Arc::clone(&rt);
    let ws_kill = workspace.clone();
    let kill_exec = tokio::spawn(async move {
        rpc(
            &rt_kill,
            9,
            METHOD_PROC_EXEC,
            env_params(
                "proc-box",
                &ws_kill,
                ProcExecParams {
                    scratch_id: None,
                    mount: None,
                    exec_id: Some("mid-crash".into()),
                    program: "/bin/sh".into(),
                    args: vec!["-c".into(), "sleep 20".into()],
                    cwd: None,
                    env: BTreeMap::new(),
                    timeout_ms: Some(20_000),
                    max_output_bytes: None,
                    read_only: false,
                    allow_network: false,
                },
            ),
        )
        .await
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    srv_task.abort();
    {
        let killed = pids.lock().await;
        for pid in killed.iter() {
            let _ = std::process::Command::new("kill")
                .args(["-9", &pid.to_string()])
                .status();
        }
    }
    let crash_res = kill_exec.await.unwrap();
    assert_eq!(crash_res["error"]["data"]["code"], "remote_effect_unknown");
    assert_eq!(
        crash_res["error"]["data"]["effect"],
        RemoteEffect::Unknown.as_str()
    );

    rt.shutdown().await;
}

#[tokio::test]
async fn missing_bwrap_keeps_fs_working_and_fails_closed_for_proc_and_jobs() {
    let temp = tempfile::tempdir().unwrap();
    let plugin_data = temp.path().join("plugin-data");
    let remote_home = temp.path().join("remote-home");
    let workspace = remote_home.join("ws");
    let shim_bin = temp.path().join("no-bwrap-bin");
    fs::create_dir_all(&workspace).unwrap();
    fs::create_dir_all(&shim_bin).unwrap();
    fs::write(workspace.join("readme.txt"), "still readable").unwrap();

    // Put a failing `bwrap` shim first on PATH so `probe_bwrap()` returns false while
    // coreutils (`uname`, `sha256sum`, `awk`, `cat`, `chmod`, `mv`) remain available.
    let fake_bwrap = shim_bin.join("bwrap");
    fs::write(&fake_bwrap, "#!/bin/sh\nexit 127\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&fake_bwrap, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let orig_path = std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into());
    let override_path = format!("{}:{orig_path}", shim_bin.display());

    let client_key = deterministic_ed25519(93);
    let client_key_path = temp.path().join("id_nobwrap");
    fs::write(
        &client_key_path,
        client_key.to_openssh(LineEnding::LF).unwrap().as_bytes(),
    )
    .unwrap();

    let host_key = deterministic_ed25519(94);
    let server = ProcTestSshServer {
        remote_home: remote_home.clone(),
        expected_user: "tester".into(),
        allowed_pubkey: client_key.public_key().clone(),
        override_path: Some(override_path),
        stdins: Arc::new(Mutex::new(HashMap::new())),
        children_pids: Arc::new(Mutex::new(Vec::new())),
    };
    let (port, fp, srv_task) = start_server(host_key, server).await;

    let helper_bin = find_built_pa_helper();
    let rt = PluginRuntime::new(Some(plugin_data));
    let target = SshTarget {
        connection_id: "nobwrap-box".into(),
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
    assert_eq!(opened["result"]["bwrap_available"], false);
    assert_eq!(
        opened["result"]["capabilities"],
        json!(["fs", "search", "shell"])
    );

    // Files remain operational without bwrap.
    let listed = rpc(
        &rt,
        3,
        METHOD_FS_LIST,
        env_params("nobwrap-box", &workspace, FsListParams::default()),
    )
    .await;
    assert_eq!(listed["result"]["entries"][0]["name"], "readme.txt");

    // Commands and jobs fail closed with bwrap_required (NEVER un-sandboxed fallback).
    let exec_err = rpc(
        &rt,
        4,
        METHOD_PROC_EXEC,
        env_params(
            "nobwrap-box",
            &workspace,
            ProcExecParams {
                scratch_id: None,
                mount: None,
                exec_id: None,
                program: "/bin/sh".into(),
                args: vec!["-c".into(), "echo should_not_run".into()],
                cwd: None,
                env: BTreeMap::new(),
                timeout_ms: Some(5_000),
                max_output_bytes: None,
                read_only: false,
                allow_network: false,
            },
        ),
    )
    .await;
    assert_eq!(exec_err["error"]["data"]["code"], "bwrap_required");

    let job_err = rpc(
        &rt,
        5,
        METHOD_JOB_START,
        env_params(
            "nobwrap-box",
            &workspace,
            JobStartParams {
                scratch_id: None,
                mount: None,
                program: "/bin/sh".into(),
                args: vec!["-c".into(), "echo should_not_run".into()],
                cwd: None,
                env: BTreeMap::new(),
                timeout_ms: Some(750),
                read_only: false,
                allow_network: false,
            },
        ),
    )
    .await;
    assert_eq!(job_err["error"]["data"]["code"], "bwrap_required");

    rt.shutdown().await;
    srv_task.abort();
}
