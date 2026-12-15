//! Core process spawning, process-group shutdown and parent-death cleanup.

use std::fmt;
use std::fs::{File, OpenOptions};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use nix::errno::Errno;
use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;

use crate::ingress::build_ingress_json;
use crate::token::SecretToken;
use crate::{Error, Result, ensure_private_dir};

/// Extra CLI flags passed when launching the bundled Core binary.
///
/// `--no-ingress-overlay` keeps a previously saved browser-mode
/// `ingress-settings.json` from hijacking the shell's loopback port/token.
pub const DESKTOP_CORE_ARGS: [&str; 1] = ["--no-ingress-overlay"];

/// Build the CLI argument list passed to the bundled Core process.
pub fn build_core_args(config_path: Option<&std::path::Path>) -> Vec<std::ffi::OsString> {
    let mut args: Vec<std::ffi::OsString> = DESKTOP_CORE_ARGS
        .iter()
        .map(std::ffi::OsString::from)
        .collect();
    if let Some(config_path) = config_path {
        args.push(std::ffi::OsString::from("--config"));
        args.push(config_path.as_os_str().to_owned());
    }
    args
}

pub struct CoreSpec<'a> {
    pub executable: PathBuf,
    pub args: Vec<std::ffi::OsString>,
    pub data_dir: PathBuf,
    pub current_dir: PathBuf,
    pub port: u16,
    pub idle_timeout_seconds: u64,
    pub token: &'a SecretToken,
}

impl fmt::Debug for CoreSpec<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CoreSpec")
            .field("executable", &self.executable)
            .field("args", &self.args)
            .field("data_dir", &self.data_dir)
            .field("current_dir", &self.current_dir)
            .field("port", &self.port)
            .field("idle_timeout_seconds", &self.idle_timeout_seconds)
            .field("token", &"<redacted>")
            .finish()
    }
}

pub struct CoreProcess {
    child: Child,
    process_group: i32,
    executable: PathBuf,
    group_terminated: bool,
}

impl fmt::Debug for CoreProcess {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CoreProcess")
            .field("pid", &self.child.id())
            .field("process_group", &self.process_group)
            .field("executable", &self.executable)
            .finish()
    }
}

