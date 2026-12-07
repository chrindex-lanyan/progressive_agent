use super::*;

fn frame(payload: Vec<u8>) -> Vec<u8> {
    let mut bytes = (payload.len() as u32).to_be_bytes().to_vec();
    bytes.extend(payload);
    bytes
}
fn string(bytes: &[u8]) -> Vec<u8> {
    let mut result = (bytes.len() as u32).to_be_bytes().to_vec();
    result.extend(bytes);
    result
}
fn reply(kind: u8, id: u32, data: Vec<u8>) -> Vec<u8> {
    let mut result = vec![kind];
    result.extend(id.to_be_bytes());
    result.extend(data);
    frame(result)
}
fn attrs(id: u32, size: u64, mode: u32) -> Vec<u8> {
    let mut value = 5u32.to_be_bytes().to_vec();
    value.extend(size.to_be_bytes());
    value.extend(mode.to_be_bytes());
    reply(105, id, value)
}
fn status(id: u32, code: u32) -> Vec<u8> {
    let mut value = code.to_be_bytes().to_vec();
    value.extend(string(b"private server message"));
    value.extend(string(b""));
    reply(101, id, value)
}
fn version() -> Vec<u8> {
    frame(vec![2, 0, 0, 0, 3])
}
fn read_fixture(data: &[u8], end: Vec<u8>) -> Vec<u8> {
    let mut bytes = version();
    for packet in [
        attrs(1, data.len() as u64, 0o100600),
        reply(102, 2, string(b"h")),
        attrs(3, data.len() as u64, 0o100600),
        reply(103, 4, string(data)),
        end,
        attrs(6, data.len() as u64, 0o100600),
        status(7, 0),
    ] {
        bytes.extend(packet);
    }
    bytes
}
async fn session(bytes: Vec<u8>) -> Session<std::io::Cursor<Vec<u8>>, tokio::io::Sink> {
    Session::connect(
        std::io::Cursor::new(bytes),
        tokio::io::sink(),
        Arc::new(|| Ok(())),
    )
    .await
    .expect("connect")
}

