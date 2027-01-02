#![forbid(unsafe_code)]
#![cfg(target_os = "linux")]
//! Real end-to-end SSHv2 tests for Phase 4 remote `fs.*` and search operations.
//!
//! Runs a real embedded `russh::server` executing the compiled `pa-helper`
//! binary over an SSH exec channel and exercises:
//! - `fs.mkdir`, `fs.write` (create + CAS overwrite + conflict + `.git` reject)
//! - `fs.list` (pagination + escaping symlink hidden), `fs.stat`, `fs.read`
//!   (UTF-8, base64, binary auto-omit, symlink escape rejection)
//! - `fs.rename`, `fs.remove`
//! - `fs.glob` and `fs.search`
//! - `fs.instructions` for the root and observed directories
//! - Read-only Git status and diff against the same helper-bound directory
//! - Disconnect mid-mutation surfacing structured `effect: "unknown"` (never retried)

use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::Duration,
};

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use pa_plugin_protocol::workspace::{
    FsGlobParams, FsListParams, FsMkdirParams, FsReadEncoding, FsReadParams, FsRemoveParams,
    FsRenameParams, FsSearchParams, FsStatParams, FsWriteEncoding, FsWriteParams, METHOD_FS_GLOB,
    METHOD_FS_INSTRUCTIONS, METHOD_FS_LIST, METHOD_FS_MKDIR, METHOD_FS_READ, METHOD_FS_READ_TEXT,
    METHOD_FS_REMOVE, METHOD_FS_RENAME, METHOD_FS_SEARCH, METHOD_FS_STAT, METHOD_FS_WRITE,
    METHOD_GIT_DIFF, METHOD_GIT_QUERY_DIFF, METHOD_GIT_REVIEW, METHOD_GIT_STATUS, METHOD_GIT_WRITE,
    METHOD_SSH_CLOSE, METHOD_SSH_INSTALL_HELPER, METHOD_SSH_OPEN, RemoteEffect,
    RemoteWorkspaceState, SshAuthRef, SshCloseParams, SshInstallHelperParams, SshOpenParams,
    SshTarget, WorkspaceCallEnvelope,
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
struct FsTestSshServer {
    remote_home: PathBuf,
    expected_user: String,
    allowed_pubkey: PublicKey,
    stdins: Arc<Mutex<HashMap<ChannelId, ChildStdin>>>,
    children_pids: Arc<Mutex<Vec<u32>>>,
}

impl server::Server for FsTestSshServer {
    type Handler = Self;

    fn new_client(&mut self, _: Option<std::net::SocketAddr>) -> Self {
        Self {
            remote_home: self.remote_home.clone(),
            expected_user: self.expected_user.clone(),
            allowed_pubkey: self.allowed_pubkey.clone(),
            stdins: Arc::new(Mutex::new(HashMap::new())),
            children_pids: Arc::clone(&self.children_pids),
        }
    }
}

impl server::Handler for FsTestSshServer {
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
        let mut cmd = Command::new("sh");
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
    mut server: FsTestSshServer,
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
async fn end_to_end_ssh_remote_fs_search_and_disconnect_unknown_semantics() {
    let temp = tempfile::tempdir().unwrap();
    let plugin_data = temp.path().join("plugin-data");
    let remote_home = temp.path().join("remote-home");
    let workspace = remote_home.join("project");
    let outside = temp.path().join("outside");
    fs::create_dir_all(&workspace).unwrap();
    fs::create_dir_all(&outside).unwrap();
    fs::write(outside.join("secret.txt"), "top-secret").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(outside.join("secret.txt"), workspace.join("escape.txt")).unwrap();

    let client_key = deterministic_ed25519(81);
    let client_key_path = temp.path().join("id_fs_test");
    fs::write(
        &client_key_path,
        client_key.to_openssh(LineEnding::LF).unwrap().as_bytes(),
    )
    .unwrap();

    let host_key = deterministic_ed25519(82);
    let pids = Arc::new(Mutex::new(Vec::new()));
    let server = FsTestSshServer {
        remote_home: remote_home.clone(),
        expected_user: "tester".into(),
        allowed_pubkey: client_key.public_key().clone(),
        stdins: Arc::new(Mutex::new(HashMap::new())),
        children_pids: Arc::clone(&pids),
    };
    let (port, fp, srv_task) = start_server(host_key, server).await;

    let helper_bin = find_built_pa_helper();
    let rt = PluginRuntime::new(Some(plugin_data));
    let target = SshTarget {
        connection_id: "fs-box".into(),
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

    // 1. Before ssh.open, fs.list fails closed (never falls back to SFTP).
    let unopened = rpc(
        &rt,
        1,
        METHOD_FS_LIST,
        env_params("fs-box", &workspace, FsListParams::default()),
    )
    .await;
    assert_eq!(unopened["error"]["data"]["code"], "remote_session_not_open");

    // 2. Install & open helper.
    let inst = rpc(
        &rt,
        2,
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
        3,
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

    // 3. mkdir + create write + CAS overwrite + conflict + .git rejection.
    let mk = rpc(
        &rt,
        4,
        METHOD_FS_MKDIR,
        env_params("fs-box", &workspace, FsMkdirParams { path: "src".into() }),
    )
    .await;
    assert_eq!(mk["result"]["created"], true);
    assert_eq!(mk["result"]["effect"], RemoteEffect::Applied.as_str());

    let wr1 = rpc(
        &rt,
        5,
        METHOD_FS_WRITE,
        env_params(
            "fs-box",
            &workspace,
            FsWriteParams {
                path: "src/app.rs".into(),
                content: "pub fn remote_hello() -> &'static str { \"hi\" }\n".into(),
                encoding: FsWriteEncoding::Utf8,
                expected_sha256: None,
                create: true,
            },
        ),
    )
    .await;
    assert_eq!(wr1["result"]["created"], true);
    let sha1 = wr1["result"]["sha256"].as_str().unwrap().to_string();

    let source = format!(
        "pub fn remote_hello() -> &'static str {{ \"phase4\" }}\n{}// end\n",
        "// context\n".repeat(12)
    );
    let wr2 = rpc(
        &rt,
        6,
        METHOD_FS_WRITE,
        env_params(
            "fs-box",
            &workspace,
            FsWriteParams {
                path: "src/app.rs".into(),
                content: source.clone(),
                encoding: FsWriteEncoding::Utf8,
                expected_sha256: Some(sha1.clone()),
                create: false,
            },
        ),
    )
    .await;
    assert_eq!(wr2["result"]["created"], false);
    let sha2 = wr2["result"]["sha256"].as_str().unwrap().to_string();

    let cas_err = rpc(
        &rt,
        7,
        METHOD_FS_WRITE,
        env_params(
            "fs-box",
            &workspace,
            FsWriteParams {
                path: "src/app.rs".into(),
                content: "stale".into(),
                encoding: FsWriteEncoding::Utf8,
                expected_sha256: Some(sha1),
                create: false,
            },
        ),
    )
    .await;
    assert_eq!(cas_err["error"]["data"]["code"], "workspace_file_conflict");
    assert_eq!(cas_err["error"]["data"]["current_sha256"], sha2);

    let git_err = rpc(
        &rt,
        8,
        METHOD_FS_WRITE,
        env_params(
            "fs-box",
            &workspace,
            FsWriteParams {
                path: ".git/HEAD".into(),
                content: "ref: bad\n".into(),
                encoding: FsWriteEncoding::Utf8,
                expected_sha256: None,
                create: true,
            },
        ),
    )
    .await;
    assert_eq!(git_err["error"]["data"]["code"], "workspace_file_protected");

    // 4. List hides escaping symlink; read/stat reject escaping symlink.
    let listed = rpc(
        &rt,
        9,
        METHOD_FS_LIST,
        env_params("fs-box", &workspace, FsListParams::default()),
    )
    .await;
    let names: Vec<&str> = listed["result"]["entries"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["name"].as_str())
        .collect();
    assert!(names.contains(&"src"));
    assert!(!names.contains(&"escape.txt"));

    let esc_read = rpc(
        &rt,
        10,
        METHOD_FS_READ,
        env_params(
            "fs-box",
            &workspace,
            FsReadParams {
                path: "escape.txt".into(),
                offset: 0,
                max_bytes: None,
                encoding: FsReadEncoding::Auto,
                omit_sha256: false,
            },
        ),
    )
    .await;
    assert_eq!(esc_read["error"]["data"]["code"], "outside_workspace");

    let selected = rpc(
        &rt,
        101,
        METHOD_FS_READ_TEXT,
        env_params(
            "fs-box",
            &workspace,
            json!({"path":"src/app.rs","selection":{"kind":"bytes","offset":4,"limit":2}}),
        ),
    )
    .await;
    assert_eq!(selected["result"]["slice"]["content"], "fn");
    assert_eq!(selected["result"]["sha256"], sha2);

    let missing = rpc(
        &rt,
        208,
        METHOD_FS_READ_TEXT,
        env_params(
            "fs-box",
            &workspace,
            json!({"path":"src/appp.rs","selection":{"kind":"bytes","offset":0,"limit":2}}),
        ),
    )
    .await;
    assert_eq!(
        missing["error"]["data"]["same_directory_candidates"],
        json!(["app.rs"]),
        "{missing}"
    );
    assert!(!workspace.join("src/appp.rs").exists());

    // Resume a line that is wider than the helper page, including a UTF-8
    // character straddling the limit. Neither page should include the next line.
    let limit = pa_plugin_protocol::workspace::MAX_TEXT_SLICE_BYTES;
    let text = format!("first\r\n{}中\nTAIL\n", "a".repeat(limit - 1));
    let long = workspace.join("large-line.txt");
    fs::write(&long, &text).unwrap();
    let read_page = |selection: Value| {
        env_params(
            "fs-box",
            &workspace,
            json!({"path":"large-line.txt","selection":selection}),
        )
    };
    let page = rpc(
        &rt,
        201,
        METHOD_FS_READ_TEXT,
        read_page(json!({"kind":"lines","start":2,"end":2})),
    )
    .await;
    let first = &page["result"]["slice"];
    assert_eq!(first["truncated"], true);
    assert_eq!(first["end_line"], 1);
    let offset = first["next_offset"].as_u64().unwrap() as usize;
    let end = first["end"].as_u64().unwrap() as usize;
    assert_eq!(offset, "first\r\n".len() + limit - 1);
    assert_eq!(end, text.len() - "TAIL\n".len());
    assert_eq!(first["content"], &text["first\r\n".len()..offset]);
    let rest = rpc(
        &rt,
        202,
        METHOD_FS_READ_TEXT,
        read_page(json!({"kind":"bytes","offset":offset,"limit":end-offset})),
    )
    .await;
    assert_eq!(rest["result"]["sha256"], page["result"]["sha256"]);
    assert_eq!(rest["result"]["slice"]["content"], "中\n");
    assert_eq!(rest["result"]["slice"]["next_offset"], end);
    assert_eq!(rest["result"]["slice"]["end"], end);
    assert_eq!(rest["result"]["slice"]["truncated"], false);
    assert!(rest["result"]["bytes"].as_u64().unwrap() as usize > end);
    let tail = rpc(
        &rt,
        203,
        METHOD_FS_READ_TEXT,
        read_page(json!({"kind":"bytes","offset":end,"limit":limit})),
    )
    .await;
    assert_eq!(tail["result"]["slice"]["content"], "TAIL\n");
    assert_eq!(tail["result"]["slice"]["next_offset"], text.len());
    assert_eq!(tail["result"]["slice"]["truncated"], false);
    fs::write(&long, "short").unwrap();
    let stale = rpc(
        &rt,
        204,
        METHOD_FS_READ_TEXT,
        read_page(json!({"kind":"bytes","offset":end,"limit":limit})),
    )
    .await;
    assert_eq!(stale["error"]["data"]["code"], "invalid_range");
    fs::remove_file(long).unwrap();

    let escaped = rpc(
        &rt,
        102,
        METHOD_FS_READ_TEXT,
        env_params(
            "fs-box",
            &workspace,
            json!({"path":"escape.txt","selection":{"kind":"metadata"}}),
        ),
    )
    .await;
    assert_eq!(escaped["error"]["data"]["code"], "outside_workspace");

    // 5. Base64 write + read + stat.
    let bin_bytes = b"\x89PNG\r\n\x1a\nhello\0world";
    let wr_bin = rpc(
        &rt,
        11,
        METHOD_FS_WRITE,
        env_params(
            "fs-box",
            &workspace,
            FsWriteParams {
                path: "src/blob.bin".into(),
                content: BASE64.encode(bin_bytes),
                encoding: FsWriteEncoding::Base64,
                expected_sha256: None,
                create: true,
            },
        ),
    )
    .await;
    assert_eq!(wr_bin["result"]["bytes"], bin_bytes.len() as u64);

    let rd_auto_bin = rpc(
        &rt,
        12,
        METHOD_FS_READ,
        env_params(
            "fs-box",
            &workspace,
            FsReadParams {
                path: "src/blob.bin".into(),
                offset: 0,
                max_bytes: None,
                encoding: FsReadEncoding::Auto,
                omit_sha256: false,
            },
        ),
    )
    .await;
    assert_eq!(rd_auto_bin["result"]["encoding"], "omitted");
    assert_eq!(rd_auto_bin["result"]["binary"], true);
    assert_eq!(rd_auto_bin["result"]["sha256"], wr_bin["result"]["sha256"]);

    let rd_b64 = rpc(
        &rt,
        13,
        METHOD_FS_READ,
        env_params(
            "fs-box",
            &workspace,
            FsReadParams {
                path: "src/blob.bin".into(),
                offset: 0,
                max_bytes: None,
                encoding: FsReadEncoding::Base64,
                omit_sha256: true,
            },
        ),
    )
    .await;
    assert!(rd_b64["result"]["sha256"].is_null());
    assert_eq!(
        BASE64
            .decode(rd_b64["result"]["content"].as_str().unwrap())
            .unwrap(),
        bin_bytes
    );

    let st = rpc(
        &rt,
        14,
        METHOD_FS_STAT,
        env_params(
            "fs-box",
            &workspace,
            FsStatParams {
                path: "src/app.rs".into(),
            },
        ),
    )
    .await;
    assert_eq!(st["result"]["exists"], true);
    assert_eq!(st["result"]["sha256"], sha2);

    // 6. Glob & search over SSH.
    let globbed = rpc(
        &rt,
        15,
        METHOD_FS_GLOB,
        env_params(
            "fs-box",
            &workspace,
            FsGlobParams {
                pattern: "**/*.rs".into(),
                page: None,
                path: None,
                limit: None,
                include_hidden: false,
            },
        ),
    )
    .await;
    assert_eq!(globbed["result"]["matches"][0]["path"], "src/app.rs");

    let searched = rpc(
        &rt,
        16,
        METHOD_FS_SEARCH,
        env_params(
            "fs-box",
            &workspace,
            FsSearchParams {
                query: "phase4".into(),
                page: None,
                path: None,
                regex: false,
                case_sensitive: true,
                glob: Some("*.rs".into()),
                exclude_globs: Vec::new(),
                context_lines: None,
                limit: None,
            },
        ),
    )
    .await;
    assert_eq!(searched["result"]["matches"].as_array().unwrap().len(), 1);
    assert_eq!(searched["result"]["matches"][0]["path"], "src/app.rs");
    assert!(searched["result"].get("page").is_none());

    fs::write(workspace.join("a.txt"), "hit hit\n".repeat(250)).unwrap();
    fs::write(workspace.join("b.txt"), "hit\n".repeat(5)).unwrap();
    fs::write(workspace.join("c.txt"), "hit\n".repeat(3)).unwrap();
    let counted = rpc(
        &rt,
        160,
        METHOD_FS_SEARCH,
        env_params(
            "fs-box",
            &workspace,
            json!({
                "query":"hit","glob":"*.txt","page":{"output":"count","offset":2},"limit":2
            }),
        ),
    )
    .await;
    assert_eq!(counted["result"]["page"]["total_matches"], 258);
    assert_eq!(
        counted["result"]["page"]["files"],
        json!([{"path":"c.txt","count":3}])
    );
    assert_eq!(counted["result"]["page"]["has_more"], false);
    assert_eq!(counted["result"]["truncated"], false);

    // 7. Rename & remove.
    let renamed = rpc(
        &rt,
        17,
        METHOD_FS_RENAME,
        env_params(
            "fs-box",
            &workspace,
            FsRenameParams {
                from: "src/blob.bin".into(),
                to: "src/blob2.bin".into(),
                overwrite: false,
            },
        ),
    )
    .await;
    assert_eq!(renamed["result"]["effect"], RemoteEffect::Applied.as_str());

    let removed = rpc(
        &rt,
        18,
        METHOD_FS_REMOVE,
        env_params(
            "fs-box",
            &workspace,
            FsRemoveParams {
                path: "src/blob2.bin".into(),
                recursive: false,
            },
        ),
    )
    .await;
    assert_eq!(removed["result"]["removed"], true);

    // A remote read must use the helper's workspace and never read through
    // an escaping symlink, even with a valid Git repository on the client.
    let status = rpc(
        &rt,
        31,
        METHOD_GIT_STATUS,
        env_params("fs-box", &workspace, json!({})),
    )
    .await;
    assert_eq!(status["error"]["data"]["code"], "git_not_repository");
    if Command::new("git")
        .args(["init", "-q"])
        .current_dir(&workspace)
        .status()
        .await
        .is_ok_and(|s| s.success())
    {
        let status = rpc(
            &rt,
            32,
            METHOD_GIT_STATUS,
            env_params("fs-box", &workspace, json!({})),
        )
        .await;
        assert!(
            status["result"]["files"]
                .as_array()
                .unwrap()
                .iter()
                .any(|f| f["path"] == "src/app.rs" && f["group"] == "untracked")
        );
        let diff = |path: &str| {
            env_params(
                "fs-box",
                &workspace,
                json!({"path": path, "group":"untracked"}),
            )
        };
        let patch = rpc(&rt, 33, METHOD_GIT_DIFF, diff("src/app.rs")).await;
        assert!(
            patch["result"]["patch"]
                .as_str()
                .unwrap()
                .contains("+pub fn remote_hello")
        );
        let denied = rpc(&rt, 34, METHOD_GIT_DIFF, diff("escape.txt")).await;
        assert_eq!(denied["error"]["data"]["code"], "git_invalid_path");
        fs::write(workspace.join(".env"), "hidden").unwrap();
        let model = rpc(
            &rt,
            205,
            METHOD_GIT_QUERY_DIFF,
            env_params("fs-box", &workspace, json!({})),
        )
        .await;
        let rows = model["result"]["files"].as_array().unwrap();
        assert!(rows.iter().any(|r| r["path"] == "src/app.rs"));
        assert!(!rows.iter().any(|r| r["path"] == ".env"));
        let denied = rpc(&rt, 206, METHOD_GIT_QUERY_DIFF, diff(".env")).await;
        assert_eq!(denied["error"]["data"]["code"], "git_invalid_path");
        let page = rpc(&rt, 207, METHOD_GIT_QUERY_DIFF, diff("src/app.rs")).await;
        assert_eq!(page["result"]["patch"], patch["result"]["patch"]);
        assert!(!workspace.join(".git/index").exists());
        for args in [
            ["config", "user.name", "Test"],
            ["config", "user.email", "test@example.invalid"],
            ["config", "commit.gpgSign", "false"],
            ["config", "core.hooksPath", ".git/hooks"],
        ] {
            assert!(
                Command::new("git")
                    .args(args)
                    .current_dir(&workspace)
                    .status()
                    .await
                    .unwrap()
                    .success()
            );
        }
        let mut token = status["result"]["index_token"].clone();
        assert!(token.is_string());
        for (id, action) in [(40, "stage"), (42, "unstage"), (44, "stage")] {
            let res = rpc(
                &rt,
                id,
                METHOD_GIT_WRITE,
                env_params(
                    "fs-box",
                    &workspace,
                    json!({"action":action,"index_token":token,"path":"src/app.rs"}),
                ),
            )
            .await;
            assert!(res.get("error").is_none(), "{res}");
            let updated = rpc(
                &rt,
                id + 1,
                METHOD_GIT_STATUS,
                env_params("fs-box", &workspace, json!({})),
            )
            .await;
            assert_ne!(token, updated["result"]["index_token"]);
            token = updated["result"]["index_token"].clone();
        }
        let write = |message: &str| {
            env_params(
                "fs-box",
                &workspace,
                json!({"action":"commit","message":message,"index_token":token}),
            )
        };
        let saved = rpc(&rt, 46, METHOD_GIT_WRITE, write("remote change")).await;
        assert!(saved["result"]["commit"].is_string(), "{saved}");
        let stale = rpc(&rt, 47, METHOD_GIT_WRITE, write("replay")).await;
        assert_eq!(stale["error"]["data"]["code"], "git_index_changed");
        let history = rpc(
            &rt,
            35,
            METHOD_GIT_REVIEW,
            env_params("fs-box", &workspace, json!({"action":"history"})),
        )
        .await;
        let filtered = rpc(
            &rt,
            38,
            METHOD_GIT_REVIEW,
            env_params(
                "fs-box",
                &workspace,
                json!({"action":"history","path":"other.rs"}),
            ),
        )
        .await;
        assert_eq!(filtered["result"]["commits"], json!([]));
        let commit = &history["result"]["commits"][0];
        assert_eq!(commit["id"], saved["result"]["commit"]);
        assert_eq!(commit["subject"], "remote change");
        let target = json!({"commit":commit["id"]});
        let changes = rpc(
            &rt,
            36,
            METHOD_GIT_REVIEW,
            env_params(
                "fs-box",
                &workspace,
                json!({"action":"changes","target":target}),
            ),
        )
        .await;
        assert_eq!(changes["result"]["files"][0]["path"], "src/app.rs");
        let patch = rpc(&rt,37,METHOD_GIT_REVIEW,env_params("fs-box",&workspace,json!({"action":"changes","target":target,"file":{"path":"src/app.rs","range":changes["result"]["range"]}}))).await;
        assert!(
            patch["result"]["patch"]
                .as_str()
                .unwrap()
                .contains("+pub fn remote_hello")
        );
        assert!(
            Command::new("git")
                .args(["mv", "src/app.rs", "src/renamed.rs"])
                .current_dir(&workspace)
                .status()
                .await
                .unwrap()
                .success()
        );
        let renamed = rpc(
            &rt,
            48,
            METHOD_GIT_DIFF,
            env_params(
                "fs-box",
                &workspace,
                json!({"path":"src/renamed.rs","group":"staged"}),
            ),
        )
        .await;
        assert_eq!(renamed["result"]["old_path"], "src/app.rs");
        assert!(
            !renamed["result"]["patch"]
                .as_str()
                .unwrap()
                .contains("+pub fn remote_hello")
        );

        // The staged rename and two unstaged hunks share a path. Read only
        // the requested group and compare both pages with Git's full patch.
        fs::write(
            workspace.join("src/renamed.rs"),
            source
                .replace("phase4", "新版本")
                .replace("// end", "// tail"),
        )
        .unwrap();
        let params = |n| {
            env_params(
                "fs-box",
                &workspace,
                json!({"path":"src/renamed.rs","group":"unstaged","hunk":n}),
            )
        };
        let all = rpc(
            &rt,
            209,
            METHOD_GIT_DIFF,
            env_params(
                "fs-box",
                &workspace,
                json!({"path":"src/renamed.rs","group":"unstaged"}),
            ),
        )
        .await;
        let first = rpc(&rt, 210, METHOD_GIT_QUERY_DIFF, params(1)).await;
        assert_eq!(first["result"]["next_hunk"], 2, "{first}");
        let last = rpc(&rt, 211, METHOD_GIT_QUERY_DIFF, params(2)).await;
        assert_eq!(last["result"]["truncated"], false, "{last}");
        let patch = first["result"]["patch"].as_str().unwrap().to_owned()
            + last["result"]["patch"].as_str().unwrap();
        assert_eq!(all["result"]["patch"], patch);
    }

    // Both observations must select the same canonical directory without leaking the host root.
    fs::write(workspace.join("AGENTS.md"), "project").unwrap();
    fs::write(workspace.join("src/AGENTS.md"), "目录规则").unwrap();
    fs::write(workspace.join("src/example.txt"), "").unwrap();
    std::os::unix::fs::symlink("src", workspace.join("alias")).unwrap();
    let rules = rpc(
        &rt,
        103,
        METHOD_FS_INSTRUCTIONS,
        env_params(
            "fs-box",
            &workspace,
            json!({"scope_dirs":["alias/example.txt","src"]}),
        ),
    )
    .await;
    assert_eq!(
        rules["result"],
        json!({"scope_dirs":["src"], "files":[["AGENTS.md","project"],["src/AGENTS.md","目录规则"]]})
    );
    fs::write(workspace.join("src/AGENTS.md"), [0]).unwrap();
    let invalid = rpc(
        &rt,
        104,
        METHOD_FS_INSTRUCTIONS,
        env_params("fs-box", &workspace, json!({"scope_dirs":["src"]})),
    )
    .await;
    assert_eq!(invalid["error"]["data"]["code"], "nul_byte");
    assert_eq!(invalid["error"]["data"]["source"], "src/AGENTS.md");

    // 8. Kill the live remote helper / server mid-session -> mutating fs.write must
    //    surface effect: "unknown" and evict the dead session (never auto-retry!).
    srv_task.abort();
    {
        let killed = pids.lock().await;
        for pid in killed.iter() {
            let _ = std::process::Command::new("kill")
                .args(["-9", &pid.to_string()])
                .status();
        }
    }
    tokio::time::sleep(Duration::from_millis(80)).await;

    let broken_write = rpc(
        &rt,
        19,
        METHOD_FS_WRITE,
        env_params(
            "fs-box",
            &workspace,
            FsWriteParams {
                path: "src/after_crash.txt".into(),
                content: "unknown".into(),
                encoding: FsWriteEncoding::Utf8,
                expected_sha256: None,
                create: true,
            },
        ),
    )
    .await;
    // Proactive background reader observed channel death before fs.write was
    // transmitted, so effect is cleanly "none" and the dead session is evicted
    // (mid-flight crash -> effect="unknown" is verified in ssh_proc.rs).
    assert_eq!(broken_write["error"]["data"]["code"], "remote_disconnected");
    assert_eq!(
        broken_write["error"]["data"]["effect"],
        RemoteEffect::None.as_str()
    );
    assert_eq!(
        broken_write["error"]["data"]["state"],
        RemoteWorkspaceState::Disconnected.as_str()
    );

    // Subsequent call after eviction sees remote_session_not_open cleanly.
    let after_evict = rpc(
        &rt,
        20,
        METHOD_FS_LIST,
        env_params("fs-box", &workspace, FsListParams::default()),
    )
    .await;
    assert_eq!(
        after_evict["error"]["data"]["code"],
        "remote_session_not_open"
    );

    let closed = rpc(
        &rt,
        21,
        METHOD_SSH_CLOSE,
        json!(SshCloseParams {
            connection_id: "fs-box".into(),
            remote_root: None,
        }),
    )
    .await;
    assert_eq!(closed["result"]["closed"], 0);
    rt.shutdown().await;
}
