// Draft only: new tests/unit/runtime/ssh_tools.rs; wire from existing runtime mod.
use super::*;

#[tokio::test]
async fn ssh_guess_without_explicit_grant_is_denied_before_transport_and_still_completes() {
    let f = fixture(
        vec![
            calls(&[(
                "guess-ssh",
                "ssh.read",
                json!({"connection_id":"not-authorized","path":"/never-read"}),
            )]),
            text("SSH target requires an explicit grant"),
        ],
        RuntimeSettings::default(),
    )
    .await;
    f.runtime.activate();
    f.runtime
        .submit(f.session, Uuid::new_v4(), "inspect".into())
        .await
        .unwrap();
    done(&f).await;
    assert_eq!(f.mock.requests.lock().unwrap().len(), 2);
    assert!(
        !f.mock.requests.lock().unwrap()[0]["tools"]
            .to_string()
            .contains("ssh_read")
    );
    let after = events(&f).await;
    assert!(!after.iter().any(|event|event.kind == "tool.intent"
        && event.payload["plan"]["name"] == "ssh.read"));
    assert!(
        !after
            .iter()
            .any(|event| event.kind == "audit.note" && event.payload["version"] == 8)
    );
    assert!(after.iter().any(|event| {
        event.kind == "tool.result"
            && event.payload["effect"] == "none"
            && event.payload["message"]["content"]
                .as_str()
                .is_some_and(|content| content.contains("ssh_grant_required"))
    }));
    assert!(after.iter().any(|event| event.kind == "model.response"
        && message_from(&f.runtime.store.lock().unwrap(), event).unwrap()["content"]
            == "SSH target requires an explicit grant"));
}

#[tokio::test]
async fn ssh_sources_never_reveals_ungranted_connection_configuration() {
    let f = fixture(
        vec![
            calls(&[("sources", "ssh.sources", json!({}))]),
            text("No authorized SSH sources"),
        ],
        RuntimeSettings::default(),
    )
    .await;
    f.runtime.activate();
    f.runtime
        .submit(f.session, Uuid::new_v4(), "list sources".into())
        .await
        .unwrap();
    done(&f).await;
    assert_eq!(f.mock.requests.lock().unwrap().len(), 2);
    let after = events(&f).await;
    assert!(after.iter().any(|event| {
        event.kind == "tool.result"
            && event.payload["message"]["content"]
                .as_str()
                .is_some_and(|content| content.contains("ssh_grant_required"))
    }));
    assert!(
        !after
            .iter()
            .any(|event| event.payload.get("identity_file").is_some())
    );
    assert!(
        !after
            .iter()
            .any(|event| event.kind == "audit.note" && event.payload["version"] == 8)
    );
}