impl CoreProcess {
    pub fn spawn(spec: CoreSpec<'_>) -> Result<Self> {
        ensure_private_dir(&spec.data_dir)?;
        let stdout = core_log(&spec.data_dir, "core.stdout.log")?;
        let stderr = core_log(&spec.data_dir, "core.stderr.log")?;
        let ingress = build_ingress_json(spec.port, spec.idle_timeout_seconds);
        let mut command = Command::new(&spec.executable);
        command
            .args(&spec.args)
            .current_dir(&spec.current_dir)
            .env("PA_DATA_DIR", &spec.data_dir)
            .env("PA_DEBUG_UI_TOKEN", spec.token.expose())
            .env("PA_INGRESS_CONFIG_JSON", ingress)
            .stdin(Stdio::null())
            .stdout(Stdio::from(stdout))
            .stderr(Stdio::from(stderr))
            // A dedicated process group lets shutdown cover workspace workers
            // and plugin children, not just the Core process itself.
            .process_group(0);
        let parent = std::process::id() as libc::pid_t;
        // SAFETY: the closure only performs async-signal-safe libc calls. If
        // the parent dies between fork and prctl, getppid() detects the change
        // and the child exits instead of surviving as an orphan.
        unsafe {
            command.pre_exec(move || {
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM as libc::c_ulong) == -1 {
                    return Err(std::io::Error::from_raw_os_error(*libc::__errno_location()));
                }
                if libc::getppid() != parent {
                    libc::_exit(0);
                }
                Ok(())
            });
        }
        let child = command.spawn().map_err(|error| {
            Error::Process(format!(
                "cannot start {}: {error}",
                spec.executable.display()
            ))
        })?;
        let process_group = child.id() as i32;
        Ok(Self {
            child,
            process_group,
            executable: spec.executable,
            group_terminated: false,
        })
    }

    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    pub fn try_wait(&mut self) -> Result<Option<ExitStatus>> {
        self.child.try_wait().map_err(|error| {
            Error::Process(format!(
                "cannot poll {}: {error}",
                self.executable.display()
            ))
        })
    }

    fn signal_group(&self, signal: Signal) -> Result<()> {
        match kill(Pid::from_raw(-self.process_group), signal) {
            Ok(()) | Err(Errno::ESRCH) => Ok(()),
            Err(error) => Err(Error::Process(format!(
                "cannot send {signal} to process group {}: {error}",
                self.process_group
            ))),
        }
    }

    fn group_alive(&self) -> bool {
        matches!(
            kill(Pid::from_raw(-self.process_group), None),
            Ok(()) | Err(Errno::EPERM)
        )
    }

    fn terminate_remaining_group(&mut self, grace: Duration) -> Result<()> {
        if self.group_terminated {
            return Ok(());
        }
        if !self.group_alive() {
            self.group_terminated = true;
            return Ok(());
        }
        self.signal_group(Signal::SIGTERM)?;
        let deadline = Instant::now() + grace;
        while self.group_alive() {
            if Instant::now() >= deadline {
                self.signal_group(Signal::SIGKILL)?;
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        self.group_terminated = true;
        Ok(())
    }

    /// Terminate Core and its entire process group, returning the final exit
    /// status. Core receives SIGTERM first and gets `grace` to finish its own
    /// cancellation and worker reaping; survivors get SIGKILL even if the
    /// leader process already exited.
    pub fn shutdown(&mut self, grace: Duration) -> Result<ExitStatus> {
        if let Some(status) = self.try_wait()? {
            self.terminate_remaining_group(grace)?;
            return Ok(status);
        }
        self.signal_group(Signal::SIGTERM)?;
        let deadline = Instant::now() + grace;
        loop {
            if let Some(status) = self.try_wait()? {
                let remaining = deadline.saturating_duration_since(Instant::now());
                self.terminate_remaining_group(remaining)?;
                return Ok(status);
            }
            if Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        self.signal_group(Signal::SIGKILL)?;
        let status = self.child.wait().map_err(|error| {
            Error::Process(format!(
                "cannot reap {}: {error}",
                self.executable.display()
            ))
        })?;
        self.group_terminated = true;
        Ok(status)
    }
}

impl Drop for CoreProcess {
    fn drop(&mut self) {
        if !self.group_terminated {
            let _ = self.signal_group(Signal::SIGKILL);
            if matches!(self.child.try_wait(), Ok(None)) {
                let _ = self.child.wait();
            }
            self.group_terminated = true;
        }
    }
}

fn core_log(data_dir: &std::path::Path, name: &str) -> Result<File> {
    let path = data_dir.join(name);
    OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(&path)
        .map_err(|error| Error::Process(format!("cannot open {}: {error}", path.display())))
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::time::Duration;

    use super::*;

    fn test_spec<'a>(token: &'a SecretToken, data_dir: &std::path::Path) -> CoreSpec<'a> {
        CoreSpec {
            executable: PathBuf::from("/bin/sh"),
            args: Vec::new(),
            data_dir: data_dir.to_path_buf(),
            current_dir: data_dir.to_path_buf(),
            port: 45123,
            idle_timeout_seconds: 60,
            token,
        }
    }

    #[test]
    fn spec_debug_never_prints_the_token() {
        let token = SecretToken::from_value("b".repeat(32)).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let rendered = format!("{:?}", test_spec(&token, dir.path()));
        assert!(rendered.contains("<redacted>"));
        assert!(!rendered.contains(&"b".repeat(32)));
    }

    #[test]
    fn shutdown_terminates_a_cooperative_process() {
        let dir = tempfile::tempdir().unwrap();
        let token = SecretToken::from_value("c".repeat(32)).unwrap();
        let ready = dir.path().join("ready");
        let mut spec = test_spec(&token, dir.path());
        spec.args = vec![
            "-c".into(),
            "trap 'exit 0' TERM; echo ready > \"$1\"; while :; do sleep 0.05; done".into(),
            "sh".into(),
            ready.clone().into_os_string(),
        ];
        let mut process = CoreProcess::spawn(spec).unwrap();
        for _ in 0..100 {
            if ready.exists() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(ready.exists(), "shell did not install its TERM trap");
        assert!(process.try_wait().unwrap().is_none());
        let status = process.shutdown(Duration::from_secs(2)).unwrap();
        assert!(
            status.success(),
            "SIGTERM path should exit cleanly: {status}"
        );
    }

    #[test]
    fn forced_shutdown_reaps_an_unkillable_signal_handler() {
        let dir = tempfile::tempdir().unwrap();
        let token = SecretToken::from_value("e".repeat(32)).unwrap();
        let mut spec = test_spec(&token, dir.path());
        spec.args = vec![
            "-c".into(),
            "trap '' TERM; while :; do sleep 0.05; done".into(),
        ];
        let mut process = CoreProcess::spawn(spec).unwrap();
        let started = std::time::Instant::now();
        let status = process.shutdown(Duration::from_millis(100)).unwrap();
        assert!(
            !status.success(),
            "SIGKILL should not look successful: {status}"
        );
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn shutdown_terminates_the_process_group() {
        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("worker.pid");
        let token = SecretToken::from_value("d".repeat(32)).unwrap();
        let mut spec = test_spec(&token, dir.path());
        spec.args = vec![
            "-c".into(),
            "sleep 100 & echo $! > \"$1\"; wait".into(),
            "sh".into(),
            pidfile.clone().into_os_string(),
        ];
        let mut process = CoreProcess::spawn(spec).unwrap();
        let mut worker = None;
        for _ in 0..100 {
            if let Ok(text) = fs::read_to_string(&pidfile)
                && let Ok(pid) = text.trim().parse::<u32>()
            {
                worker = Some(pid);
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let worker = worker.expect("worker pid was not written");
        process.shutdown(Duration::from_secs(2)).unwrap();
        for _ in 0..100 {
            if !std::path::Path::new(&format!("/proc/{worker}")).exists() {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("worker {worker} survived process-group shutdown");
    }

    #[test]
    fn spawn_injects_the_desktop_core_contract() {
        let dir = tempfile::tempdir().unwrap();
        let output = dir.path().join("env.txt");
        let token = SecretToken::from_value("a".repeat(64)).unwrap();
        let mut spec = test_spec(&token, dir.path());
        spec.port = 45678;
        spec.args = vec![
            "-c".into(),
            "printf '%s\\n%s\\n%s\\n' \"$PA_DATA_DIR\" \"$PA_DEBUG_UI_TOKEN\" \"$PA_INGRESS_CONFIG_JSON\" > \"$1\"".into(),
            "sh".into(),
            output.clone().into_os_string(),
        ];
        let mut process = CoreProcess::spawn(spec).unwrap();
        for _ in 0..100 {
            if output
                .metadata()
                .map(|meta| meta.len() > 0)
                .unwrap_or(false)
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let _ = process.shutdown(Duration::from_secs(1)).unwrap();
        let text = fs::read_to_string(&output).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines[0], dir.path().display().to_string());
        assert_eq!(lines[1], token.expose());
        assert_eq!(lines[2], crate::ingress::build_ingress_json(45678, 60));
    }

    #[test]
    fn process_logs_are_private() {
        let dir = tempfile::tempdir().unwrap();
        let token = SecretToken::from_value("f".repeat(32)).unwrap();
        let mut spec = test_spec(&token, dir.path());
        spec.args = vec!["-c".into(), "exit 0".into()];
        let mut process = CoreProcess::spawn(spec).unwrap();
        let _ = process.shutdown(Duration::from_secs(1)).unwrap();
        for name in ["core.stdout.log", "core.stderr.log"] {
            let mode = fs::metadata(dir.path().join(name))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600, "{name}");
        }
    }

    #[test]
    fn shutdown_reaps_orphans_after_leader_exits() {
        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("orphan.pid");
        let token = SecretToken::from_value("g".repeat(32)).unwrap();
        let mut spec = test_spec(&token, dir.path());
        spec.args = vec![
            "-c".into(),
            "sleep 100 & echo $! > \"$1\"; exit 1".into(),
            "sh".into(),
            pidfile.clone().into_os_string(),
        ];
        let mut process = CoreProcess::spawn(spec).unwrap();
        let mut orphan = None;
        let mut leader_exited = false;
        for _ in 0..100 {
            if orphan.is_none()
                && let Ok(text) = fs::read_to_string(&pidfile)
                && let Ok(pid) = text.trim().parse::<u32>()
            {
                orphan = Some(pid);
            }
            if !leader_exited && process.try_wait().unwrap().is_some() {
                leader_exited = true;
            }
            if orphan.is_some() && leader_exited {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let orphan = orphan.expect("orphan pid was not written");
        assert!(leader_exited, "leader process did not exit");
        assert!(
            std::path::Path::new(&format!("/proc/{orphan}")).exists(),
            "orphan should still be alive before shutdown"
        );
        let status = process.shutdown(Duration::from_secs(2)).unwrap();
        assert!(!status.success());
        for _ in 0..100 {
            if !std::path::Path::new(&format!("/proc/{orphan}")).exists() {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("orphan {orphan} survived post-exit process-group shutdown");
    }

    #[test]
    fn build_core_args_forwards_optional_config_path() {
        assert_eq!(
            build_core_args(None),
            vec![std::ffi::OsString::from("--no-ingress-overlay")]
        );
        assert_eq!(
            build_core_args(Some(std::path::Path::new("/etc/pa/local.toml"))),
            vec![
                std::ffi::OsString::from("--no-ingress-overlay"),
                std::ffi::OsString::from("--config"),
                std::ffi::OsString::from("/etc/pa/local.toml"),
            ]
        );
    }
}
