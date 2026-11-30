//! Tool command execution: registered scripts, process supervision and bounded output.
use super::*;
use crate::tools::process_observation::{ObservationLease, ScriptObservation};
use workspace_sandbox::{Launch, Scope};

pub(super) struct OwnedProcess {
    child: Child,
    pgid: Pid,
    reaped: bool,
    ownership_lost: bool,
    observation: Option<ObservationLease>,
}
impl OwnedProcess {
    pub(super) fn new(child: Child) -> Result<Self, ToolError> {
        Self::with_observation(child, None)
    }
    fn with_observation(
        child: Child,
        observation: Option<Arc<ScriptObservation>>,
    ) -> Result<Self, ToolError> {
        let observation = observation.map(|slot| slot.bind(&child));
        let pid = child
            .id()
            .ok_or_else(|| err("spawn_identity_unavailable"))?;
        Ok(Self {
            child,
            pgid: Pid::from_raw(pid as i32),
            reaped: false,
            ownership_lost: false,
            observation,
        })
    }
    fn mark_reaped(&mut self) {
        self.reaped = true;
        if let Some(slot) = self.observation.take() {
            slot.reaped();
        }
    }
    fn lose_ownership(&mut self) {
        self.ownership_lost = true;
        if let Some(slot) = self.observation.take() {
            slot.ownership_lost();
        }
    }
    pub(super) fn take_pipes(
        &mut self,
    ) -> Result<
        (
            tokio::process::ChildStdin,
            tokio::process::ChildStdout,
            tokio::process::ChildStderr,
        ),
        ToolError,
    > {
        Ok((
            self.child
                .stdin
                .take()
                .ok_or_else(|| err("pipe_unavailable"))?,
            self.child
                .stdout
                .take()
                .ok_or_else(|| err("pipe_unavailable"))?,
            self.child
                .stderr
                .take()
                .ok_or_else(|| err("pipe_unavailable"))?,
        ))
    }
    pub(super) async fn wait_reaped(&mut self) -> Result<(), ToolError> {
        if self.reaped {
            return Ok(());
        }
        if self.ownership_lost {
            return Err(err("process_ownership_lost"));
        }
        match self.child.wait().await {
            Ok(_) => {
                self.mark_reaped();
                Ok(())
            }
            Err(_) => {
                self.lose_ownership();
                Err(err("process_reap_failed"))
            }
        }
    }
    fn signal(&self, signal: Signal) -> Result<(), ToolError> {
        if self.reaped || self.ownership_lost {
            return Err(err("process_ownership_lost"));
        }
        match killpg(self.pgid, signal) {
            Ok(()) | Err(Errno::ESRCH) => Ok(()),
            Err(_) => Err(err("process_group_signal_failed")),
        }
    }
    pub(super) fn exited(&mut self) -> Result<bool, ToolError> {
        match waitid(
            Id::Pid(self.pgid),
            WaitPidFlag::WEXITED | WaitPidFlag::WNOHANG | WaitPidFlag::WNOWAIT,
        ) {
            Ok(WaitStatus::StillAlive) => Ok(false),
            Ok(WaitStatus::Exited(_, _) | WaitStatus::Signaled(_, _, _)) => Ok(true),
            Ok(_) => Ok(false),
            Err(Errno::EINTR) => Ok(false),
            Err(_) => {
                // Another reaper (or SIGCHLD policy) violates our ownership.
                // Never signal a numeric PID after discovering that fact.
                self.lose_ownership();
                Err(err("process_ownership_lost"))
            }
        }
    }
    pub(super) async fn finish(&mut self, interrupted: bool) -> Result<ExitStatus, ToolError> {
        // Check ownership again before signalling. The embedding application
        // must not independently reap children owned by this module.
        self.exited()?;
        if interrupted {
            self.signal(Signal::SIGTERM)?;
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        self.signal(Signal::SIGKILL)?;
        match tokio::time::timeout(Duration::from_secs(2), self.child.wait()).await {
            Ok(Ok(status)) => {
                self.mark_reaped();
                Ok(status)
            }
            Ok(Err(_)) => {
                self.lose_ownership();
                Err(err("process_reap_failed"))
            }
            Err(_) => Err(err("process_reap_timeout")),
        }
    }
}
impl Drop for OwnedProcess {
    fn drop(&mut self) {
        if !self.reaped && !self.ownership_lost {
            // Also covers a caller dropping its execute future. Tokio's
            // orphan queue then owns the child's eventual reaping.
            if self.exited().is_ok() {
                let _ = self.signal(Signal::SIGKILL);
                if let Some(slot) = self.observation.take() {
                    slot.released();
                }
            }
        }
    }
}
struct ProcessResult {
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    exit_code: Option<i32>,
    business_success: bool,
    code: Option<&'static str>,
    reaped: bool,
    bash_started: bool,
}
impl ProcessResult {
    fn outcome_code(&self, scope: Option<Scope>) -> Option<&'static str> {
        const UNCONFIRMED: &str = "workspace_sandbox_execution_unconfirmed";
        self.code.or_else(|| match scope {
            Some(scope) if scope.bash() && !self.bash_started => Some(UNCONFIRMED),
            // Bubblewrap flattens a signaled target to 128 + signal.
            // Even a startup receipt cannot disambiguate those values
            // (Linux signals 1..=64) from an intentional Bash exit.
            Some(scope) if scope.bash() && matches!(self.exit_code, None | Some(129..=192)) => {
                Some("workspace_sandbox_exit_status_ambiguous")
            }
            Some(scope) if scope.bash() => None,
            None => None,
            // Legacy scopes do not carry a target startup receipt.
            Some(_) => (!self.business_success).then_some(UNCONFIRMED),
        })
    }
}