fn settings(
    host_public: &str,
    port: u16,
    user: String,
    key: std::path::PathBuf,
) -> crate::remote_ssh::RemoteSshSettings {
    use base64::{
        Engine,
        engine::general_purpose::{STANDARD, STANDARD_NO_PAD},
    };
    use sha2::{Digest, Sha256};
    let fields: Vec<_> = host_public.split_whitespace().collect();
    let public = STANDARD.decode(fields[1]).unwrap();
    crate::remote_ssh::RemoteSshSettings {
        ssh_program: Some(
            std::env::var_os("PA_SSH_TEST_SSH")
                .map(Into::into)
                .unwrap_or_else(|| "/usr/bin/ssh".into()),
        ),
        connections: [(
            "fixture".into(),
            crate::remote_ssh::ConnectionConfig {
                host: "127.0.0.1".into(),
                port,
                user,
                identity_file: key,
                host_key_type: fields[0].into(),
                host_key_base64: fields[1].into(),
                host_key_sha256: format!(
                    "SHA256:{}",
                    STANDARD_NO_PAD.encode(Sha256::digest(public))
                ),
                authorization_scope: crate::remote_ssh::AuthorizationScope::AccountReadonly,
                allow_execute: false,
                allow_write: false,
            },
        )]
        .into(),
    }
}
fn install(
    f: &Fixture,
    settings: &crate::remote_ssh::RemoteSshSettings,
    grant: bool,
) -> (
    Arc<crate::history_access::HistoryAccess>,
    Option<crate::remote_ssh::RemoteSshGrant>,
) {
    let (sender, _) = broadcast::channel(64);
    let access = Arc::new(crate::history_access::HistoryAccess::new(sender));
    access.install_remote_ssh(settings).unwrap();
    let workspace = f
        .runtime
        .store
        .lock()
        .unwrap()
        .get_session(f.session)
        .unwrap()
        .workspace_id;
    let granted = grant.then(|| {
        let source = access.configured_remote_ssh(workspace).pop().unwrap();
        let mut scopes: Vec<String> = vec!["read".into()];
        if source.execute {
            scopes.push("execute".into());
        }
        if source.write {
            scopes.push("write".into());
        }
        access
            .grant_remote_ssh(
                Uuid::new_v4(),
                workspace,
                f.session,
                "fixture",
                &source.configuration_sha256,
                &scopes,
                access.prepare_generation().unwrap(),
            )
            .unwrap()
    });
    f.runtime.install_history_access(access.clone());
    (access, granted)
}
struct Server(std::process::Child);
impl Drop for Server {
    fn drop(&mut self) {
        use nix::{
            sys::signal::{Signal, killpg},
            unistd::Pid,
        };
        if self.0.try_wait().unwrap().is_none() {
            let pid = Pid::from_raw(self.0.id().try_into().unwrap());
            let _ = killpg(pid, Signal::SIGTERM);
            let until = std::time::Instant::now() + Duration::from_secs(2);
            while self.0.try_wait().unwrap().is_none() && std::time::Instant::now() < until {
                std::thread::sleep(Duration::from_millis(10));
            }
            if self.0.try_wait().unwrap().is_none() {
                let _ = killpg(pid, Signal::SIGKILL);
            }
            let _ = self.0.wait();
        }
    }
}
async fn server(
    f: &Fixture,
) -> (
    Server,
    crate::remote_ssh::RemoteSshSettings,
    std::path::PathBuf,
) {
    server_with(f, true).await
}
async fn server_with(
    f: &Fixture,
    force_sftp: bool,
) -> (
    Server,
    crate::remote_ssh::RemoteSshSettings,
    std::path::PathBuf,
) {
    use std::os::unix::{fs::PermissionsExt, process::CommandExt};
    use std::process::{Command, Stdio};
    let dir = f._temp.path().join("ssh-fixture");
    std::fs::create_dir(&dir).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    let keygen =
        std::env::var_os("PA_SSH_TEST_KEYGEN").unwrap_or_else(|| "/usr/bin/ssh-keygen".into());
    for name in ["host", "client"] {
        assert!(
            Command::new(&keygen)
                .args([
                    "-q",
                    "-t",
                    "ed25519",
                    "-N",
                    "",
                    "-C",
                    "pa-runtime-synthetic",
                    "-f"
                ])
                .arg(dir.join(name))
                .status()
                .unwrap()
                .success()
        );
    }
    std::fs::copy(dir.join("client.pub"), dir.join("authorized_keys")).unwrap();
    std::fs::set_permissions(
        dir.join("authorized_keys"),
        std::fs::Permissions::from_mode(0o600),
    )
    .unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let user = nix::unistd::User::from_uid(nix::unistd::geteuid())
        .unwrap()
        .unwrap()
        .name;
    let quoted = |p: &std::path::Path| {
        format!(
            "\"{}\"",
            p.to_str()
                .unwrap()
                .replace('\\', "\\\\")
                .replace('"', "\\\"")
        )
    };
    // The fixture lives under the system temp root, which StrictModes rejects.
    // This synthetic server exercises the client transport, not auth policy.
    let force = if force_sftp {
        "ForceCommand internal-sftp -R\n"
    } else {
        ""
    };
    let config = format!(
        "Port {port}\nListenAddress 127.0.0.1\nHostKey {}\nPidFile {}\nAuthorizedKeysFile {}\nPasswordAuthentication no\nKbdInteractiveAuthentication no\nPubkeyAuthentication yes\nUsePAM no\nPermitRootLogin prohibit-password\nStrictModes no\nAllowUsers {user}\nAllowTcpForwarding no\nX11Forwarding no\nPermitTunnel no\nLogLevel ERROR\nSubsystem sftp internal-sftp\n{force}",
        quoted(&dir.join("host")),
        quoted(&dir.join("sshd.pid")),
        quoted(&dir.join("authorized_keys"))
    );
    std::fs::write(dir.join("sshd.conf"), config).unwrap();
    let sshd = std::env::var_os("PA_SSH_TEST_SSHD").unwrap_or_else(|| "/usr/sbin/sshd".into());
    let log = std::fs::File::create(dir.join("sshd.log")).unwrap();
    let mut server = Server(
        Command::new(sshd)
            .args(["-D", "-e", "-f"])
            .arg(dir.join("sshd.conf"))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(log)
            .process_group(0)
            .spawn()
            .unwrap(),
    );
    let until = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        assert!(
            server.0.try_wait().unwrap().is_none(),
            "{}",
            std::fs::read_to_string(dir.join("sshd.log")).unwrap()
        );
        if tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .is_ok()
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < until,
            "synthetic sshd did not start"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let public = std::fs::read_to_string(dir.join("host.pub")).unwrap();
    let settings = settings(&public, port, user, dir.join("client"));
    (server, settings, dir)
}

