//! A fixed OpenSSH subsystem transport, with captured in-memory credentials.
use super::*;
use crate::remote_ssh::{RemoteSshSource, ResolvedConnection};
use nix::fcntl::{FcntlArg, SealFlag, fcntl};
use nix::sys::memfd::{MFdFlags, memfd_create};
use nix::sys::stat::{Mode, fchmod};
use nix::unistd::geteuid;
use std::os::unix::fs::OpenOptionsExt as _;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use zeroize::Zeroizing;

const MAX_KEY_BYTES: usize = 65536;
const MAX_STDERR_BYTES: usize = 16384;
static CONNECTIONS: OnceLock<Arc<Semaphore>> = OnceLock::new();

struct SpawnPhase {
    attempting: bool,
    returned: bool,
}
fn begin_admission(
    phase: &Mutex<SpawnPhase>,
    cancel: &CancellationToken,
    deadline: std::time::Instant,
) -> Result<(), ToolError> {
    let mut phase = phase.lock().map_err(|_| err("ssh_admission_unavailable"))?;
    if phase.returned {
        return Err(err("cancelled"));
    }
    check_start(cancel, Some(deadline))?;
    phase.attempting = true;
    Ok(())
}
fn stop_admission(phase: &Mutex<SpawnPhase>) -> bool {
    match phase.lock() {
        Ok(mut phase) => {
            phase.returned = true;
            phase.attempting
        }
        // Poisoning cannot justify claiming that no child was attempted.
        Err(_) => true,
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Arguments {
    connection_id: String,
    path: String,
}

pub(super) struct SshReadOnlyPlan {
    connection: Arc<ResolvedConnection>,
    source: RemoteSshSource,
    path: String,
    list: bool,
}
impl SshReadOnlyPlan {
    pub(super) fn prepare(
        name: &str,
        arguments: &Value,
        source: RemoteSshSource,
        connection: Arc<ResolvedConnection>,
    ) -> Result<Self, ToolError> {
        let args: Arguments = decode(arguments)?;
        sftp_session::validate_path(&args.path)?;
        if !matches!(name, "ssh.read" | "ssh.list")
            || args.connection_id != connection.connection_id
            || source.connection_id != connection.connection_id
            || source.configuration_sha256 != connection.configuration_sha256
            || source.host != connection.config.host
            || source.port != connection.config.port
            || source.user != connection.config.user
            || source.host_key_sha256 != connection.config.host_key_sha256
            || source.scope != connection.config.authorization_scope
        {
            return Err(err("ssh_binding_changed"));
        }
        Ok(Self {
            connection,
            source,
            path: args.path,
            list: name == "ssh.list",
        })
    }
    pub(super) fn binding(&self) -> Value {
        json!({"source":self.source,"path":self.path,"operation":if self.list {"list"} else {"read"}})
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ExecArguments {
    connection_id: String,
    command: String,
}

pub(super) struct SshExecPlan {
    connection: Arc<ResolvedConnection>,
    source: RemoteSshSource,
    command: String,
}
impl SshExecPlan {
    pub(super) fn prepare(
        name: &str,
        arguments: &Value,
        source: RemoteSshSource,
        connection: Arc<ResolvedConnection>,
    ) -> Result<Self, ToolError> {
        let args: ExecArguments = decode(arguments)?;
        if args.command.trim().is_empty()
            || args.command.len() > 16384
            || args.command.contains('\0')
        {
            return Err(err("invalid_ssh_command"));
        }
        if name != "ssh.exec"
            || args.connection_id != connection.connection_id
            || source.connection_id != connection.connection_id
            || source.configuration_sha256 != connection.configuration_sha256
            || source.host != connection.config.host
            || source.port != connection.config.port
            || source.user != connection.config.user
            || source.host_key_sha256 != connection.config.host_key_sha256
            || source.scope != connection.config.authorization_scope
            || !source.execute
            || !connection.config.allow_execute
        {
            return Err(err("ssh_binding_changed"));
        }
        Ok(Self {
            connection,
            source,
            command: args.command,
        })
    }
    pub(super) fn binding(&self) -> Value {
        json!({"source":self.source,"command":self.command,"operation":"exec"})
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WriteArguments {
    connection_id: String,
    path: String,
    content: String,
    #[serde(default)]
    create_new: bool,
}

pub(super) struct SshWritePlan {
    connection: Arc<ResolvedConnection>,
    source: RemoteSshSource,
    path: String,
    content: String,
    create_new: bool,
}
impl SshWritePlan {
    pub(super) fn prepare(
        name: &str,
        arguments: &Value,
        source: RemoteSshSource,
        connection: Arc<ResolvedConnection>,
    ) -> Result<Self, ToolError> {
        let args: WriteArguments = decode(arguments)?;
        sftp_session::validate_path(&args.path)?;
        if args.content.len() > 65536 || args.content.contains('\0') {
            return Err(err("invalid_ssh_content"));
        }
        if name != "ssh.write"
            || args.connection_id != connection.connection_id
            || source.connection_id != connection.connection_id
            || source.configuration_sha256 != connection.configuration_sha256
            || source.host != connection.config.host
            || source.port != connection.config.port
            || source.user != connection.config.user
            || source.host_key_sha256 != connection.config.host_key_sha256
            || source.scope != connection.config.authorization_scope
            || source.scope != crate::remote_ssh::AuthorizationScope::AccountReadwrite
            || !source.write
            || !connection.config.allow_write
        {
            return Err(err("ssh_binding_changed"));
        }
        Ok(Self {
            connection,
            source,
            path: args.path,
            content: args.content,
            create_new: args.create_new,
        })
    }
    pub(super) fn binding(&self) -> Value {
        json!({"source":self.source,"path":self.path,
            "content_sha256":hash(self.content.as_bytes()),"content_bytes":self.content.len(),
            "create_new":self.create_new,"operation":"write"})
    }
}

pub(super) enum SftpPlan {
    ReadOnly(SshReadOnlyPlan),
    Write(SshWritePlan),
}
impl SftpPlan {
    fn connection(&self) -> &Arc<ResolvedConnection> {
        match self {
            Self::ReadOnly(plan) => &plan.connection,
            Self::Write(plan) => &plan.connection,
        }
    }
    fn effect(&self) -> &'static str {
        match self {
            Self::ReadOnly(_) => "read",
            Self::Write(_) => "write",
        }
    }
    async fn run(
        &self,
        session: &mut sftp_session::Session<
            tokio::process::ChildStdout,
            tokio::process::ChildStdin,
        >,
        max_file: usize,
        max_output: usize,
    ) -> Result<Value, ToolError> {
        match self {
            Self::ReadOnly(plan) => {
                let canonical = session.canonical(&plan.path).await?;
                let base = json!({"source":plan.source,"path":plan.path,"canonical_path_observed":canonical,
                    "observed_at":chrono::Utc::now().to_rfc3339()});
                if plan.list {
                    session.list(&plan.path, base, max_output).await
                } else {
                    let data = session.read(&plan.path, max_file).await?;
                    let mut result = base;
                    for (key, value) in data.as_object().ok_or_else(|| err("ssh_protocol_error"))? {
                        result[key] = value.clone();
                    }
                    Ok(result)
                }
            }
            Self::Write(plan) => {
                let data = session
                    .write_file(
                        &plan.path,
                        plan.content.as_bytes(),
                        plan.create_new,
                        max_file,
                    )
                    .await?;
                let mut result = json!({"source":plan.source});
                for (key, value) in data.as_object().ok_or_else(|| err("ssh_protocol_error"))? {
                    result[key] = value.clone();
                }
                Ok(result)
            }
        }
    }
}

struct LaunchFiles {
    _key: std::fs::File,
    _known_hosts: std::fs::File,
    key_reference: String,
    known_hosts_reference: String,
}
fn reference(file: &std::fs::File) -> String {
    format!("/proc/{}/fd/{}", std::process::id(), file.as_raw_fd())
}
fn sealed(bytes: &[u8]) -> Result<std::fs::File, ToolError> {
    let descriptor = memfd_create(
        "pa-r08",
        MFdFlags::MFD_CLOEXEC | MFdFlags::MFD_ALLOW_SEALING,
    )
    .map_err(|_| err("ssh_memory_capture_failed"))?;
    let mut file = std::fs::File::from(descriptor);
    fchmod(&file, Mode::from_bits_truncate(0o600)).map_err(|_| err("ssh_memory_capture_failed"))?;
    file.write_all(bytes)
        .map_err(|_| err("ssh_memory_capture_failed"))?;
    let seals = SealFlag::F_SEAL_SEAL
        | SealFlag::F_SEAL_SHRINK
        | SealFlag::F_SEAL_GROW
        | SealFlag::F_SEAL_WRITE;
    fcntl(&file, FcntlArg::F_ADD_SEALS(seals)).map_err(|_| err("ssh_memory_capture_failed"))?;
    if fcntl(&file, FcntlArg::F_GET_SEALS).map_err(|_| err("ssh_memory_capture_failed"))?
        != seals.bits()
    {
        return Err(err("ssh_memory_capture_failed"));
    }
    Ok(file)
}
fn credential_stamp(m: &std::fs::Metadata) -> (u64, u64, u64, u32, u32, u64, i64, i64, i64, i64) {
    (
        m.dev(),
        m.ino(),
        m.len(),
        m.mode(),
        m.uid(),
        m.nlink(),
        m.mtime(),
        m.mtime_nsec(),
        m.ctime(),
        m.ctime_nsec(),
    )
}
fn capture(
    connection: &ResolvedConnection,
    check: &CheckRemoteSsh,
) -> Result<LaunchFiles, ToolError> {
    check()?;
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK | nix::libc::O_CLOEXEC)
        .open(&connection.config.identity_file)
        .map_err(|_| err("ssh_identity_unavailable"))?;
    let before = file
        .metadata()
        .map_err(|_| err("ssh_identity_unavailable"))?;
    if !before.is_file()
        || before.uid() != geteuid().as_raw()
        || before.nlink() != 1
        || !matches!(before.mode() & 0o7777, 0o400 | 0o600)
        || before.len() == 0
        || before.len() > MAX_KEY_BYTES as u64
    {
        return Err(err("ssh_identity_unsafe"));
    }
    // Reserve the entire hard bound once: a file growing during capture must
    // not cause Vec reallocation to leave an unwiped old private-key buffer.
    let mut bytes = Zeroizing::new(Vec::with_capacity(MAX_KEY_BYTES));
    let mut chunk = Zeroizing::new(vec![0; 8192]);
    loop {
        check()?;
        let n = file
            .read(&mut chunk)
            .map_err(|_| err("ssh_identity_unavailable"))?;
        if n == 0 {
            break;
        }
        if bytes.len() + n > MAX_KEY_BYTES {
            return Err(err("ssh_identity_unsafe"));
        }
        bytes.extend_from_slice(&chunk[..n]);
    }
    let after = file
        .metadata()
        .map_err(|_| err("ssh_identity_unavailable"))?;
    if credential_stamp(&before) != credential_stamp(&after) || bytes.len() as u64 != after.len() {
        return Err(err("ssh_identity_changed"));
    }
    check()?;
    let key = sealed(&bytes)?;
    drop(bytes);
    let known_hosts = sealed(
        format!(
            "pa-r08-fixed {} {}\n",
            connection.config.host_key_type, connection.config.host_key_base64
        )
        .as_bytes(),
    )?;
    check()?;
    Ok(LaunchFiles {
        key_reference: reference(&key),
        known_hosts_reference: reference(&known_hosts),
        _key: key,
        _known_hosts: known_hosts,
    })
}
pub(super) enum SshMode<'a> {
    Sftp,
    Exec(&'a str),
}
fn command(connection: &ResolvedConnection, files: &LaunchFiles, mode: SshMode<'_>) -> Command {
    let mut command = Command::new(&connection.ssh_program);
    let (target, log_level) = match mode {
        SshMode::Sftp => {
            command.arg("-s");
            ("sftp", "QUIET")
        }
        SshMode::Exec(remote) => (remote, "ERROR"),
    };
    command.args([
        "-T",
        "-F",
        "/dev/null",
        "-p",
        &connection.config.port.to_string(),
        "-l",
        &connection.config.user,
    ]);
    for (name, value) in [
        ("HostName", connection.config.host.as_str()),
        ("HostKeyAlias", "pa-r08-fixed"),
        ("BatchMode", "yes"),
        ("IdentitiesOnly", "yes"),
        ("IdentityAgent", "none"),
        ("IdentityFile", files.key_reference.as_str()),
        ("CertificateFile", "none"),
        ("PreferredAuthentications", "publickey"),
        ("PasswordAuthentication", "no"),
        ("KbdInteractiveAuthentication", "no"),
        ("StrictHostKeyChecking", "yes"),
        ("UserKnownHostsFile", files.known_hosts_reference.as_str()),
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
        ("LogLevel", log_level),
    ] {
        command.arg("-o").arg(format!("{name}={value}"));
    }
    command
        .args(["--", "pa-r08-fixed", target])
        .env_clear()
        .env("LC_ALL", "C")
        .env("LANG", "C")
        .env("PATH", "/usr/bin:/bin")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .kill_on_drop(false);
    command
}
fn outcome(error: ToolError, spawned: bool, effect: &'static str) -> ToolOutcome {
    if error.code == "cancelled" {
        cancelled(if spawned { effect } else { "none" })
    } else {
        failure(error, if spawned { effect } else { "none" })
    }
}
async fn drain_stderr(mut stderr: tokio::process::ChildStderr) -> Result<(), ToolError> {
    let mut bytes = [0; 2048];
    let mut total = 0;
    loop {
        let n = stderr
            .read(&mut bytes)
            .await
            .map_err(|_| err("ssh_transport_io"))?;
        if n == 0 {
            return Ok(());
        }
        total += n;
        if total > MAX_STDERR_BYTES {
            return Err(err("ssh_stderr_limit"));
        }
    }
}
async fn operation(
    plan: &SftpPlan,
    session: &mut sftp_session::Session<tokio::process::ChildStdout, tokio::process::ChildStdin>,
    check: CheckRemoteSsh,
    max_file: usize,
    max_output: usize,
) -> Result<Value, ToolError> {
    let result = plan.run(session, max_file, max_output).await?;
    check()?;
    if serde_json::to_vec(&result)
        .map_err(|_| err("ssh_output_limit"))?
        .len()
        > max_output
    {
        return Err(err("ssh_output_limit"));
    }
    session.shutdown().await?;
    Ok(result)
}

async fn read_capped<R: tokio::io::AsyncRead + Unpin>(
    mut reader: R,
    max: usize,
) -> Result<(Vec<u8>, bool), ToolError> {
    let mut out = Vec::new();
    let mut truncated = false;
    let mut buf = [0u8; 8192];
    loop {
        let n = reader
            .read(&mut buf)
            .await
            .map_err(|_| err("ssh_transport_io"))?;
        if n == 0 {
            return Ok((out, truncated));
        }
        let remaining = max.saturating_sub(out.len());
        if remaining == 0 {
            truncated = true;
            continue;
        }
        let take = remaining.min(n);
        out.extend_from_slice(&buf[..take]);
        if take < n {
            truncated = true;
        }
    }
}

pub(super) fn decode_capped_utf8(bytes: Vec<u8>, truncated: bool) -> Result<String, ToolError> {
    match String::from_utf8(bytes) {
        Ok(text) => Ok(text),
        Err(error) => {
            let utf8 = error.utf8_error();
            let mut bytes = error.into_bytes();
            if truncated && utf8.error_len().is_none() {
                let valid_up_to = utf8.valid_up_to();
                // A byte-cap split leaves at most 3 trailing incomplete UTF-8 bytes.
                if bytes.len().saturating_sub(valid_up_to) <= 3 {
                    bytes.truncate(valid_up_to);
                    return String::from_utf8(bytes).map_err(|_| err("ssh_output_not_utf8"));
                }
            }
            Err(err("ssh_output_not_utf8"))
        }
    }
}

const MAX_SSH_RESULT_JSON_BYTES: usize = 65536;

fn floor_char_boundary(text: &str, mut index: usize) -> usize {
    index = index.min(text.len());
    while index > 0 && !text.is_char_boundary(index) {
        index -= 1;
    }
    index
}

fn wrapped_exec_len(result: &Value) -> Result<usize, ToolError> {
    let wrapper = json!({
        "status": "completed",
        "effect": "write",
        "result": result,
        "artifacts": [],
    });
    serde_json::to_vec(&wrapper)
        .map(|bytes| bytes.len())
        .map_err(|_| err("ssh_output_limit"))
}

fn shrink_exec_field(
    value: &mut Value,
    field: &str,
    truncated_field: &str,
    text: &str,
) -> Result<bool, ToolError> {
    if text.is_empty() {
        return Ok(false);
    }
    value[truncated_field] = json!(true);
    value[field] = json!("");
    if wrapped_exec_len(value)? > MAX_SSH_RESULT_JSON_BYTES {
        return Ok(false);
    }
    let mut low = 0usize;
    let mut high = text.len();
    while low < high {
        let mid = low + (high - low).div_ceil(2);
        let cut = floor_char_boundary(text, mid);
        if cut <= low {
            let next = text[low..]
                .chars()
                .next()
                .map_or(low, |ch| low + ch.len_utf8());
            if next > high {
                break;
            }
            value[field] = json!(&text[..next]);
            if wrapped_exec_len(value)? <= MAX_SSH_RESULT_JSON_BYTES {
                low = next;
            } else {
                break;
            }
            continue;
        }
        value[field] = json!(&text[..cut]);
        if wrapped_exec_len(value)? <= MAX_SSH_RESULT_JSON_BYTES {
            low = cut;
        } else {
            high = cut.saturating_sub(1);
        }
    }
    value[field] = json!(&text[..low]);
    Ok(true)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn build_exec_result(
    source: &crate::remote_ssh::RemoteSshSource,
    command: &str,
    observed_at: &str,
    code: i32,
    stdout: String,
    stderr: String,
    stdout_truncated: bool,
    stderr_truncated: bool,
) -> Result<Value, ToolError> {
    let mut value = json!({
        "source": source,
        "command": command,
        "observed_at": observed_at,
        "exit_code": code,
        "stdout": &stdout,
        "stderr": &stderr,
        "stdout_truncated": stdout_truncated,
        "stderr_truncated": stderr_truncated,
    });
    if wrapped_exec_len(&value)? <= MAX_SSH_RESULT_JSON_BYTES {
        return Ok(value);
    }
    if shrink_exec_field(&mut value, "stdout", "stdout_truncated", &stdout)? {
        return Ok(value);
    }
    if shrink_exec_field(&mut value, "stderr", "stderr_truncated", &stderr)? {
        return Ok(value);
    }
    Err(err("ssh_output_limit"))
}

async fn exec_operation(
    stdout: tokio::process::ChildStdout,
    stderr: tokio::process::ChildStderr,
    check: CheckRemoteSsh,
    max_stdout: usize,
    max_stderr: usize,
) -> Result<(String, String, bool, bool), ToolError> {
    let stdout_read = read_capped(stdout, max_stdout);
    let stderr_read = read_capped(stderr, max_stderr);
    let (stdout_result, stderr_result) = tokio::join!(stdout_read, stderr_read);
    check()?;
    let (stdout_bytes, stdout_truncated) = stdout_result?;
    let (stderr_bytes, stderr_truncated) = stderr_result?;
    let stdout = decode_capped_utf8(stdout_bytes, stdout_truncated)?;
    let stderr = decode_capped_utf8(stderr_bytes, stderr_truncated)?;
    Ok((stdout, stderr, stdout_truncated, stderr_truncated))
}

fn exec_outcome(error: ToolError, spawned: bool) -> ToolOutcome {
    if error.code == "cancelled" {
        cancelled(if spawned { "write" } else { "none" })
    } else {
        failure(error, if spawned { "write" } else { "none" })
    }
}

fn exit_code(status: &std::process::ExitStatus) -> i32 {
    use std::os::unix::process::ExitStatusExt;
    status
        .code()
        .or_else(|| status.signal().map(|signal| 128 + signal))
        .unwrap_or(-1)
}

impl Inner {
    pub(super) async fn execute_ssh(
        self: Arc<Self>,
        plan: SftpPlan,
        options: SshReadOnlyExecution,
    ) -> ToolOutcome {
        let effect = plan.effect();
        let cancel = options.cancel.child_token();
        let _cancel_on_drop = cancel.clone().drop_guard();
        let deadline = options.run_not_after.min(
            std::time::Instant::now()
                + Duration::from_secs(if effect == "write" { 120 } else { 10 }),
        );
        let checked_cancel = cancel.clone();
        let authority = options.check;
        let authority_for_sftp = authority.clone();
        let check: CheckRemoteSsh = Arc::new(move || {
            check_start(&checked_cancel, Some(deadline))?;
            authority()?;
            check_start(&checked_cancel, Some(deadline))
        });
        let spawn_phase = Arc::new(Mutex::new(SpawnPhase {
            attempting: false,
            returned: false,
        }));
        let worker_phase = spawn_phase.clone();
        let worker_cancel = cancel.clone();
        let mut worker = tokio::spawn(async move {
            let cancel = worker_cancel;
            // Neither caller cancellation nor a dropped caller future releases
            // the lease, permit, or credential descriptors before actual reap.
            let _workspace = options.workspace;
            let permit = CONNECTIONS
                .get_or_init(|| Arc::new(Semaphore::new(2)))
                .clone();
            let _permit: OwnedSemaphorePermit = tokio::select! { biased;
                _ = cancel.cancelled() => return outcome(err("cancelled"),false,effect),
                _ = tokio::time::sleep_until(Instant::from_std(deadline)) => return outcome(err("timeout"),false,effect),
                acquired = permit.acquire_owned() => match acquired { Ok(p) => p,Err(_) => return outcome(err("ssh_transport_unavailable"),false,effect) },
            };
            if let Err(error) = check() {
                return outcome(error, false, effect);
            }
            // Approval has completed and precise authority has been checked.
            // StartFn remains immediately adjacent to spawn, after capture.
            let capture_connection = plan.connection().clone();
            let capture_check = check.clone();
            // A blocked credential filesystem cannot stall the async caller's
            // timer. The owning worker retains permit/lease until this actual
            // capture finishes; dropping a JoinHandle never aborts its work.
            let files = match tokio::task::spawn_blocking(move || {
                capture(&capture_connection, &capture_check)
            })
            .await
            {
                Ok(Ok(files)) => files,
                Ok(Err(error)) => return outcome(error, false, effect),
                Err(_) => return outcome(err("ssh_capture_worker_lost"), false, effect),
            };
            let mut command = command(plan.connection(), &files, SshMode::Sftp);
            if let Err(error) = check()
                .and_then(|_| (options.start)())
                .and_then(|_| check())
            {
                return outcome(error, false, effect);
            }
            // This tiny phase lock contains no authority callback, durable
            // StartFn, filesystem operation, or spawn. Returning false to the
            // caller closes admission permanently. Crossing this phase is a
            // conservative read effect even if the following spawn fails.
            if let Err(error) = begin_admission(&worker_phase, &cancel, deadline) {
                return outcome(error, false, effect);
            }
            if let Err(error) = check_start(&cancel, Some(deadline)) {
                return outcome(error, false, effect);
            }
            let child = match command.spawn() {
                Ok(child) => child,
                Err(_) => return outcome(err("ssh_spawn_failed"), false, effect),
            };
            let mut owned = match process::OwnedProcess::new(child) {
                Ok(owned) => owned,
                Err(error) => return outcome(error, true, effect),
            };
            let pipes = owned.take_pipes();
            let mut result = match pipes {
                Ok((stdin, stdout, stderr)) => {
                    let errors = drain_stderr(stderr);
                    tokio::pin!(errors);
                    let mut errors_done = false;
                    let mut tick = tokio::time::interval(Duration::from_millis(10));
                    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                    let connected = {
                        let connect = sftp_session::Session::connect_with_authority(
                            stdout,
                            stdin,
                            check.clone(),
                            authority_for_sftp.clone(),
                        );
                        tokio::pin!(connect);
                        loop {
                            if let Err(error) = check() {
                                break Err(error);
                            }
                            tokio::select! { biased;
                                _ = cancel.cancelled() => break Err(err("cancelled")),
                                _ = tokio::time::sleep_until(Instant::from_std(deadline)) => break Err(err("timeout")),
                                result = &mut connect => break result,
                                result = &mut errors, if !errors_done => match result { Ok(()) => errors_done = true, Err(error) => break Err(error) },
                                _ = tick.tick() => {},
                            }
                        }
                    };
                    match connected {
                        Ok(mut session) => {
                            let io_result = {
                                let io = operation(
                                    &plan,
                                    &mut session,
                                    check.clone(),
                                    self.settings.max_file_bytes.min(65536),
                                    self.settings.max_output_bytes.min(65536),
                                );
                                tokio::pin!(io);
                                loop {
                                    if let Err(error) = check() {
                                        break Err(error);
                                    }
                                    tokio::select! { biased;
                                        _ = cancel.cancelled() => break Err(err("cancelled")),
                                        _ = tokio::time::sleep_until(Instant::from_std(deadline)) => break Err(err("timeout")),
                                        result = &mut io => break result,
                                        result = &mut errors, if !errors_done => match result { Ok(()) => errors_done = true, Err(error) => break Err(error) },
                                        _ = tick.tick() => {},
                                    }
                                }
                            };
                            if io_result.is_err() && authority_for_sftp().is_ok() {
                                session.cleanup_pending_temp().await;
                            }
                            io_result
                        }
                        Err(error) => Err(error),
                    }
                }
                Err(error) => Err(error),
            };
            if result.is_ok() {
                loop {
                    if let Err(error) = check() {
                        result = Err(error);
                        break;
                    }
                    match owned.exited() {
                        Ok(true) => break,
                        Ok(false) => {}
                        Err(error) => {
                            result = Err(error);
                            break;
                        }
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }
            let interrupted = result.is_err();
            let finish = owned.finish(interrupted).await;
            // finish is bounded for normal callers. This dedicated worker
            // remains the owner after its timeout, retaining all capabilities.
            let reaped = owned.wait_reaped().await;
            drop(files);
            if let Err(error) = reaped {
                return outcome(error, true, effect);
            }
            let status = match finish {
                Ok(status) => status,
                Err(error) => return outcome(error, true, effect),
            };
            match result {
                Err(error) => outcome(error, true, effect),
                Ok(result) if status.success() => match check() {
                    Ok(()) => ToolOutcome {
                        status: "completed".into(),
                        result,
                        effect: effect.into(),
                        artifacts: Vec::new(),
                    },
                    Err(error) => outcome(error, true, effect),
                },
                Ok(_) => outcome(err("ssh_transport_failed"), true, effect),
            }
        });
        tokio::select! { biased;
            result = &mut worker => match result {
                Ok(result) => result,
                Err(_) => outcome(err("ssh_worker_lost"),stop_admission(&spawn_phase),effect),
            },
            _ = cancel.cancelled() => {
                outcome(err("cancelled"),stop_admission(&spawn_phase),effect)
            },
            _ = tokio::time::sleep_until(Instant::from_std(deadline)) => {
                cancel.cancel();
                outcome(err("timeout"),stop_admission(&spawn_phase),effect)
            },
        }
    }

    pub(super) async fn execute_ssh_exec(
        self: Arc<Self>,
        plan: SshExecPlan,
        options: SshReadOnlyExecution,
    ) -> ToolOutcome {
        let cancel = options.cancel.child_token();
        let _cancel_on_drop = cancel.clone().drop_guard();
        let deadline = options
            .run_not_after
            .min(std::time::Instant::now() + Duration::from_secs(120));
        let checked_cancel = cancel.clone();
        let authority = options.check;
        let check: CheckRemoteSsh = Arc::new(move || {
            check_start(&checked_cancel, Some(deadline))?;
            authority()?;
            check_start(&checked_cancel, Some(deadline))
        });
        let spawn_phase = Arc::new(Mutex::new(SpawnPhase {
            attempting: false,
            returned: false,
        }));
        let worker_phase = spawn_phase.clone();
        let worker_cancel = cancel.clone();
        let mut worker = tokio::spawn(async move {
            let cancel = worker_cancel;
            let _workspace = options.workspace;
            let permit = CONNECTIONS
                .get_or_init(|| Arc::new(Semaphore::new(2)))
                .clone();
            let _permit: OwnedSemaphorePermit = tokio::select! { biased;
                _ = cancel.cancelled() => return exec_outcome(err("cancelled"),false),
                _ = tokio::time::sleep_until(Instant::from_std(deadline)) => return exec_outcome(err("timeout"),false),
                acquired = permit.acquire_owned() => match acquired { Ok(p) => p,Err(_) => return exec_outcome(err("ssh_transport_unavailable"),false) },
            };
            if let Err(error) = check() {
                return exec_outcome(error, false);
            }
            let capture_connection = plan.connection.clone();
            let capture_check = check.clone();
            let files = match tokio::task::spawn_blocking(move || {
                capture(&capture_connection, &capture_check)
            })
            .await
            {
                Ok(Ok(files)) => files,
                Ok(Err(error)) => return exec_outcome(error, false),
                Err(_) => return exec_outcome(err("ssh_capture_worker_lost"), false),
            };
            let mut command = command(&plan.connection, &files, SshMode::Exec(&plan.command));
            if let Err(error) = check()
                .and_then(|_| (options.start)())
                .and_then(|_| check())
            {
                return exec_outcome(error, false);
            }
            if let Err(error) = begin_admission(&worker_phase, &cancel, deadline) {
                return exec_outcome(error, false);
            }
            if let Err(error) = check_start(&cancel, Some(deadline)) {
                return exec_outcome(error, false);
            }
            let child = match command.spawn() {
                Ok(child) => child,
                Err(_) => return exec_outcome(err("ssh_spawn_failed"), false),
            };
            let mut owned = match process::OwnedProcess::new(child) {
                Ok(owned) => owned,
                Err(error) => return exec_outcome(error, true),
            };
            let mut result = match owned.take_pipes() {
                Ok((stdin, stdout, stderr)) => {
                    drop(stdin);
                    let io = exec_operation(stdout, stderr, check.clone(), 48 * 1024, 8 * 1024);
                    tokio::pin!(io);
                    let mut tick = tokio::time::interval(Duration::from_millis(10));
                    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                    loop {
                        if let Err(error) = check() {
                            break Err(error);
                        }
                        tokio::select! { biased;
                            _ = cancel.cancelled() => break Err(err("cancelled")),
                            _ = tokio::time::sleep_until(Instant::from_std(deadline)) => break Err(err("timeout")),
                            result = &mut io => break result,
                            _ = tick.tick() => {},
                        }
                    }
                }
                Err(error) => Err(error),
            };
            if result.is_ok() {
                loop {
                    if let Err(error) = check() {
                        result = Err(error);
                        break;
                    }
                    match owned.exited() {
                        Ok(true) => break,
                        Ok(false) => {}
                        Err(error) => {
                            result = Err(error);
                            break;
                        }
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }
            let interrupted = result.is_err();
            let finish = owned.finish(interrupted).await;
            let reaped = owned.wait_reaped().await;
            drop(files);
            if let Err(error) = reaped {
                return exec_outcome(error, true);
            }
            let status = match finish {
                Ok(status) => status,
                Err(error) => return exec_outcome(error, true),
            };
            match result {
                Err(error) => exec_outcome(error, true),
                Ok((stdout, stderr, stdout_truncated, stderr_truncated)) => match check() {
                    Ok(()) => {
                        let observed_at = chrono::Utc::now().to_rfc3339();
                        match build_exec_result(
                            &plan.source,
                            &plan.command,
                            &observed_at,
                            exit_code(&status),
                            stdout,
                            stderr,
                            stdout_truncated,
                            stderr_truncated,
                        ) {
                            Ok(result) => ToolOutcome {
                                status: "completed".into(),
                                effect: "write".into(),
                                result,
                                artifacts: Vec::new(),
                            },
                            Err(error) => exec_outcome(error, true),
                        }
                    }
                    Err(error) => exec_outcome(error, true),
                },
            }
        });
        tokio::select! { biased;
            result = &mut worker => match result {
                Ok(result) => result,
                Err(_) => exec_outcome(err("ssh_exec_worker_lost"),stop_admission(&spawn_phase)),
            },
            _ = cancel.cancelled() => {
                exec_outcome(err("cancelled"),stop_admission(&spawn_phase))
            },
            _ = tokio::time::sleep_until(Instant::from_std(deadline)) => {
                cancel.cancel();
                exec_outcome(err("timeout"),stop_admission(&spawn_phase))
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ssh_memory_capture_is_sealed_and_private() {
        let file = sealed(b"synthetic-only bytes").expect("memfd");
        assert_eq!(
            std::fs::read(reference(&file)).unwrap(),
            b"synthetic-only bytes"
        );
        assert_eq!(file.metadata().unwrap().mode() & 0o777, 0o600);
        assert!(file.try_clone().unwrap().write_all(b"replace").is_err());
        assert!(file.set_len(0).is_err());
    }
    #[test]
    fn ssh_returning_before_admission_permanently_closes_spawn() {
        let phase = Mutex::new(SpawnPhase {
            attempting: false,
            returned: false,
        });
        assert!(!stop_admission(&phase));
        let token = CancellationToken::new();
        assert_eq!(
            begin_admission(
                &phase,
                &token,
                std::time::Instant::now() + Duration::from_secs(1)
            )
            .unwrap_err()
            .code,
            "cancelled"
        );
        assert!(!phase.lock().unwrap().attempting);
    }
    #[test]
    fn ssh_admitted_phase_reports_conservative_read_effect() {
        let phase = Mutex::new(SpawnPhase {
            attempting: false,
            returned: false,
        });
        let token = CancellationToken::new();
        begin_admission(
            &phase,
            &token,
            std::time::Instant::now() + Duration::from_secs(1),
        )
        .unwrap();
        token.cancel();
        assert!(stop_admission(&phase));
        assert!(
            begin_admission(
                &phase,
                &token,
                std::time::Instant::now() + Duration::from_secs(1)
            )
            .is_err()
        );
    }
}