enum ProcessFailure {
    BeforeSpawn(ToolError),
    AfterSpawn(ToolError),
}
impl From<ToolError> for ProcessFailure {
    fn from(error: ToolError) -> Self {
        Self::AfterSpawn(error)
    }
}

pub(super) struct CommandExecutionOptions {
    pub(super) start: StartFn,
    pub(super) not_after: Option<std::time::Instant>,
    pub(super) revoked: Option<Arc<AtomicBool>>,
    pub(super) background: Option<(OutputFn, Arc<ProcessTracker>)>,
}

struct ProcessLimits<'a> {
    cancel: &'a CancellationToken,
    deadline: Instant,
    remaining: usize,
    revoked: Option<Arc<AtomicBool>>,
    output: &'a mut Option<OutputFn>,
    observation: Option<Arc<ScriptObservation>>,
}
async fn run_process(
    prepare: impl std::future::Future<Output = Result<Launch, ToolError>> + Send,
    limits: ProcessLimits<'_>,
    start: Option<StartFn>,
    pre_spawn: impl FnOnce() -> Result<(), ToolError> + Send,
    #[cfg(test)] hook_context: (Option<&SpawnHook>, usize),
) -> Result<ProcessResult, ProcessFailure> {
    let ProcessLimits {
        cancel,
        deadline,
        remaining,
        revoked,
        output,
        observation,
    } = limits;
    #[cfg(test)]
    let (hook, ordinal) = hook_context;
    #[cfg(test)]
    before_test_spawn(hook, ordinal);
    check_command_start(cancel, deadline, revoked.as_deref())
        .map_err(ProcessFailure::BeforeSpawn)?;
    let Launch {
        mut command,
        bash_receipt,
    } = prepare.await.map_err(ProcessFailure::BeforeSpawn)?;
    check_command_start(cancel, deadline, revoked.as_deref())
        .map_err(ProcessFailure::BeforeSpawn)?;
    if let Some(admit) = start {
        admit().map_err(ProcessFailure::BeforeSpawn)?;
    }
    // No await or queue here: an outer timer need not have been polled.
    // Admission may itself take time or revoke the shared flag. Every child,
    // including B and later children with no StartFn, reloads immediately here.
    check_command_start(cancel, deadline, revoked.as_deref())
        .map_err(ProcessFailure::BeforeSpawn)?;
    pre_spawn().map_err(ProcessFailure::BeforeSpawn)?;
    check_command_start(cancel, deadline, revoked.as_deref())
        .map_err(ProcessFailure::BeforeSpawn)?;
    let child = command.spawn();
    drop(command); // Release any parent-side sandbox mount handles after the spawn attempt.
    let child = child.map_err(|_| ProcessFailure::BeforeSpawn(err("spawn_failed")))?;
    let mut owned = OwnedProcess::with_observation(child, observation)?;
    #[cfg(test)]
    record_test_spawn(hook, ordinal);
    let mut stdout = owned
        .child
        .stdout
        .take()
        .ok_or_else(|| err("pipe_unavailable"))?;
    let mut stderr = owned
        .child
        .stderr
        .take()
        .ok_or_else(|| err("pipe_unavailable"))?;
    let mut out = Vec::new();
    let mut error = Vec::new();
    let (mut out_done, mut err_done) = (false, false);
    let mut out_buf = [0u8; 8192];
    let mut err_buf = [0u8; 8192];
    let mut tick = tokio::time::interval(Duration::from_millis(10));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut code = None;
    loop {
        if cancel.is_cancelled() {
            code = Some("cancelled");
            break;
        }
        if Instant::now() >= deadline {
            code = Some("timeout");
            break;
        }
        let exited = match owned.exited() {
            Ok(v) => v,
            Err(e) => {
                code = Some(e.code);
                break;
            }
        };
        if exited && out_done && err_done {
            break;
        }
        let read = tokio::select! {
            _ = cancel.cancelled() => { code = Some("cancelled"); break; },
            _ = tokio::time::sleep_until(deadline) => { code = Some("timeout"); break; },
            n = stdout.read(&mut out_buf), if !out_done => Some((true, n)),
            n = stderr.read(&mut err_buf), if !err_done => Some((false, n)),
            _ = tick.tick() => None,
        };
        if let Some((is_stdout, read)) = read {
            match read {
                Ok(0) => {
                    if is_stdout {
                        out_done = true;
                    } else {
                        err_done = true;
                    }
                }
                Ok(n) => {
                    let available = remaining.saturating_sub(out.len() + error.len());
                    let keep = n.min(available);
                    if keep > 0 {
                        if let Some(sink) = output.as_mut() {
                            let bytes = if is_stdout {
                                &out_buf[..keep]
                            } else {
                                &err_buf[..keep]
                            };
                            if let Err(error) = sink(is_stdout, bytes) {
                                code = Some(error.code);
                                break;
                            }
                        }
                        if is_stdout {
                            out.extend_from_slice(&out_buf[..keep]);
                        } else {
                            error.extend_from_slice(&err_buf[..keep]);
                        }
                    }
                    if keep != n {
                        code = Some("output_limit_exceeded");
                        break;
                    }
                }
                Err(_) => {
                    code = Some("pipe_read_failed");
                    break;
                }
            }
        }
    }
    let status = owned.finish(code.is_some()).await;
    let reaped = status.is_ok();
    let (exit_code, business_success) = match status {
        Ok(s) => (s.code(), s.success()),
        Err(e) => {
            code = Some(e.code);
            (None, false)
        }
    };
    Ok(ProcessResult {
        stdout: out,
        stderr: error,
        exit_code,
        business_success,
        code,
        reaped,
        bash_started: code.is_none() && bash_receipt.is_some_and(|receipt| receipt.confirmed()),
    })
}
fn stream_result(
    bytes: Vec<u8>,
    preview_limit: usize,
    complete: bool,
    artifacts: &mut Vec<Artifact>,
) -> Value {
    let digest = hash(&bytes);
    let len = bytes.len();
    let valid = std::str::from_utf8(&bytes).is_ok();
    let text = String::from_utf8_lossy(&bytes);
    let preview = preview_text(&text, preview_limit);
    let mut value = json!({"preview":preview,"bytes":len,"sha256":digest,
            "complete":complete,"preview_truncated":preview.len()!=text.len(),"encoding":if valid {"utf-8"} else {"lossy-utf-8"}});
    if len > preview_limit || !valid || preview.len() != text.len() {
        let asset = artifact(
            bytes,
            if valid {
                "text/plain; charset=utf-8"
            } else {
                "application/octet-stream"
            },
        );
        value["artifact"] =
            json!({"sha256":asset.sha256,"bytes":asset.bytes.len(),"media_type":asset.media_type});
        artifacts.push(asset);
    }
    value
}
fn not_started_rows(first: usize, total: usize, code: &str) -> Vec<Value> {
    (first..total)
        .map(|ordinal| json!({"ordinal":ordinal,"status":"not_started","code":code}))
        .collect()
}
pub(super) fn command_not_started(
    error: ToolError,
    results: Vec<Value>,
    artifacts: Vec<Artifact>,
    ordinal: usize,
    total: usize,
) -> ToolOutcome {
    let not_started = not_started_rows(ordinal, total, error.code);
    ToolOutcome {
        status: if error.code == "cancelled" {
            "cancelled"
        } else {
            "failed"
        }
        .into(),
        // All earlier scripts reached a confirmed successful completion.
        // Refusing a later spawn cannot erase those effects.
        effect: if results.is_empty() {
            "none"
        } else {
            "confirmed"
        }
        .into(),
        artifacts,
        result: json!({"code":error.code,"format_error":error.format_error,
                "business_success":false,"scripts":results,"not_started":not_started,
                "output_complete":true}),
    }
}