#[test]
fn ssh_paths_are_explicit_posix_paths() {
    for valid in ["/", "/a b/[*]", "/文档.txt", "/$HOME/~"] {
        assert!(validate_path(valid).is_ok(), "{valid}");
    }
    for invalid in [
        "", "a", "//a", "/a/", "/a/../b", "/./a", "/a\\b", "/a\n", "/a\0",
    ] {
        assert!(validate_path(invalid).is_err(), "{invalid:?}");
    }
}
#[tokio::test]
async fn ssh_read_requires_real_eof_and_complete_utf8() {
    let mut good = session(read_fixture(b"hello", status(5, 1))).await;
    let result = good.read("/file", 5).await.expect("read");
    assert_eq!(result["text"], "hello");
    assert_eq!(result["bytes"], 5);
    let mut wrong_id = session(read_fixture(b"hello", status(4, 1))).await;
    assert_eq!(
        wrong_id.read("/file", 5).await.unwrap_err().code,
        "ssh_protocol_error"
    );
    let mut missing_eof = session(read_fixture(b"hello", status(5, 3))).await;
    assert_eq!(
        missing_eof.read("/file", 5).await.unwrap_err().code,
        "ssh_permission_denied"
    );
    let mut binary = session(read_fixture(&[255], status(5, 1))).await;
    assert_eq!(
        binary.read("/file", 5).await.unwrap_err().code,
        "ssh_utf8_required"
    );
}
#[tokio::test]
async fn ssh_read_rejects_zero_progress_and_special_opened_type() {
    let mut empty = session(read_fixture(b"", status(5, 1))).await;
    assert_eq!(
        empty.read("/file", 5).await.unwrap_err().code,
        "ssh_no_progress"
    );
    let mut bytes = version();
    bytes.extend(attrs(1, 0, 0o120777));
    bytes.extend(reply(102, 2, string(b"h")));
    bytes.extend(attrs(3, 0, 0o010600));
    let mut special = session(bytes).await;
    assert_eq!(
        special.read("/file", 5).await.unwrap_err().code,
        "ssh_regular_file_required"
    );
}
#[tokio::test]
async fn ssh_frames_are_bounded_and_truncation_is_not_eof() {
    let mut bytes = version();
    bytes.extend(65537u32.to_be_bytes());
    let mut oversized = session(bytes).await;
    assert_eq!(
        oversized.canonical("/file").await.unwrap_err().code,
        "ssh_protocol_error"
    );
    let mut truncated = session(version()).await;
    assert_eq!(
        truncated.canonical("/file").await.unwrap_err().code,
        "ssh_transport_eof"
    );
}
fn names(id: u32, count: usize) -> Vec<u8> {
    let mut bytes = (count as u32).to_be_bytes().to_vec();
    for ordinal in 0..count {
        bytes.extend(string(format!("file {ordinal}").as_bytes()));
        bytes.extend(string(b"not trusted permissions"));
        bytes.extend(4u32.to_be_bytes());
        bytes.extend(0o100600u32.to_be_bytes());
    }
    reply(104, id, bytes)
}
#[tokio::test]
async fn ssh_listing_marks_limit_and_never_parses_longname() {
    let mut bytes = version();
    bytes.extend(attrs(1, 0, 0o040700));
    bytes.extend(reply(102, 2, string(b"h")));
    bytes.extend(names(3, 257));
    bytes.extend(status(4, 0));
    let mut listing = session(bytes).await;
    let result = listing
        .list("/directory", json!({}), 65536)
        .await
        .expect("list");
    assert_eq!(result["entries"].as_array().unwrap().len(), 256);
    assert_eq!(result["truncated"], true);
    assert_eq!(result["entries"][0]["type"], "file");
}
#[tokio::test]
async fn ssh_current_check_runs_before_each_request() {
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let checked = calls.clone();
    let check: CheckRemoteSsh = Arc::new(move || {
        if checked.fetch_add(1, Ordering::SeqCst) > 0 {
            Err(err("revoked"))
        } else {
            Ok(())
        }
    });
    let mut session = Session::connect(std::io::Cursor::new(version()), tokio::io::sink(), check)
        .await
        .unwrap();
    assert_eq!(
        session.canonical("/file").await.unwrap_err().code,
        "revoked"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

// Actual owned children supplement the Session codec tests above. The fake
// executable never opens a socket and uses only freshly created synthetic data.
struct SshChildFixture {
    temp: tempfile::TempDir,
    host: Arc<crate::tools::ToolHost>,
    connection: Arc<crate::remote_ssh::ResolvedConnection>,
    source: crate::remote_ssh::RemoteSshSource,
    gate: Arc<crate::workspace_gate::WorkspaceGate>,
    cancel: CancellationToken,
    release: Arc<std::sync::atomic::AtomicBool>,
}

impl SshChildFixture {
    fn new(stall: bool, allow_execute: bool) -> Self {
        use std::os::unix::fs::PermissionsExt as _;
        let base = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tmp");
        std::fs::create_dir_all(&base).unwrap();
        let temp = tempfile::Builder::new()
            .prefix("r08-ssh-child-")
            .tempdir_in(base)
            .unwrap();
        let program = temp.path().join("fake-ssh");
        let script = r#"#!/usr/bin/python3 -I
import fcntl,json,os,pathlib,signal,stat,sys,time
options={}
for i,arg in enumerate(sys.argv[1:]):
    if arg=='-o':
        name,value=sys.argv[i+2].split('=',1)
        options[name]=value
def captured(path):
    fd=os.open(path,os.O_RDONLY)
    try:
        return {'text':os.read(fd,65537).decode('ascii'),
                'seals':fcntl.fcntl(fd,fcntl.F_GET_SEALS),
                'mode':stat.S_IMODE(os.fstat(fd).st_mode)}
    finally:os.close(fd)
signal.signal(signal.SIGTERM,signal.SIG_IGN)
report={'pid':os.getpid(),'argv':sys.argv[1:],'env':dict(os.environ),
        'key':captured(options['IdentityFile']),
        'known_hosts':captured(options['UserKnownHostsFile'])}
destination=pathlib.Path(__file__).with_name('child.json')
ready=destination.with_suffix('.ready')
ready.write_text(json.dumps(report))
ready.replace(destination)
if '-s' not in sys.argv[1:]:
    if options['LogLevel'] != 'QUIET':
        print('synthetic SSH client error', file=sys.stderr)
    sys.exit(255)
if __STALL__:
    while True:time.sleep(.01)
"#;
        std::fs::write(
            &program,
            script.replace("__STALL__", if stall { "True" } else { "False" }),
        )
        .unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
        let key = temp.path().join("synthetic-key");
        std::fs::write(&key, b"R08 SYNTHETIC PRIVATE KEY BYTES\n").unwrap();
        std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o600)).unwrap();
        let mut settings = crate::remote_ssh::test_settings();
        settings.ssh_program = Some(program);
        let config = settings.connections.get_mut("fixture").unwrap();
        config.identity_file = key;
        config.allow_execute = allow_execute;
        let connection = settings.resolve().unwrap()["fixture"].clone();
        let source = connection.source(Uuid::new_v4());
        let host = Arc::new(
            crate::tools::ToolHost::new(temp.path(), crate::tools::ToolSettings::default())
                .unwrap(),
        );
        Self {
            temp,
            host,
            connection,
            source,
            gate: crate::workspace_gate::WorkspaceGate::new(false),
            cancel: CancellationToken::new(),
            release: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }
    fn report_path(&self) -> std::path::PathBuf {
        self.temp.path().join("child.json")
    }
    fn report(&self) -> Value {
        serde_json::from_slice(&std::fs::read(self.report_path()).unwrap()).unwrap()
    }
    fn launch(
        &self,
        check: CheckRemoteSsh,
        start: crate::tools::StartFn,
        deadline: std::time::Instant,
    ) -> tokio::task::JoinHandle<crate::tools::ToolOutcome> {
        let prepared = self
            .host
            .prepare_ssh_readonly(
                Uuid::new_v4(),
                "ssh.read",
                json!({"connection_id":"fixture","path":"/synthetic.txt"}),
                self.source.clone(),
                self.connection.clone(),
            )
            .unwrap();
        let execution = crate::tools::SshReadOnlyExecution {
            cancel: self.cancel.clone(),
            start,
            check,
            run_not_after: deadline,
            workspace: Arc::new(self.gate.execute().unwrap()),
        };
        let host = self.host.clone();
        tokio::spawn(async move { host.execute_ssh_readonly(prepared, execution).await })
    }
}
impl Drop for SshChildFixture {
    fn drop(&mut self) {
        // Even a failed assertion cannot leave a parked callback or an uncancelled
        // worker behind. Transport remains responsible for wait/reap ownership.
        self.release.store(true, Ordering::SeqCst);
        self.cancel.cancel();
    }
}
async fn ssh_child_serial() -> tokio::sync::OwnedMutexGuard<()> {
    static LOCK: std::sync::OnceLock<Arc<tokio::sync::Mutex<()>>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| Arc::new(tokio::sync::Mutex::new(())))
        .clone()
        .lock_owned()
        .await
}
async fn ssh_child_wait(label: &str, limit: Duration, mut predicate: impl FnMut() -> bool) {
    let deadline = tokio::time::Instant::now() + limit;
    while !predicate() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "{label} exceeded {limit:?}"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}