#[tokio::test]
async fn ssh_runtime_real_sources_read_list_audit_revoke_reopen_regrant_and_backup() {
    let mut f = fixture(
        Vec::new(),
        RuntimeSettings {
            context_budget_tokens: Some(1_048_576),
            ..Default::default()
        },
    )
    .await;
    let (_server, settings, dir) = server(&f).await;
    let file = dir.join("odd space [x] ' Unicode.txt");
    let body = "hello remote Unicode 한글\n";
    std::fs::write(&file, body).unwrap();
    let (access, grant) = install(&f, &settings, true);
    let grant = grant.unwrap();
    f.mock.replies.lock().unwrap().extend([
        calls(&[
            ("ssh-sources", "ssh.sources", json!({})),
            (
                "ssh-read",
                "ssh.read",
                json!({"connection_id":"fixture","path":file}),
            ),
            (
                "ssh-list",
                "ssh.list",
                json!({"connection_id":"fixture","path":dir}),
            ),
        ]),
        text("SSH reads complete"),
    ]);
    f.runtime.activate();
    f.runtime
        .submit(
            f.session,
            Uuid::new_v4(),
            "inspect explicit remote source".into(),
        )
        .await
        .unwrap();
    let first = waiting(&f, None).await;
    assert_eq!(f.mock.requests.lock().unwrap().len(), 1);
    assert!(
        events(&f)
            .await
            .iter()
            .all(|e| e.kind != "audit.note" || e.payload["method"] != "ssh.read")
    );
    f.runtime
        .approve(f.session, first, true, "approved synthetic read".into())
        .await
        .unwrap();
    let second = waiting(&f, Some(first)).await;
    f.runtime
        .approve(f.session, second, true, "approved synthetic list".into())
        .await
        .unwrap();
    done(&f).await;
    assert_eq!(f.mock.requests.lock().unwrap().len(), 2);
    let history = events(&f).await;
    assert_eq!(
        history
            .iter()
            .filter(|e| e.kind == "audit.note" && e.payload["version"] == 8)
            .count(),
        3
    );
    assert!(
        f.mock.requests.lock().unwrap()[1]
            .to_string()
            .contains(body.trim())
    );
    assert_eq!(
        f.runtime
            .store
            .lock()
            .unwrap()
            .history_dependencies(f.session)
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        f.runtime.replay(f.session).await.unwrap()["replayable"],
        true
    );
    access
        .revoke_remote_ssh(grant.created_by, grant.grant_id)
        .unwrap();
    f.runtime
        .submit(f.session, Uuid::new_v4(), "continue".into())
        .await
        .unwrap();
    done(&f).await;
    assert_eq!(f.mock.requests.lock().unwrap().len(), 2);
    std::fs::remove_file(&file).unwrap();
    reopen_fixture(&mut f).await;
    // Even a mistakenly uninstalled Runtime authority cannot send typed SSH text.
    f.runtime.activate();
    f.runtime
        .submit(
            f.session,
            Uuid::new_v4(),
            "continue without authority".into(),
        )
        .await
        .unwrap();
    done(&f).await;
    assert_eq!(f.mock.requests.lock().unwrap().len(), 2);
    let (fresh, _) = install(&f, &settings, false);
    f.runtime
        .submit(f.session, Uuid::new_v4(), "continue without grant".into())
        .await
        .unwrap();
    done(&f).await;
    assert_eq!(f.mock.requests.lock().unwrap().len(), 2);
    let source = fresh
        .configured_remote_ssh(grant.workspace_id)
        .pop()
        .unwrap();
    fresh
        .grant_remote_ssh(
            Uuid::new_v4(),
            grant.workspace_id,
            f.session,
            "fixture",
            &source.configuration_sha256,
            &["read".to_string()],
            fresh.prepare_generation().unwrap(),
        )
        .unwrap();
    f.mock
        .replies
        .lock()
        .unwrap()
        .push_back(text("authorized historical text resumed"));
    f.runtime
        .submit(f.session, Uuid::new_v4(), "continue from saved text".into())
        .await
        .unwrap();
    done(&f).await;
    assert_eq!(f.mock.requests.lock().unwrap().len(), 3);
    assert!(
        f.mock.requests.lock().unwrap()[2]
            .to_string()
            .contains(body.trim())
    );
    f.runtime.shutdown();
    f.runtime.drain(Duration::from_secs(5)).await;
    let data = f._temp.path().join("data");
    let backup = f._temp.path().join("ssh-full-backup");
    let replacement =
        Storage::open(&f._temp.path().join("ssh-backup-scratch"), &f.workspace).unwrap();
    drop(std::mem::replace(
        &mut *f.runtime.store.lock().unwrap(),
        replacement,
    ));
    let python = std::env::var_os("PA_SSH_TEST_PYTHON").unwrap_or_else(|| "python3".into());
    let output = std::process::Command::new(python)
        .arg(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/offline_backup.py"))
        .args(["backup", "--data-dir"])
        .arg(&data)
        .arg("--output")
        .arg(&backup)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let proof =
        crate::storage::inspect_session_retention_with_backup(&data, f.session, &backup).unwrap();
    assert_eq!(proof["backup"]["ssh_access_audits_verified"], 3);
    export_schema27_fixture(&data, &backup, f.session, grant.workspace_id);
}

#[tokio::test]
async fn ssh_exec_real_command_reports_stdout_exit_and_write_audit() {
    let f = fixture(
        Vec::new(),
        RuntimeSettings {
            context_budget_tokens: Some(1_048_576),
            ..Default::default()
        },
    )
    .await;
    let (_server, mut settings, _dir) = server_with(&f, false).await;
    settings
        .connections
        .get_mut("fixture")
        .unwrap()
        .allow_execute = true;
    let (_access, grant) = install(&f, &settings, true);
    assert!(grant.unwrap().source.execute);
    f.mock.replies.lock().unwrap().extend([
        calls(&[(
            "ssh-exec",
            "ssh.exec",
            json!({"connection_id":"fixture","command":"printf hello"}),
        )]),
        text("exec complete"),
    ]);
    f.runtime.activate();
    f.runtime
        .submit(f.session, Uuid::new_v4(), "run remote command".into())
        .await
        .unwrap();
    let first = waiting(&f, None).await;
    f.runtime
        .approve(f.session, first, true, "approved synthetic exec".into())
        .await
        .unwrap();
    done(&f).await;
    assert!(
        f.mock.requests.lock().unwrap()[0]["tools"]
            .to_string()
            .contains("ssh_exec")
    );
    let history = events(&f).await;
    let result = history
        .iter()
        .find(|e| e.kind == "tool.result" && e.payload["provider_tool_id"] == "ssh-exec")
        .unwrap();
    assert_eq!(result.payload["effect"], "write");
    assert_eq!(result.payload["status"], "completed");
    let outcome: Value =
        serde_json::from_str(result.payload["message"]["content"].as_str().unwrap()).unwrap();
    assert_eq!(outcome["result"]["stdout"], "hello");
    assert_eq!(outcome["result"]["stderr"], "");
    assert_eq!(outcome["result"]["exit_code"], 0);
    assert_eq!(outcome["result"]["source"]["execute"], true);
    assert!(history.iter().any(|e| e.kind == "audit.note"
        && e.payload["version"] == 8
        && e.payload["method"] == "ssh.exec"));
    f.runtime.shutdown();
    f.runtime.drain(Duration::from_secs(5)).await;
    let data = f._temp.path().join("data");
    let backup = f._temp.path().join("ssh-exec-backup");
    let replacement = crate::storage::Storage::open(
        &f._temp.path().join("ssh-exec-backup-scratch"),
        &f.workspace,
    )
    .unwrap();
    drop(std::mem::replace(
        &mut *f.runtime.store.lock().unwrap(),
        replacement,
    ));
    let python = std::env::var_os("PA_SSH_TEST_PYTHON").unwrap_or_else(|| "python3".into());
    let output = std::process::Command::new(python)
        .arg(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/offline_backup.py"))
        .args(["backup", "--data-dir"])
        .arg(&data)
        .arg("--output")
        .arg(&backup)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let proof =
        crate::storage::inspect_session_retention_with_backup(&data, f.session, &backup).unwrap();
    assert_eq!(proof["backup"]["ssh_access_audits_verified"], 1);
}

#[tokio::test]
async fn ssh_write_atomically_replaces_existing_file_and_audits() {
    use std::os::unix::fs::PermissionsExt;
    let f = fixture(
        Vec::new(),
        RuntimeSettings {
            context_budget_tokens: Some(1_048_576),
            ..Default::default()
        },
    )
    .await;
    let (_server, mut settings, dir) = server_with(&f, false).await;
    {
        let config = settings.connections.get_mut("fixture").unwrap();
        config.authorization_scope = crate::remote_ssh::AuthorizationScope::AccountReadwrite;
        config.allow_write = true;
    }
    let (_access, grant) = install(&f, &settings, true);
    assert!(grant.unwrap().source.write);
    let file = dir.join("written.txt");
    std::fs::write(&file, "old content").unwrap();
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o640)).unwrap();
    let body = "new content 한글
";
    f.mock.replies.lock().unwrap().extend([
        calls(&[(
            "ssh-write",
            "ssh.write",
            json!({"connection_id":"fixture","path":file,"content":body}),
        )]),
        text("write complete"),
    ]);
    f.runtime.activate();
    f.runtime
        .submit(f.session, Uuid::new_v4(), "write remote file".into())
        .await
        .unwrap();
    let first = waiting(&f, None).await;
    f.runtime
        .approve(f.session, first, true, "approved synthetic write".into())
        .await
        .unwrap();
    done(&f).await;
    let history = events(&f).await;
    assert_eq!(std::fs::read_to_string(&file).unwrap(), body);
    assert_eq!(
        std::fs::metadata(&file).unwrap().permissions().mode() & 0o777,
        0o640
    );
    assert!(!std::fs::read_dir(&dir).unwrap().any(|entry| {
        entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .contains(".pa-")
    }));
    assert!(
        f.mock.requests.lock().unwrap()[0]["tools"]
            .to_string()
            .contains("ssh_write")
    );
    let result = history
        .iter()
        .find(|e| e.kind == "tool.result" && e.payload["provider_tool_id"] == "ssh-write")
        .unwrap();
    assert_eq!(result.payload["effect"], "write");
    assert_eq!(result.payload["status"], "completed");
    let outcome: Value =
        serde_json::from_str(result.payload["message"]["content"].as_str().unwrap()).unwrap();
    assert_eq!(outcome["result"]["path"], file.to_str().unwrap());
    assert_eq!(outcome["result"]["bytes"], body.len());
    assert_eq!(
        outcome["result"]["sha256"],
        crate::compaction::digest(body.as_bytes())
    );
    assert_eq!(outcome["result"]["created"], false);
    assert_eq!(outcome["result"]["source"]["write"], true);
    assert_eq!(
        history
            .iter()
            .filter(|e| e.kind == "audit.note"
                && e.payload["version"] == 8
                && e.payload["method"] == "ssh.write")
            .count(),
        1
    );
    f.runtime.shutdown();
    f.runtime.drain(Duration::from_secs(5)).await;
    let data = f._temp.path().join("data");
    let backup = f._temp.path().join("ssh-write-backup");
    let replacement = crate::storage::Storage::open(
        &f._temp.path().join("ssh-write-backup-scratch"),
        &f.workspace,
    )
    .unwrap();
    drop(std::mem::replace(
        &mut *f.runtime.store.lock().unwrap(),
        replacement,
    ));
    let python = std::env::var_os("PA_SSH_TEST_PYTHON").unwrap_or_else(|| "python3".into());
    let output = std::process::Command::new(python)
        .arg(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/offline_backup.py"))
        .args(["backup", "--data-dir"])
        .arg(&data)
        .arg("--output")
        .arg(&backup)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let proof =
        crate::storage::inspect_session_retention_with_backup(&data, f.session, &backup).unwrap();
    assert_eq!(proof["backup"]["ssh_access_audits_verified"], 1);
}

#[tokio::test]
async fn ssh_write_guess_without_write_grant_is_denied_before_transport() {
    let f = fixture(
        vec![
            calls(&[(
                "ssh-write",
                "ssh.write",
                json!({"connection_id":"fixture","path":"/never-written","content":"x"}),
            )]),
            text("write requires a separate grant"),
        ],
        RuntimeSettings::default(),
    )
    .await;
    let (_server, settings, dir) = server(&f).await;
    let (_access, _grant) = install(&f, &settings, true);
    f.runtime.activate();
    f.runtime
        .submit(f.session, Uuid::new_v4(), "write without grant".into())
        .await
        .unwrap();
    done(&f).await;
    let history = events(&f).await;
    assert!(history.iter().any(|event| {
        event.kind == "tool.result"
            && event.payload["message"]["content"]
                .as_str()
                .is_some_and(|content| content.contains("ssh_write_required"))
    }));
    assert!(
        !history
            .iter()
            .any(|event| event.kind == "audit.note" && event.payload["version"] == 8)
    );
    assert!(
        !f.mock.requests.lock().unwrap()[0]["tools"]
            .to_string()
            .contains("ssh_write")
    );
    assert!(!std::fs::read_dir(&dir).unwrap().any(|entry| {
        entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .contains("never-written")
    }));
}

#[tokio::test]
async fn ssh_write_create_new_creates_absent_name_and_refuses_existing() {
    let f = fixture(
        Vec::new(),
        RuntimeSettings {
            context_budget_tokens: Some(1_048_576),
            ..Default::default()
        },
    )
    .await;
    let (_server, mut settings, dir) = server_with(&f, false).await;
    {
        let config = settings.connections.get_mut("fixture").unwrap();
        config.authorization_scope = crate::remote_ssh::AuthorizationScope::AccountReadwrite;
        config.allow_write = true;
    }
    let (_access, grant) = install(&f, &settings, true);
    assert!(grant.unwrap().source.write);
    let absent = dir.join("created.txt");
    let existing = dir.join("existing.txt");
    std::fs::write(&existing, "keep me").unwrap();
    f.mock.replies.lock().unwrap().extend([
        calls(&[
            (
                "ssh-write-create",
                "ssh.write",
                json!({"connection_id":"fixture","path":absent,"content":"created","create_new":true}),
            ),
            (
                "ssh-write-refuse",
                "ssh.write",
                json!({"connection_id":"fixture","path":existing,"content":"replace","create_new":true}),
            ),
        ]),
        text("create_new complete"),
    ]);
    f.runtime.activate();
    f.runtime
        .submit(f.session, Uuid::new_v4(), "create new remote files".into())
        .await
        .unwrap();
    let first = waiting(&f, None).await;
    f.runtime
        .approve(f.session, first, true, "approved create".into())
        .await
        .unwrap();
    let second = waiting(&f, Some(first)).await;
    f.runtime
        .approve(f.session, second, true, "approved refusal".into())
        .await
        .unwrap();
    done(&f).await;
    assert_eq!(std::fs::read_to_string(&absent).unwrap(), "created");
    assert_eq!(std::fs::read_to_string(&existing).unwrap(), "keep me");
    let history = events(&f).await;
    let created: Value = serde_json::from_str(
        history
            .iter()
            .find(|e| {
                e.kind == "tool.result" && e.payload["provider_tool_id"] == "ssh-write-create"
            })
            .unwrap()
            .payload["message"]["content"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(created["result"]["created"], true);
    let refused = history
        .iter()
        .find(|e| e.kind == "tool.result" && e.payload["provider_tool_id"] == "ssh-write-refuse")
        .unwrap();
    assert_eq!(refused.payload["effect"], "write");
    assert_eq!(refused.payload["status"], "failed");
    assert!(
        refused.payload["message"]["content"]
            .as_str()
            .is_some_and(|content| content.contains("ssh_file_exists"))
    );
    assert_eq!(
        history
            .iter()
            .filter(|e| e.kind == "audit.note"
                && e.payload["version"] == 8
                && e.payload["method"] == "ssh.write")
            .count(),
        1
    );
}

#[tokio::test]
async fn ssh_exec_nonzero_exit_is_a_completed_write_result() {
    let f = fixture(
        Vec::new(),
        RuntimeSettings {
            context_budget_tokens: Some(1_048_576),
            ..Default::default()
        },
    )
    .await;
    let (_server, mut settings, _dir) = server_with(&f, false).await;
    settings
        .connections
        .get_mut("fixture")
        .unwrap()
        .allow_execute = true;
    let (_access, _grant) = install(&f, &settings, true);
    f.mock.replies.lock().unwrap().extend([
        calls(&[(
            "ssh-exec",
            "ssh.exec",
            json!({"connection_id":"fixture","command":"exit 7"}),
        )]),
        text("exec failed as expected"),
    ]);
    f.runtime.activate();
    f.runtime
        .submit(
            f.session,
            Uuid::new_v4(),
            "run failing remote command".into(),
        )
        .await
        .unwrap();
    let first = waiting(&f, None).await;
    f.runtime
        .approve(f.session, first, true, "approved synthetic exec".into())
        .await
        .unwrap();
    done(&f).await;
    let history = events(&f).await;
    let result = history
        .iter()
        .find(|e| e.kind == "tool.result" && e.payload["provider_tool_id"] == "ssh-exec")
        .unwrap();
    assert_eq!(result.payload["effect"], "write");
    assert_eq!(result.payload["status"], "completed");
    let outcome: Value =
        serde_json::from_str(result.payload["message"]["content"].as_str().unwrap()).unwrap();
    assert_eq!(outcome["result"]["exit_code"], 7);
}

#[tokio::test]
async fn ssh_exec_guess_without_execute_grant_is_denied_before_transport() {
    let f = fixture(
        vec![
            calls(&[(
                "ssh-exec",
                "ssh.exec",
                json!({"connection_id":"fixture","command":"true"}),
            )]),
            text("exec requires a separate grant"),
        ],
        RuntimeSettings::default(),
    )
    .await;
    let (_server, settings, _dir) = server(&f).await;
    let (_access, _grant) = install(&f, &settings, true);
    f.runtime.activate();
    f.runtime
        .submit(f.session, Uuid::new_v4(), "run denied command".into())
        .await
        .unwrap();
    done(&f).await;
    assert!(
        !f.mock.requests.lock().unwrap()[0]["tools"]
            .to_string()
            .contains("ssh_exec")
    );
    let history = events(&f).await;
    assert!(history.iter().any(|e| {
        e.kind == "tool.result"
            && e.payload["effect"] == "none"
            && e.payload["message"]["content"]
                .as_str()
                .is_some_and(|content| content.contains("ssh_exec_required"))
    }));
    assert!(
        !history
            .iter()
            .any(|e| e.kind == "audit.note" && e.payload["method"] == "ssh.exec")
    );
}

#[tokio::test]
async fn ssh_manual_denial_and_revocation_during_approval_never_read_credentials() {
    use base64::{
        Engine,
        engine::general_purpose::{STANDARD, STANDARD_NO_PAD},
    };
    use sha2::{Digest, Sha256};
    let mut blob = Vec::new();
    blob.extend_from_slice(&11u32.to_be_bytes());
    blob.extend_from_slice(b"ssh-ed25519");
    blob.extend_from_slice(&32u32.to_be_bytes());
    blob.extend_from_slice(&[9u8; 32]);
    let public = format!("ssh-ed25519 {}", STANDARD.encode(&blob));
    let settings = settings(&public, 1, "tester".into(), "/never-read-a-real-key".into());
    assert_eq!(
        settings.connections["fixture"].host_key_sha256,
        format!("SHA256:{}", STANDARD_NO_PAD.encode(Sha256::digest(blob)))
    );
    // Even with automatic approval enabled, SSH must wait for a person.
    let f = fixture(Vec::new(), RuntimeSettings::default()).await;
    let (access, grant) = install(&f, &settings, true);
    let grant = grant.unwrap();
    f.mock.replies.lock().unwrap().extend([
        calls(&[(
            "deny",
            "ssh.read",
            json!({"connection_id":"fixture","path":"/synthetic"}),
        )]),
        text("denied complete"),
    ]);
    f.runtime.activate();
    f.runtime
        .submit(f.session, Uuid::new_v4(), "read".into())
        .await
        .unwrap();
    let approval = waiting(&f, None).await;
    f.runtime
        .approve(f.session, approval, false, "denied".into())
        .await
        .unwrap();
    done(&f).await;
    assert_eq!(f.mock.requests.lock().unwrap().len(), 2);
    let history = events(&f).await;
    assert!(history.iter().any(|e| {
        e.kind == "tool.result"
            && e.payload["message"]["content"]
                .as_str()
                .is_some_and(|v| v.contains("approval_denied"))
    }));
    assert!(
        !history
            .iter()
            .any(|e| e.kind == "audit.note" && e.payload["version"] == 8)
    );
    f.mock.replies.lock().unwrap().extend([
        calls(&[(
            "revoke",
            "ssh.read",
            json!({"connection_id":"fixture","path":"/synthetic"}),
        )]),
        text("revoked before execution; no source data was read"),
    ]);
    f.runtime
        .submit(f.session, Uuid::new_v4(), "read after review".into())
        .await
        .unwrap();
    let approval = waiting(&f, Some(approval)).await;
    access
        .revoke_remote_ssh(grant.created_by, grant.grant_id)
        .unwrap();
    f.runtime
        .approve(f.session, approval, true, "too late".into())
        .await
        .unwrap();
    done(&f).await;
    // No source dependency was consumed: a denied tool can settle and allow an
    // ordinary model continuation, while the revoked SSH operation never starts.
    assert_eq!(f.mock.requests.lock().unwrap().len(), 4);
    assert!(
        !f.mock.requests.lock().unwrap()[3]["tools"]
            .to_string()
            .contains("ssh_read")
    );
    assert!(!access.has_dependencies(f.session));
    let after = events(&f).await;
    let call = after
        .iter()
        .filter(|e| e.kind == "model.response")
        .flat_map(|e| e.payload["call_slots"].as_array().into_iter().flatten())
        .find(|slot| slot["provider_tool_id"] == "revoke")
        .unwrap()["call_id"]
        .clone();
    assert!(
        !after
            .iter()
            .any(|e| e.kind == "tool.started" && e.payload["call_id"] == call)
    );
    let result = after
        .iter()
        .find(|e| e.kind == "tool.result" && e.payload["call_id"] == call)
        .unwrap();
    let outcome: Value =
        serde_json::from_str(result.payload["message"]["content"].as_str().unwrap()).unwrap();
    assert_eq!(outcome["status"], "interrupted");
    assert_eq!(outcome["effect"], "none");
    assert_eq!(outcome["result"]["code"], "interrupted");
    assert_eq!(outcome["result"]["not_executed"], true);
    assert!(
        !after
            .iter()
            .any(|e| e.kind == "audit.note" && e.payload["version"] == 8)
    );
    assert!(after.iter().any(|e| e.kind == "model.response"
        && message_from(&f.runtime.store.lock().unwrap(), e).unwrap()["content"]
            == "revoked before execution; no source data was read"));
}

// Opt-in export of this synthetic fixture only; keys live outside both copied trees.
fn export_schema27_fixture(
    data: &std::path::Path,
    backup: &std::path::Path,
    session: Uuid,
    workspace: Uuid,
) {
    let Some(destination) = std::env::var_os("PA_SSH_TEST_EXPORT_FIXTURE") else {
        return;
    };
    let destination = std::path::PathBuf::from(destination);
    assert!(destination.is_absolute());
    let allowed = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tmp")
        .canonicalize()
        .unwrap();
    let parent = destination.parent().unwrap().canonicalize().unwrap();
    assert!(
        parent.starts_with(&allowed),
        "export parent must be repository tmp"
    );
    let name = destination.file_name().unwrap();
    let destination = parent.join(name);
    assert!(!destination.exists(), "refuse replacing an export");
    let staging = parent.join(format!(".ssh-schema27-export-{}", Uuid::new_v4()));
    std::fs::create_dir(&staging).unwrap();
    fn copy_tree(source: &std::path::Path, target: &std::path::Path) {
        use std::os::unix::fs::MetadataExt;
        std::fs::create_dir(target).unwrap();
        for entry in std::fs::read_dir(source).unwrap() {
            let entry = entry.unwrap();
            let meta = std::fs::symlink_metadata(entry.path()).unwrap();
            let next = target.join(entry.file_name());
            assert!(!meta.file_type().is_symlink());
            if meta.is_dir() {
                copy_tree(&entry.path(), &next);
            } else {
                assert!(
                    meta.is_file() && meta.nlink() == 1,
                    "fixture export requires regular private files"
                );
                let bytes = std::fs::read(entry.path()).unwrap();
                assert!(
                    !bytes
                        .windows(27)
                        .any(|part| part == b"-----BEGIN OPENSSH PRIVATE K")
                );
                std::fs::write(&next, bytes).unwrap();
                std::fs::set_permissions(&next, meta.permissions()).unwrap();
            }
        }
        std::fs::set_permissions(target, std::fs::metadata(source).unwrap().permissions()).unwrap();
    }
    copy_tree(data, &staging.join("data"));
    copy_tree(backup, &staging.join("full-backup"));
    std::fs::write(staging.join("fixture.json"), serde_json::to_vec_pretty(&json!({
        "schema":27,"synthetic_only":true,"session_id":session,"workspace_id":workspace,
        "data":"data","backup":"full-backup","credentials_exported":false,
        "producer_test":"runtime::tests::ssh_tools_tests::ssh_runtime_real_sources_read_list_audit_revoke_reopen_regrant_and_backup"
    })).unwrap()).unwrap();
    std::fs::rename(staging, destination).unwrap();
}

#[tokio::test]
async fn ssh_publish_downgrades_oversized_result_before_validate_result_without_aborting_run() {
    let f = fixture(vec![], RuntimeSettings::default()).await;
    let workspace = f
        .runtime
        .store
        .lock()
        .unwrap()
        .get_session(f.session)
        .unwrap()
        .workspace_id;
    let mut cfg = crate::remote_ssh::test_settings();
    let key = f._temp.path().join("publish-dummy-key");
    std::fs::write(&key, b"TEST SSH KEY\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    let conn_cfg = cfg.connections.get_mut("fixture").unwrap();
    conn_cfg.identity_file = key;
    conn_cfg.allow_execute = true;
    let resolved = cfg.resolve().unwrap()["fixture"].clone();
    let source = resolved.source(workspace);
    let capture = crate::remote_ssh::CapturedRemoteSsh {
        grant_id: Uuid::new_v4(),
        source: source.clone(),
        connection: resolved,
    };
    let run = Uuid::new_v4();
    let step_id = Uuid::new_v4();
    let slot = crate::runtime::state::CallSlot {
        index: 0,
        call_id: Uuid::new_v4(),
        provider_tool_id: "call_oversized".into(),
        provider_tool_name: "ssh_exec".into(),
        name: "ssh.exec".into(),
        raw_arguments: json!({"connection_id": "fixture", "command": "echo big"}).to_string(),
        primary_result_event_id: Uuid::new_v4(),
    };
    // Oversized >64 KiB result JSON (would fail validate_result with CONFLICT
    // if validate_result ran first!).
    let oversized_outcome = crate::tools::ToolOutcome {
        status: "completed".into(),
        effect: "write".into(),
        result: json!({
            "source": source,
            "command": "echo big",
            "observed_at": "2026-11-30T00:00:00Z",
            "exit_code": 0,
            "stdout": "x".repeat(70 * 1024),
            "stderr": "",
            "stdout_truncated": true,
            "stderr_truncated": false,
        }),
        artifacts: Vec::new(),
    };
    crate::runtime::ssh_tools::publish_step(
        &f.runtime,
        f.session,
        run,
        step_id,
        &slot,
        vec![capture],
        oversized_outcome,
        CancellationToken::new(),
        std::time::Instant::now() + Duration::from_secs(10),
    )
    .await
    .expect("oversized SSH output must degrade to ssh_output_limit without CONFLICT");
    assert!(!f.runtime.is_poisoned());
    let recorded = events(&f).await;
    assert!(recorded.iter().any(|event| {
        event.kind == "tool.result"
            && event.event_id == slot.primary_result_event_id
            && event.payload["status"] == "interrupted"
            && event.payload["effect"] == "write"
            && event.payload["message"]["content"]
                .as_str()
                .is_some_and(|c| c.contains("ssh_output_limit"))
    }));
}