impl Inner {
    fn verify_script(&self, script: &Script) -> Result<(), ToolError> {
        self.check_handle_location(self.root.as_raw_fd(), Path::new("."))?;
        let m = std::fs::metadata(&script.spec.program).map_err(|_| err("executor_unavailable"))?;
        if (m.dev(), m.ino()) != script.program_id
            || (
                m.len(),
                m.mode(),
                m.mtime(),
                m.mtime_nsec(),
                m.ctime(),
                m.ctime_nsec(),
            ) != script.program_stamp
            || !m.is_file()
            || m.mode() & 0o111 == 0
            || std::fs::canonicalize(&script.spec.program)
                .map_err(|_| err("executor_unavailable"))?
                != script.program_path
        {
            return Err(err("executor_changed"));
        }
        self.verify_directory(&script.cwd)?;
        Ok(())
    }
    async fn prepare_command(
        self: &Arc<Self>,
        script: &Script,
        cancel: &CancellationToken,
        deadline: Instant,
        revoked: Option<Arc<AtomicBool>>,
    ) -> Result<Launch, ToolError> {
        self.verify_script(script)?;
        let mut launch = if let Some(scope) = script.sandbox_scope {
            workspace_sandbox::prepare_launch(self, script, scope, cancel, deadline, revoked)
                .await?
        } else {
            let mut command = Command::new(&script.spec.program);
            command.args(&script.args).env_clear().envs(&script.env);
            // Keep the cwd capability alive until the child finishes. This
            // selects a working directory, not a security boundary.
            command.current_dir(format!("/proc/self/fd/{}", script.cwd.dir.as_raw_fd()));
            Launch {
                command,
                bash_receipt: None,
            }
        };
        launch
            .command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // Our guard signals only while ownership is established. Tokio still
        // queues dropped children for reaping, but must not blindly kill a
        // numeric PID after an externally detected ownership loss.
        launch.command.process_group(0).kill_on_drop(false);
        Ok(launch)
    }
    pub(super) async fn commands(
        self: Arc<Self>,
        scripts: Vec<Script>,
        timeout_ms: u64,
        cancel: CancellationToken,
        options: CommandExecutionOptions,
    ) -> ToolOutcome {
        let CommandExecutionOptions {
            start,
            not_after,
            revoked,
            background,
        } = options;
        let (mut output, observer) = background.unzip();
        let tool_deadline = Instant::now() + Duration::from_millis(timeout_ms);
        let deadline = not_after
            .map(Instant::from_std)
            .map_or(tool_deadline, |turn_deadline| {
                tool_deadline.min(turn_deadline)
            });
        let mut start = Some(start);
        let mut results = Vec::new();
        let mut artifacts = Vec::new();
        let mut remaining = self.settings.max_output_bytes;
        let total = scripts.len();
        for (ordinal, script) in scripts.into_iter().enumerate() {
            if let Err(e) = check_command_start(&cancel, deadline, revoked.as_deref()) {
                return command_not_started(e, results, artifacts, ordinal, total);
            }
            let item_deadline =
                deadline.min(Instant::now() + Duration::from_millis(script.timeout_ms));
            let p = match run_process(
                self.prepare_command(&script, &cancel, item_deadline, revoked.clone()),
                ProcessLimits {
                    cancel: &cancel,
                    deadline: item_deadline,
                    remaining,
                    revoked: revoked.clone(),
                    output: &mut output,
                    observation: observer
                        .as_ref()
                        .and_then(|tracker| tracker.script(ordinal)),
                },
                start.take(),
                || self.verify_script(&script),
                #[cfg(test)]
                (self.spawn_hook.as_deref(), ordinal),
            )
            .await
            {
                Ok(p) => p,
                Err(ProcessFailure::BeforeSpawn(e)) => {
                    return command_not_started(e, results, artifacts, ordinal, total);
                }
                Err(ProcessFailure::AfterSpawn(e)) => {
                    return ToolOutcome {
                        status: "unknown".into(),
                        effect: "unknown".into(),
                        artifacts,
                        result: json!({"code":e.code,"format_error":false,"business_success":false,"scripts":results,
                                "not_started":not_started_rows(ordinal+1,total,e.code)}),
                    };
                }
            };
            remaining -= p.stdout.len() + p.stderr.len();
            let code = p.outcome_code(script.sandbox_scope);
            let complete = code.is_none();
            let stdout = stream_result(
                p.stdout,
                self.settings.preview_bytes,
                complete,
                &mut artifacts,
            );
            let stderr = stream_result(
                p.stderr,
                self.settings.preview_bytes,
                complete,
                &mut artifacts,
            );
            results.push(json!({"ordinal":ordinal,"exit_code":p.exit_code,"business_success":p.business_success && complete,
                    "execution_boundary":script.execution_boundary(),
                    "stdout":stdout,"stderr":stderr,"reaped":p.reaped,"code":code}));
            if let Some(code) = code {
                return ToolOutcome {
                    status: if code == "cancelled" && p.reaped {
                        "cancelled"
                    } else {
                        "unknown"
                    }
                    .into(),
                    effect: "unknown".into(),
                    artifacts,
                    result: json!({"code":code,"format_error":false,"business_success":false,"scripts":results,"not_started":not_started_rows(ordinal+1,total,code),"output_complete":false}),
                };
            }
            if !p.business_success {
                return ToolOutcome {
                    status: "completed".into(),
                    effect: "confirmed".into(),
                    artifacts,
                    result: json!({"business_success":false,"scripts":results,"not_started":not_started_rows(ordinal+1,total,"previous_business_failure"),"output_complete":true}),
                };
            }
        }
        ToolOutcome {
            status: "completed".into(),
            effect: "confirmed".into(),
            artifacts,
            result: json!({"business_success":true,"scripts":results,"output_complete":true}),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn process_observation_invalidates_on_foreign_reap_and_supervisor_release() {
        for lost in [true, false] {
            let tracker = ProcessTracker::new();
            tracker.prepare_scripts(1);
            let child = Command::new("/bin/sh")
                .args(["-c", "exit 0"])
                .process_group(0)
                .spawn()
                .unwrap();
            let mut owned = OwnedProcess::with_observation(child, tracker.script(0)).unwrap();
            let pid = owned.pgid;
            if lost {
                // Simulate a different reaper removing this test-owned child.
                owned.child.wait().await.unwrap();
                assert_eq!(owned.exited().unwrap_err().code, "process_ownership_lost");
            } else {
                waitid(Id::Pid(pid), WaitPidFlag::WEXITED | WaitPidFlag::WNOWAIT).unwrap();
            }
            drop(owned);
            if !lost {
                // Drain if Tokio's orphan queue hasn't already consumed the zombie.
                assert!(matches!(
                    nix::sys::wait::waitpid(pid, None),
                    Ok(WaitStatus::Exited(_, 0)) | Err(Errno::ECHILD)
                ));
            }
            let inspection = tracker.inspect();
            assert_eq!(inspection["processes"][0]["state"], "unverifiable");
            assert_eq!(
                inspection["processes"][0]["reason"],
                if lost {
                    "process_ownership_lost"
                } else {
                    "supervisor_released"
                }
            );
            assert_eq!(inspection["group_state"], "unverifiable");
        }
    }

    #[tokio::test]
    async fn process_observation_survives_unknown_execution_and_excludes_unspawned_script() {
        let root = tempfile::tempdir().unwrap();
        let mut settings = ToolSettings::default();
        settings.executors.insert(
            "test-sh".into(),
            ExecutorSpec {
                program: "/bin/sh".into(),
                env_allowlist: vec![],
            },
        );
        let host = ToolHost::new(root.path(), settings).unwrap();
        let plan = host
            .prepare(
                Uuid::new_v4(),
                "command.execute",
                json!({"scripts":[
            {"executor":"test-sh","args":["-c","printf ready; exec /bin/sleep 3"]},
            {"executor":"test-sh","args":["-c","exit 0"]}]}),
            )
            .unwrap();
        let tracker = Arc::new(ProcessTracker::new());
        let on_output = tracker.clone();
        let outcome = host
            .execute_background_observed(
                plan,
                CancellationToken::new(),
                Box::new(|| Ok(())),
                Arc::new(AtomicBool::new(false)),
                Box::new(move |_, _| {
                    assert_eq!(on_output.inspect()["processes"][0]["state"], "alive");
                    Err(err("output_persistence_failed"))
                }),
                tracker.clone(),
            )
            .await;
        assert_eq!(outcome.effect, "unknown");
        assert_eq!(outcome.result["code"], "output_persistence_failed");
        let v = tracker.inspect();
        assert_eq!(v["processes"][0]["state"], "exited");
        assert_eq!(v["processes"][1]["reason"], "no_spawn_observed");
        assert_eq!(v["group_state"], "unverifiable");
    }

    #[tokio::test]
    async fn workspace_sandbox_unconfirmed_nonzero_is_not_a_business_failure() {
        let mut launcher = Command::new("/usr/bin/false");
        launcher
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0);
        let result = run_process(
            async {
                Ok(Launch {
                    command: launcher,
                    bash_receipt: None,
                })
            },
            ProcessLimits {
                cancel: &CancellationToken::new(),
                deadline: Instant::now() + Duration::from_secs(2),
                remaining: 1024,
                revoked: None,
                output: &mut None,
                observation: None,
            },
            None,
            || Ok(()),
            (None, 0),
        )
        .await
        .unwrap_or_else(|_| panic!("synthetic launcher was not supervised"));
        assert!(result.reaped);
        assert_eq!(result.exit_code, Some(1));
        assert_eq!(result.outcome_code(None), None);
        for scope in [
            Scope::ReadOnlyView,
            Scope::ReadOnlyWorkspace,
            Scope::BashWorkspace,
            Scope::BashWorkingDirectory,
        ] {
            assert_eq!(
                result.outcome_code(Some(scope)),
                Some("workspace_sandbox_execution_unconfirmed")
            );
        }
    }
}