fn ssh_child_pid_exists(pid: i64) -> bool {
    std::path::Path::new(&format!("/proc/{pid}")).exists()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ssh_actual_child_reads_sealed_launch_fds_and_only_fixed_argv_environment() {
    let _serial = ssh_child_serial().await;
    let f = SshChildFixture::new(false, false);
    let task = f.launch(
        Arc::new(|| Ok(())),
        Box::new(|| Ok(())),
        std::time::Instant::now() + Duration::from_secs(9),
    );
    let outcome = tokio::time::timeout(Duration::from_secs(10), task)
        .await
        .unwrap()
        .unwrap();
    // This fake intentionally sends no SFTP response; a positive protocol/read
    // is covered separately. Its report proves the actual spawn/fd boundary.
    assert_eq!(outcome.status, "failed");
    let report = f.report();
    assert_eq!(
        report["env"],
        json!({"LC_ALL":"C","LANG":"C","PATH":"/usr/bin:/bin"})
    );
    assert_eq!(report["key"]["text"], "R08 SYNTHETIC PRIVATE KEY BYTES\n");
    assert_eq!(
        report["known_hosts"]["text"],
        format!(
            "pa-r08-fixed {} {}\n",
            f.connection.config.host_key_type, f.connection.config.host_key_base64
        )
    );
    for name in ["key", "known_hosts"] {
        assert_eq!(report[name]["mode"], 0o600);
        assert_eq!(report[name]["seals"], 15); // SEAL_SEAL|SHRINK|GROW|WRITE
    }
    let actual: Vec<String> = serde_json::from_value(report["argv"].clone()).unwrap();
    let mut expected = vec![
        "-s".to_owned(),
        "-T".into(),
        "-F".into(),
        "/dev/null".into(),
        "-p".into(),
        "22".into(),
        "-l".into(),
        "reader".into(),
    ];
    let mut options = BTreeMap::new();
    for pair in actual[8..actual.len() - 3].as_chunks::<2>().0 {
        assert_eq!(pair[0], "-o");
        let (name, value) = pair[1].split_once('=').unwrap();
        assert!(options.insert(name.to_owned(), value.to_owned()).is_none());
    }
    for name in ["IdentityFile", "UserKnownHostsFile"] {
        assert!(options[name].starts_with(&format!("/proc/{}/fd/", std::process::id())));
    }
    for (name, value) in [
        ("HostName", "fixture.invalid"),
        ("HostKeyAlias", "pa-r08-fixed"),
        ("BatchMode", "yes"),
        ("IdentitiesOnly", "yes"),
        ("IdentityAgent", "none"),
        ("IdentityFile", options["IdentityFile"].as_str()),
        ("CertificateFile", "none"),
        ("PreferredAuthentications", "publickey"),
        ("PasswordAuthentication", "no"),
        ("KbdInteractiveAuthentication", "no"),
        ("StrictHostKeyChecking", "yes"),
        ("UserKnownHostsFile", options["UserKnownHostsFile"].as_str()),
        ("GlobalKnownHostsFile", "/dev/null"),
        ("UpdateHostKeys", "no"),
        ("VerifyHostKeyDNS", "no"),
        ("ControlMaster", "no"),
        ("ControlPath", "none"),
        ("ProxyCommand", "none"),
        ("ProxyJump", "none"),
        ("PermitLocalCommand", "no"),
        ("ClearAllForwardings", "yes"),
        ("ForwardAgent", "no"),
        ("ForwardX11", "no"),
        ("RequestTTY", "no"),
        ("ConnectTimeout", "5"),
        ("ConnectionAttempts", "1"),
        ("CanonicalizeHostname", "no"),
        ("SecurityKeyProvider", "none"),
        ("PKCS11Provider", "none"),
        ("LogLevel", "QUIET"),
    ] {
        expected.push("-o".into());
        expected.push(format!("{name}={value}"));
    }
    expected.extend(["--".into(), "pa-r08-fixed".into(), "sftp".into()]);
    assert_eq!(actual, expected);
    assert!(!ssh_child_pid_exists(report["pid"].as_i64().unwrap()));
    assert!(f.gate.begin_change().is_ok());
}

#[tokio::test]
async fn ssh_exec_reports_client_errors_without_verbose_logging() {
    let _serial = ssh_child_serial().await;
    let f = SshChildFixture::new(false, true);
    let prepared = f
        .host
        .prepare_ssh_exec(
            Uuid::new_v4(),
            "ssh.exec",
            json!({"connection_id":"fixture","command":"true"}),
            f.source.clone(),
            f.connection.clone(),
        )
        .unwrap();
    let outcome = f
        .host
        .execute_ssh_exec(
            prepared,
            crate::tools::SshReadOnlyExecution {
                cancel: f.cancel.clone(),
                start: Box::new(|| Ok(())),
                check: Arc::new(|| Ok(())),
                run_not_after: std::time::Instant::now() + Duration::from_secs(9),
                workspace: Arc::new(f.gate.execute().unwrap()),
            },
        )
        .await;
    let argv: Vec<String> = serde_json::from_value(f.report()["argv"].clone()).unwrap();
    let log_levels: Vec<_> = argv
        .iter()
        .filter_map(|arg| arg.strip_prefix("LogLevel="))
        .collect();
    assert_eq!(log_levels, ["ERROR"]);
    assert_eq!(outcome.status, "completed");
    assert_eq!(outcome.result["exit_code"], 255);
    assert_eq!(outcome.result["stderr"], "synthetic SSH client error\n");
    assert_eq!(outcome.result["stderr_truncated"], false);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ssh_cancel_returns_before_reap_but_retains_its_workspace_lease_and_sealed_fds() {
    let _serial = ssh_child_serial().await;
    let f = SshChildFixture::new(true, false);
    let marker = f.report_path();
    let release = f.release.clone();
    let entered = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let checked = entered.clone();
    let check: CheckRemoteSsh = Arc::new(move || {
        if marker.exists() && !release.load(Ordering::SeqCst) {
            checked.store(true, Ordering::SeqCst);
            let end = std::time::Instant::now() + Duration::from_secs(3);
            while !release.load(Ordering::SeqCst) {
                if std::time::Instant::now() >= end {
                    return Err(err("test_callback_deadline"));
                }
                std::thread::sleep(Duration::from_millis(2));
            }
        }
        Ok(())
    });
    let task = f.launch(
        check,
        Box::new(|| Ok(())),
        std::time::Instant::now() + Duration::from_secs(9),
    );
    // Launch/permit contention gets six seconds; the one-second assertion below
    // starts only after the actual child and callback have both been observed.
    ssh_child_wait("actual child parked", Duration::from_secs(6), || {
        entered.load(Ordering::SeqCst)
    })
    .await;
    let report = f.report();
    let pid = report["pid"].as_i64().unwrap();
    f.cancel.cancel();
    let outcome = tokio::time::timeout(Duration::from_secs(1), task)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(outcome.status, "cancelled");
    assert_eq!(outcome.effect, "read");
    assert!(ssh_child_pid_exists(pid));
    assert!(
        f.gate.begin_change().is_err(),
        "lease released while actual child still alive"
    );
    let args: Vec<String> = serde_json::from_value(report["argv"].clone()).unwrap();
    let key = args
        .iter()
        .find_map(|arg| arg.strip_prefix("IdentityFile="))
        .unwrap();
    assert_eq!(
        std::fs::read(key).unwrap(),
        b"R08 SYNTHETIC PRIVATE KEY BYTES\n",
        "sealed credential descriptor was dropped before actual child reap"
    );
    // CONNECTIONS is shared with all other SSH tests. Its permit is held by the
    // same owning worker as this lease; do not infer availability from unrelated
    // concurrent test order or use timing-sensitive extra launches here.
    f.release.store(true, Ordering::SeqCst);
    ssh_child_wait(
        "cancelled SSH child reaped and lease released",
        Duration::from_secs(5),
        || !ssh_child_pid_exists(pid) && f.gate.begin_change().is_ok(),
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ssh_revoked_admission_never_spawns_and_earlier_run_deadline_reaps_real_child() {
    let _serial = ssh_child_serial().await;
    for reject_start in [false, true] {
        let f = SshChildFixture::new(false, false);
        let starts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = starts.clone();
        let check: CheckRemoteSsh = Arc::new(move || {
            if reject_start {
                Ok(())
            } else {
                Err(err("ssh_authority_expired"))
            }
        });
        let task = f.launch(
            check,
            Box::new(move || {
                counted.fetch_add(1, Ordering::SeqCst);
                Err(err("ssh_authority_expired"))
            }),
            std::time::Instant::now() + Duration::from_secs(9),
        );
        let outcome = tokio::time::timeout(Duration::from_secs(10), task)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(outcome.status, "failed");
        assert_eq!(outcome.effect, "none");
        assert_eq!(starts.load(Ordering::SeqCst), usize::from(reject_start));
        assert!(
            !f.report_path().exists(),
            "revoked capture launched a child"
        );
        assert!(f.gate.begin_change().is_ok());
    }
    let f = SshChildFixture::new(true, false);
    let began = std::time::Instant::now();
    // A six-second Run deadline is earlier than the transport's ten-second
    // cap, while allowing seconds for shared-permit contention and startup.
    let task = f.launch(
        Arc::new(|| Ok(())),
        Box::new(|| Ok(())),
        began + Duration::from_secs(6),
    );
    ssh_child_wait(
        "Run-deadline child launched",
        Duration::from_secs(5),
        || f.report_path().exists(),
    )
    .await;
    let pid = f.report()["pid"].as_i64().unwrap();
    let outcome = tokio::time::timeout(Duration::from_secs(7), task)
        .await
        .unwrap()
        .unwrap();
    assert!(
        began.elapsed() < Duration::from_secs(8),
        "earlier Run deadline was ignored"
    );
    assert_eq!(outcome.status, "failed");
    assert_eq!(outcome.result["code"], "timeout");
    assert_eq!(outcome.effect, "read");
    ssh_child_wait(
        "Run-deadline actual child reaped",
        Duration::from_secs(5),
        || !ssh_child_pid_exists(pid) && f.gate.begin_change().is_ok(),
    )
    .await;
}

#[test]
fn ssh_decode_capped_utf8_trims_split_multibyte_boundary_only_when_truncated() {
    use crate::tools::backend::ssh_readonly::decode_capped_utf8;
    // 3-byte Chinese characters + 4-byte emoji split at 1, 2, or 3 bytes.
    let sample = "你好世界🚀";
    let raw = sample.as_bytes();
    // Split inside '世' (starts at byte 6, 3 bytes) -> bytes[..7] and bytes[..8]
    for split in [7usize, 8] {
        let decoded = decode_capped_utf8(raw[..split].to_vec(), true).unwrap();
        assert_eq!(decoded, "你好");
        // Untruncated invalid trailing sequence MUST still be rejected.
        let err = decode_capped_utf8(raw[..split].to_vec(), false).unwrap_err();
        assert_eq!(err.code, "ssh_output_not_utf8");
    }
    // Split inside 4-byte emoji '🚀' (starts at byte 12) -> +1, +2, +3 trailing bytes
    for split in [13usize, 14, 15] {
        let decoded = decode_capped_utf8(raw[..split].to_vec(), true).unwrap();
        assert_eq!(decoded, "你好世界");
    }
    // Mid-stream invalid byte MUST still be rejected even when truncated=true.
    let mut corrupt = b"hello".to_vec();
    corrupt.push(0xFF);
    corrupt.extend_from_slice(b"world");
    let err = decode_capped_utf8(corrupt, true).unwrap_err();
    assert_eq!(err.code, "ssh_output_not_utf8");
}

#[test]
fn ssh_build_exec_result_shrinks_oversized_escaped_output_or_returns_limit() {
    use crate::tools::backend::ssh_readonly::build_exec_result;
    let source = crate::remote_ssh::RemoteSshSource {
        workspace_id: Uuid::new_v4(),
        connection_id: "fixture".into(),
        configuration_sha256: "a".repeat(64),
        host: "127.0.0.1".into(),
        port: 22,
        user: "tester".into(),
        host_key_sha256: format!("SHA256:{}", "A".repeat(43)),
        scope: crate::remote_ssh::AuthorizationScope::AccountReadonly,
        execute: true,
        write: false,
    };
    // 48 KiB of control chars expands 6x (~288 KiB) under JSON escaping.
    let heavily_escaped = "\u{0001}中".repeat(12 * 1024);
    let result = build_exec_result(
        &source,
        "echo test",
        "2026-11-30T00:00:00Z",
        0,
        heavily_escaped,
        "err".into(),
        false,
        false,
    )
    .unwrap();
    let wrapper = json!({
        "status": "completed",
        "effect": "write",
        "result": &result,
        "artifacts": [],
    });
    assert!(
        serde_json::to_vec(&wrapper).unwrap().len() <= 65536,
        "wrapped ssh.exec result must stay <= 64 KiB"
    );
    assert_eq!(result["stdout_truncated"], true);
    assert_eq!(result["stderr_truncated"], false);
    assert_eq!(result["stderr"], "err");

    // If stdout is empty while stderr is oversized, shrinking stderr must NOT
    // mark empty stdout as truncated.
    let stderr_only = build_exec_result(
        &source,
        "echo err >&2",
        "2026-11-30T00:00:00Z",
        1,
        String::new(),
        "\u{0001}中".repeat(12 * 1024),
        false,
        false,
    )
    .unwrap();
    let wrapper = json!({
        "status": "completed",
        "effect": "write",
        "result": &stderr_only,
        "artifacts": [],
    });
    assert!(serde_json::to_vec(&wrapper).unwrap().len() <= 65536);
    assert_eq!(stderr_only["stdout"], "");
    assert_eq!(stderr_only["stdout_truncated"], false);
    assert_eq!(stderr_only["stderr_truncated"], true);

    // If even empty stdout/stderr cannot fit (e.g. heavily escaped huge command),
    // return `ssh_output_limit` instead of producing an invalid oversized result.
    let huge_command = "\u{0001}".repeat(12 * 1024);
    let err = build_exec_result(
        &source,
        &huge_command,
        "2026-11-30T00:00:00Z",
        0,
        "out".into(),
        "err".into(),
        false,
        false,
    )
    .unwrap_err();
    assert_eq!(err.code, "ssh_output_limit");
}

fn parse_sent_sftp_packets(buf: &[u8]) -> Vec<(u8, u32, Vec<u8>)> {
    let mut offset = 0;
    let mut packets = Vec::new();
    while offset + 4 <= buf.len() {
        let len = u32::from_be_bytes(buf[offset..offset + 4].try_into().unwrap()) as usize;
        offset += 4;
        assert!(offset + len <= buf.len());
        let payload = &buf[offset..offset + len];
        offset += len;
        let kind = payload[0];
        let id = if kind == 1 {
            0
        } else {
            u32::from_be_bytes(payload[1..5].try_into().unwrap())
        };
        packets.push((kind, id, payload.to_vec()));
    }
    packets
}

#[tokio::test]
async fn ssh_write_masks_fsetstat_mode_and_cleans_up_temp_only_when_not_revoked() {
    // 1. Overwriting an existing file with S_IFMT + setuid (0o104754) must send
    //    only `0o754` (`mode & 0o0777`) in Fsetstat (type 10).
    let mut replies = version();
    replies.extend(attrs(1, 3, 0o104754)); // Lstat target
    replies.extend(reply(102, 2, string(b"h"))); // OpenWrite temp
    replies.extend(status(3, 0)); // Write chunk
    replies.extend(status(4, 0)); // Fsetstat
    replies.extend(attrs(5, 5, 0o100754)); // Fstat
    replies.extend(status(6, 0)); // Close
    replies.extend(status(7, 0)); // PosixRename
    replies.extend(attrs(8, 5, 0o100754)); // verify Lstat
    replies.extend(reply(
        104,
        9,
        [
            1u32.to_be_bytes().as_slice(),
            &string(b"/target"),
            &string(b""),
            &4u32.to_be_bytes(),
            &0o100754u32.to_be_bytes(),
        ]
        .concat(),
    )); // Realpath

    let mut sent = Vec::new();
    let mut s = Session::connect(
        std::io::Cursor::new(replies),
        &mut sent,
        Arc::new(|| Ok(())),
    )
    .await
    .unwrap();
    let res = s
        .write_file("/target", b"hello", false, 65536)
        .await
        .unwrap();
    assert_eq!(res["bytes"], 5);
    drop(s);

    let packets = parse_sent_sftp_packets(&sent);
    let fsetstat = packets
        .iter()
        .find(|(kind, _, _)| *kind == 10)
        .expect("Fsetstat packet must be sent");
    let perm_offset = fsetstat.2.len() - 4;
    let sent_mode = u32::from_be_bytes(fsetstat.2[perm_offset..].try_into().unwrap());
    assert_eq!(
        sent_mode, 0o754,
        "Fsetstat must mask S_IFMT and special bits to 0o0777"
    );

    // 2. Non-revoked cancellation after OpenWrite: `check` fails with `cancelled`
    //    while `authority` stays `Ok(())` -> Close (4) + Remove (13) MUST be sent.
    let mut replies = version();
    replies.extend(attrs(1, 3, 0o100644)); // Lstat target
    replies.extend(reply(102, 2, string(b"h"))); // OpenWrite temp
    replies.extend(status(3, 0)); // Close (cleanup)
    replies.extend(status(4, 0)); // Remove (cleanup)

    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = calls.clone();
    let check: CheckRemoteSsh = Arc::new(move || {
        // Connect (0), Lstat (1), OpenWrite (2) succeed; Write (3) hits cancelled.
        if counted.fetch_add(1, Ordering::SeqCst) >= 3 {
            Err(err("cancelled"))
        } else {
            Ok(())
        }
    });
    let authority: CheckRemoteSsh = Arc::new(|| Ok(()));
    let mut sent = Vec::new();
    let mut s =
        Session::connect_with_authority(std::io::Cursor::new(replies), &mut sent, check, authority)
            .await
            .unwrap();
    let write_err = s
        .write_file("/target", b"hello", false, 65536)
        .await
        .unwrap_err();
    assert_eq!(write_err.code, "cancelled");
    drop(s);
    let packets = parse_sent_sftp_packets(&sent);
    assert!(
        packets.iter().any(|(kind, _, _)| *kind == 4),
        "non-revoked cancel must close pending temp handle"
    );
    assert!(
        packets.iter().any(|(kind, _, _)| *kind == 13),
        "non-revoked cancel must remove pending .pa-*.tmp"
    );

    // 3. Revoked authorization after OpenWrite: BOTH `check` and `authority` fail
    //    -> ZERO cleanup packets (no Close, no Remove) may be sent!
    let mut replies = version();
    replies.extend(attrs(1, 3, 0o100644)); // Lstat target
    replies.extend(reply(102, 2, string(b"h"))); // OpenWrite temp

    let revoked = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let rev_check = revoked.clone();
    let check: CheckRemoteSsh = Arc::new(move || {
        if calls.fetch_add(1, Ordering::SeqCst) >= 3 {
            rev_check.store(true, Ordering::SeqCst);
            Err(err("ssh_grant_revoked"))
        } else {
            Ok(())
        }
    });
    let rev_auth = revoked.clone();
    let authority: CheckRemoteSsh = Arc::new(move || {
        if rev_auth.load(Ordering::SeqCst) {
            Err(err("ssh_grant_revoked"))
        } else {
            Ok(())
        }
    });
    let mut sent = Vec::new();
    let mut s =
        Session::connect_with_authority(std::io::Cursor::new(replies), &mut sent, check, authority)
            .await
            .unwrap();
    let write_err = s
        .write_file("/target", b"hello", false, 65536)
        .await
        .unwrap_err();
    assert_eq!(write_err.code, "ssh_grant_revoked");
    drop(s);
    let packets = parse_sent_sftp_packets(&sent);
    assert!(
        !packets.iter().any(|(kind, _, _)| *kind == 4 || *kind == 13),
        "revoked authorization must send ZERO cleanup packets"
    );
}

#[tokio::test]
async fn sftp_cleanup_aborts_on_mid_frame_cancel_and_close_failure() {
    use tokio::io::AsyncWriteExt;

    // 1. Mid-frame cancellation sets `read_dirty = true`: cleanup_pending_temp
    //    must return immediately without draining or sending Close/Remove.
    let (mut server_tx, client_rx) = tokio::io::duplex(4096);
    let mut seed = version();
    seed.extend(attrs(1, 3, 0o100644)); // Lstat target
    seed.extend(reply(102, 2, string(b"h"))); // OpenWrite temp
    // Feed only 2 bytes of the 4-byte header for the Write reply so `frame()`
    // blocks mid-`read_exact` and gets cancelled.
    let partial_write_reply = status(3, 0);
    seed.extend_from_slice(&partial_write_reply[..2]);
    server_tx.write_all(&seed).await.unwrap();

    let (client_tx, mut server_rx) = tokio::io::duplex(4096);
    let mut session = Session::connect_with_authority(
        client_rx,
        client_tx,
        Arc::new(|| Ok(())),
        Arc::new(|| Ok(())),
    )
    .await
    .unwrap();

    let timed_out = tokio::time::timeout(
        Duration::from_millis(50),
        session.write_file("/target", b"hello", false, 65536),
    )
    .await;
    assert!(
        timed_out.is_err(),
        "write_file must time out mid-frame read"
    );
    assert!(session.read_dirty);
    assert!(session.pending_temp.is_some());

    // Now supply the remaining bytes; cleanup MUST still bail out because
    // the reader stream was left mid-frame (`read_dirty == true`).
    server_tx
        .write_all(&partial_write_reply[2..])
        .await
        .unwrap();
    session.cleanup_pending_temp().await;
    assert!(session.pending_temp.is_none());
    drop(session);

    let mut sent = Vec::new();
    tokio::io::AsyncReadExt::read_to_end(&mut server_rx, &mut sent)
        .await
        .unwrap();
    let packets = parse_sent_sftp_packets(&sent);
    assert!(
        !packets.iter().any(|(kind, _, _)| *kind == 4 || *kind == 13),
        "mid-frame cancel must not send Close or Remove on a desynced reader"
    );

    // 2. When cleanup Close fails (e.g. transport EOF), Remove MUST NOT be sent.
    let mut replies = version();
    replies.extend(attrs(1, 3, 0o100644)); // Lstat target
    replies.extend(reply(102, 2, string(b"h"))); // OpenWrite temp
    // Deliberately omit Close reply so cleanup_rpc(Request::Close) returns Err(ssh_transport_eof).
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = calls.clone();
    let check: CheckRemoteSsh = Arc::new(move || {
        if counted.fetch_add(1, Ordering::SeqCst) >= 3 {
            Err(err("cancelled"))
        } else {
            Ok(())
        }
    });
    let mut sent = Vec::new();
    let mut session = Session::connect_with_authority(
        std::io::Cursor::new(replies),
        &mut sent,
        check,
        Arc::new(|| Ok(())),
    )
    .await
    .unwrap();
    let write_err = session
        .write_file("/target", b"hello", false, 65536)
        .await
        .unwrap_err();
    assert_eq!(write_err.code, "cancelled");
    drop(session);
    let packets = parse_sent_sftp_packets(&sent);
    assert!(
        packets.iter().any(|(kind, _, _)| *kind == 4),
        "cleanup must attempt Close when stream is clean"
    );
    assert!(
        !packets.iter().any(|(kind, _, _)| *kind == 13),
        "cleanup must NOT send Remove after Close fails"
    );
}
