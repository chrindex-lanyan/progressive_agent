//! Core process spawning, process-group shutdown and parent-death cleanup.

use std::fmt;
use std::fs::{File, OpenOptions};
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
#[cfg(unix)]
use std::os::unix::process::CommandExt;
#[cfg(windows)]
use std::os::windows::io::AsRawHandle;
#[cfg(windows)]
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

#[cfg(windows)]
const DROP_WAIT_TIMEOUT: Duration = Duration::from_secs(2);

#[cfg(unix)]
use nix::errno::Errno;
#[cfg(unix)]
use nix::sys::signal::{Signal, kill};
#[cfg(unix)]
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
    #[cfg(target_os = "linux")]
    pub desktop_graphics_env: &'a [&'a str],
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

#[cfg(windows)]
struct WindowsJob {
    handle: windows_sys::Win32::Foundation::HANDLE,
}

#[cfg(windows)]
// SAFETY: A Win32 Job Object handle is process-wide kernel state synchronized by the OS.
unsafe impl Send for WindowsJob {}
#[cfg(windows)]
// SAFETY: A Win32 Job Object handle is process-wide kernel state synchronized by the OS.
unsafe impl Sync for WindowsJob {}

#[cfg(windows)]
impl WindowsJob {
    fn new() -> std::io::Result<Self> {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::JobObjects::{
            CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
            SetInformationJobObject,
        };

        // SAFETY: Null security attributes and null name create an anonymous Job Object.
        let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        if handle.is_null() {
            return Err(std::io::Error::last_os_error());
        }
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        // SAFETY: `handle` is valid and `info` matches `JobObjectExtendedLimitInformation`.
        let ok = unsafe {
            SetInformationJobObject(
                handle,
                JobObjectExtendedLimitInformation,
                (&raw const info).cast(),
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        };
        if ok == 0 {
            let err = std::io::Error::last_os_error();
            // SAFETY: `handle` is valid and not yet wrapped in `Self`.
            unsafe {
                CloseHandle(handle);
            }
            return Err(err);
        }
        Ok(Self { handle })
    }

    fn assign_raw_handle(
        &self,
        process_handle: windows_sys::Win32::Foundation::HANDLE,
    ) -> std::io::Result<()> {
        use windows_sys::Win32::System::JobObjects::AssignProcessToJobObject;
        // SAFETY: Both handles are valid kernel handles owned by this process.
        let ok = unsafe { AssignProcessToJobObject(self.handle, process_handle) };
        if ok == 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }

    fn terminate(&self, exit_code: u32) {
        use windows_sys::Win32::System::JobObjects::TerminateJobObject;
        // SAFETY: `self.handle` is a valid Job Object handle until `Drop`.
        let _ = unsafe { TerminateJobObject(self.handle, exit_code) };
    }
}

#[cfg(windows)]
impl Drop for WindowsJob {
    fn drop(&mut self) {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::JobObjects::TerminateJobObject;
        // SAFETY: Terminate all remaining processes in the tree before closing the Job handle.
        unsafe {
            TerminateJobObject(self.handle, 1);
            CloseHandle(self.handle);
        }
    }
}

#[cfg(windows)]
fn bind_windows_job(
    mut child: Child,
    job: WindowsJob,
    executable: &std::path::Path,
) -> Result<(Child, Option<WindowsJob>)> {
    if let Err(error) = job.assign_raw_handle(child.as_raw_handle() as _) {
        // If Core exited immediately (e.g. invalid config or lock conflict) before
        // `AssignProcessToJobObject` ran, Windows returns `ERROR_ACCESS_DENIED`
        // (`STATUS_PROCESS_IS_TERMINATING`). Return the child so `wait_ready`
        // observes its exit status and inspects `core.stderr.log` instead of
        // masking the root cause with a misleading Job Object error.
        if matches!(child.try_wait(), Ok(Some(_))) {
            return Ok((child, None));
        }
        let _ = child.kill();
        let _ = child.wait();
        return Err(Error::Process(format!(
            "cannot assign {} to Windows Job Object (AssignProcessToJobObject): {error}",
            executable.display()
        )));
    }
    Ok((child, Some(job)))
}

pub struct CoreProcess {
    child: Child,
    #[cfg(unix)]
    process_group: i32,
    #[cfg(windows)]
    job: Option<WindowsJob>,
    #[cfg(windows)]
    shutdown_pipe: Option<std::process::ChildStdin>,
    executable: PathBuf,
    group_terminated: bool,
}

impl fmt::Debug for CoreProcess {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut s = formatter.debug_struct("CoreProcess");
        s.field("pid", &self.child.id());
        #[cfg(unix)]
        s.field("process_group", &self.process_group);
        s.field("executable", &self.executable).finish()
    }
}

// AppRun prepends paths for its bundled GUI libraries and interpreters.
// Host tools and desktop openers must not search that private runtime.
#[cfg(target_os = "linux")]
pub(crate) fn use_host_tool_paths(
    command: &mut Command,
    env: impl Fn(&str) -> Option<std::ffi::OsString>,
) {
    let Some(appdir) = env("APPDIR").filter(|s| !s.is_empty()).map(PathBuf::from) else {
        return;
    };
    for key in [
        "PATH",
        "LD_LIBRARY_PATH",
        "PYTHONHOME",
        "PYTHONPATH",
        "PERLLIB",
        "XDG_DATA_DIRS",
        "GIO_MODULE_DIR",
        "GI_TYPELIB_PATH",
        "GSETTINGS_SCHEMA_DIR",
        "GDK_PIXBUF_MODULE_FILE",
        "GTK_EXE_PREFIX",
        "GTK_DATA_PREFIX",
        "GTK_PATH",
        "GTK_IM_MODULE_FILE",
        "GST_PLUGIN_SYSTEM_PATH",
        "GST_PLUGIN_SYSTEM_PATH_1_0",
        "QT_PLUGIN_PATH",
    ] {
        let Some(value) = env(key) else { continue };
        if !std::env::split_paths(&value).any(|path| path.starts_with(&appdir)) {
            continue;
        }
        let external = std::env::split_paths(&value).filter(|path| !path.starts_with(&appdir));
        if let Ok(rest) = std::env::join_paths(external) {
            if rest.is_empty() {
                command.env_remove(key);
            } else {
                command.env(key, rest);
            }
        }
    }
}

impl CoreProcess {
    pub fn spawn(spec: CoreSpec<'_>) -> Result<Self> {
        Self::spawn_with_browser(spec, None)
    }

    pub fn spawn_with_browser(spec: CoreSpec<'_>, browser: Option<&str>) -> Result<Self> {
        ensure_private_dir(&spec.data_dir)?;
        let stdout = core_log(&spec.data_dir, "core.stdout.log")?;
        let stderr = core_log(&spec.data_dir, "core.stderr.log")?;
        let ingress = build_ingress_json(spec.port, spec.idle_timeout_seconds);
        let mut command = Command::new(&spec.executable);
        command.env_remove("PA_DESKTOP_BROWSER_TOKEN");
        if let Some(token) = browser {
            command.env("PA_DESKTOP_BROWSER_TOKEN", token);
        }
        #[cfg(target_os = "linux")]
        {
            // Desktop-only overrides must not affect tools launched from the terminal.
            for key in spec.desktop_graphics_env {
                command.env_remove(key);
            }
            use_host_tool_paths(&mut command, |name| std::env::var_os(name));
        }
        command
            .args(&spec.args)
            .current_dir(&spec.current_dir)
            .env("PA_DATA_DIR", &spec.data_dir)
            .env("PA_DEBUG_UI_TOKEN", spec.token.expose())
            .env("PA_INGRESS_CONFIG_JSON", ingress)
            .stdout(Stdio::from(stdout))
            .stderr(Stdio::from(stderr));
        #[cfg(unix)]
        {
            command.stdin(Stdio::null());
            // A dedicated process group lets shutdown cover workspace workers
            // and plugin children, not just the Core process itself.
            command.process_group(0);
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
        }
        #[cfg(windows)]
        {
            use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;
            // Pipe stdin as a lightweight graceful-shutdown & parent-death
            // channel: closing the write end (either on Desktop quit or Desktop
            // crash) wakes Core's signal handler so it can drain cleanly before
            // the Job Object fallback terminates the process tree.
            command
                .stdin(Stdio::piped())
                .env("PA_SHUTDOWN_ON_STDIN_EOF", "1")
                .creation_flags(CREATE_NO_WINDOW);
        }
        #[cfg(not(any(unix, windows)))]
        {
            command.stdin(Stdio::null());
        }
        #[cfg(windows)]
        let windows_job = WindowsJob::new().map_err(|error| {
            Error::Process(format!(
                "cannot create Windows Job Object for {}: {error}",
                spec.executable.display()
            ))
        })?;
        #[cfg_attr(not(windows), allow(unused_mut))]
        let mut child = command.spawn().map_err(|error| {
            Error::Process(format!(
                "cannot start {}: {error}",
                spec.executable.display()
            ))
        })?;
        #[cfg(unix)]
        let process_group = child.id() as i32;
        #[cfg(windows)]
        let shutdown_pipe = child.stdin.take();
        #[cfg(windows)]
        let (child, job) = bind_windows_job(child, windows_job, &spec.executable)?;
        Ok(Self {
            child,
            #[cfg(unix)]
            process_group,
            #[cfg(windows)]
            job,
            #[cfg(windows)]
            shutdown_pipe,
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

    #[cfg(unix)]
    fn signal_group(&self, signal: Signal) -> Result<()> {
        match kill(Pid::from_raw(-self.process_group), signal) {
            Ok(()) | Err(Errno::ESRCH) => Ok(()),
            Err(error) => Err(Error::Process(format!(
                "cannot send {signal} to process group {}: {error}",
                self.process_group
            ))),
        }
    }

    #[cfg(unix)]
    fn group_alive(&self) -> bool {
        matches!(
            kill(Pid::from_raw(-self.process_group), None),
            Ok(()) | Err(Errno::EPERM)
        )
    }

    #[cfg(unix)]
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

    #[cfg(windows)]
    fn wait_bounded(&mut self, timeout: Duration) -> Result<Option<ExitStatus>> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(status) = self.try_wait()? {
                return Ok(Some(status));
            }
            let now = Instant::now();
            if now >= deadline {
                return Ok(None);
            }
            std::thread::sleep(Duration::from_millis(20).min(deadline - now));
        }
    }

    /// Terminate Core and its entire process tree, returning the final exit
    /// status. On Linux Core receives SIGTERM first and gets `grace` before
    /// SIGKILL; on Windows the assigned Job Object terminates the full tree.
    pub fn shutdown(&mut self, grace: Duration) -> Result<ExitStatus> {
        #[cfg(unix)]
        {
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
        #[cfg(windows)]
        {
            if let Some(status) = self.try_wait()? {
                drop(self.shutdown_pipe.take());
                if !self.group_terminated {
                    if let Some(job) = &self.job {
                        job.terminate(1);
                    }
                    self.group_terminated = true;
                }
                return Ok(status);
            }
            // Give Core a graceful shutdown window by closing the stdin pipe first.
            if let Some(pipe) = self.shutdown_pipe.take() {
                drop(pipe);
                if let Some(status) = self.wait_bounded(grace)? {
                    if let Some(job) = &self.job {
                        job.terminate(1);
                    }
                    self.group_terminated = true;
                    return Ok(status);
                }
            }
            if let Some(job) = &self.job {
                job.terminate(1);
            } else {
                let _ = self.child.kill();
            }
            let force_wait = grace.min(DROP_WAIT_TIMEOUT);
            match self.wait_bounded(force_wait)? {
                Some(status) => {
                    self.group_terminated = true;
                    Ok(status)
                }
                None => {
                    let _ = self.child.kill();
                    let _ = self.wait_bounded(DROP_WAIT_TIMEOUT);
                    self.group_terminated = true;
                    Err(Error::Process(format!(
                        "timed out waiting for {} to exit after Job Object termination; process was force-killed",
                        self.executable.display()
                    )))
                }
            }
        }
    }
}

impl Drop for CoreProcess {
    fn drop(&mut self) {
        if self.group_terminated {
            return;
        }
        #[cfg(unix)]
        {
            let _ = self.signal_group(Signal::SIGKILL);
            if matches!(self.child.try_wait(), Ok(None)) {
                let _ = self.child.wait();
            }
            self.group_terminated = true;
        }
        #[cfg(windows)]
        {
            if let Some(job) = &self.job {
                job.terminate(1);
            } else {
                let _ = self.child.kill();
            }
            if !matches!(self.wait_bounded(DROP_WAIT_TIMEOUT), Ok(Some(_))) {
                let _ = self.child.kill();
            }
            self.group_terminated = true;
        }
    }
}

fn core_log(data_dir: &std::path::Path, name: &str) -> Result<File> {
    let path = data_dir.join(name);
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    options.mode(0o600);
    options
        .open(&path)
        .map_err(|error| Error::Process(format!("cannot open {}: {error}", path.display())))
}

#[cfg(test)]
mod tests {
    use std::fs;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    use std::time::Duration;

    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn appimage_preserves_host_paths_for_shells_and_openers() {
        let mut command = Command::new("core");
        use_host_tool_paths(&mut command, |name| {
            Some(match name {
                "APPDIR" => "/tmp/.mount_pa".into(),
                "PYTHONHOME" => "/tmp/.mount_pa/usr/".into(),
                "PYTHONPATH" => "/tmp/.mount_pa/usr/share/pyshared/:".into(),
                _ => return None,
            })
        });
        let changes: Vec<_> = command.get_envs().collect();
        assert_eq!(changes.len(), 2);
        assert!(changes.iter().all(|(_, value)| value.is_none()));

        let mut command = Command::new("xdg-open");
        use_host_tool_paths(&mut command, |name| {
            Some(match name {
                "APPDIR" => "/tmp/.mount_pa".into(),
                "PATH" => "/tmp/.mount_pa/usr/bin/:/home/me/bin:/usr/bin".into(),
                "LD_LIBRARY_PATH" => "/tmp/.mount_pa/usr/lib/:/opt/lib".into(),
                "XDG_DATA_DIRS" => "/tmp/.mount_pa/usr/share:/usr/share".into(),
                "GIO_MODULE_DIR" => "/tmp/.mount_pa/usr/lib/gio/modules".into(),
                "DBUS_SESSION_BUS_ADDRESS" => "unix:path=/run/user/1000/bus".into(),
                "PYTHONHOME" => "/opt/python".into(),
                "PYTHONPATH" => {
                    "/opt/user:/tmp/.mount_pa/usr/share/pyshared/:/tmp/.mount_pa2".into()
                }
                _ => return None,
            })
        });
        let changes = command
            .get_envs()
            .collect::<std::collections::BTreeMap<_, _>>();
        assert_eq!(changes.len(), 5);
        assert_eq!(changes[std::ffi::OsStr::new("GIO_MODULE_DIR")], None);
        for (key, value) in [
            ("XDG_DATA_DIRS", "/usr/share"),
            ("PYTHONPATH", "/opt/user:/tmp/.mount_pa2"),
            ("PATH", "/home/me/bin:/usr/bin"),
            ("LD_LIBRARY_PATH", "/opt/lib"),
        ] {
            assert_eq!(changes[std::ffi::OsStr::new(key)].unwrap(), value);
        }
    }

    fn test_spec<'a>(token: &'a SecretToken, data_dir: &std::path::Path) -> CoreSpec<'a> {
        #[cfg(unix)]
        let executable = PathBuf::from("/bin/sh");
        #[cfg(windows)]
        let executable = PathBuf::from(
            std::env::var_os("COMSPEC").unwrap_or_else(|| std::ffi::OsString::from("cmd.exe")),
        );
        CoreSpec {
            executable,
            args: Vec::new(),
            data_dir: data_dir.to_path_buf(),
            current_dir: data_dir.to_path_buf(),
            port: 45123,
            idle_timeout_seconds: 60,
            #[cfg(target_os = "linux")]
            desktop_graphics_env: &[],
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

    #[cfg(unix)]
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

    #[cfg(unix)]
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

    #[cfg(unix)]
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

    #[cfg(unix)]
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

    #[cfg(unix)]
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

    #[cfg(unix)]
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

    #[cfg(windows)]
    #[test]
    fn windows_spawn_injects_contract_and_job_object_terminates_process() {
        let dir = tempfile::tempdir().unwrap();
        let token = SecretToken::from_value("a".repeat(64)).unwrap();
        let mut spec = test_spec(&token, dir.path());
        spec.port = 45678;
        spec.args = vec![
            "/C".into(),
            "echo %PA_DATA_DIR%& echo %PA_DEBUG_UI_TOKEN%& echo %PA_INGRESS_CONFIG_JSON%".into(),
        ];
        let mut process = CoreProcess::spawn(spec).unwrap();
        for _ in 0..100 {
            if process.try_wait().unwrap().is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let status = process.shutdown(Duration::from_secs(1)).unwrap();
        assert!(status.success());
        let stdout = fs::read_to_string(dir.path().join("core.stdout.log")).unwrap();
        let lines: Vec<&str> = stdout.lines().map(str::trim).collect();
        assert_eq!(lines[0], dir.path().display().to_string());
        assert_eq!(lines[1], token.expose());
        assert_eq!(lines[2], crate::ingress::build_ingress_json(45678, 60));

        // Verify a long-running process is terminated non-zero via Job Object.
        let mut sleeper = test_spec(&token, dir.path());
        sleeper.args = vec!["/C".into(), "ping -n 30 127.0.0.1 >nul".into()];
        let mut running = CoreProcess::spawn(sleeper).unwrap();
        assert!(running.try_wait().unwrap().is_none());
        let term_status = running.shutdown(Duration::from_secs(2)).unwrap();
        assert!(!term_status.success());
    }

    #[cfg(windows)]
    #[test]
    fn assign_raw_handle_surfaces_win32_errors() {
        use std::os::windows::io::AsRawHandle;
        let job = WindowsJob::new().unwrap();
        // A file handle is a real kernel handle but not a process, so binding
        // must fail. `INVALID_HANDLE_VALUE` must not be used here: it is the
        // current-process pseudo-handle, and binding it would put this test
        // process into the Job Object that terminates its members on Drop.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("not-a-process.txt");
        std::fs::write(&path, b"x").unwrap();
        let file = std::fs::File::open(&path).unwrap();
        let error = job
            .assign_raw_handle(file.as_raw_handle() as _)
            .expect_err("non-process handle must fail to bind");
        assert!(error.raw_os_error().is_some(), "{error}");
    }

    #[cfg(windows)]
    #[test]
    fn shutdown_times_out_when_job_assignment_failed() {
        let dir = tempfile::tempdir().unwrap();
        let ping = std::env::var_os("SystemRoot")
            .map(|root| PathBuf::from(root).join("System32").join("ping.exe"))
            .filter(|path| path.is_file())
            .unwrap_or_else(|| PathBuf::from("ping.exe"));
        let child = Command::new(&ping)
            .args(["-n", "60", "127.0.0.1"])
            .current_dir(dir.path())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        // Simulate a failed `AssignProcessToJobObject`: the Job Object exists
        // but does not contain the child, so `TerminateJobObject` cannot stop
        // it. Shutdown must time out, force-kill the child, and return an
        // explicit error instead of blocking forever in `wait`.
        let job = WindowsJob::new().unwrap();
        let mut process = CoreProcess {
            child,
            job: Some(job),
            shutdown_pipe: None,
            executable: ping,
            group_terminated: false,
        };
        let started = std::time::Instant::now();
        let error = process.shutdown(Duration::from_millis(150)).unwrap_err();
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "shutdown blocked on an unbound Job Object"
        );
        assert!(error.to_string().contains("timed out"), "{error}");
        let mut reaped = false;
        for _ in 0..100 {
            if process.try_wait().unwrap().is_some() {
                reaped = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(reaped, "timed-out child was not force-killed");
    }

    #[cfg(windows)]
    #[test]
    fn windows_shutdown_uses_graceful_stdin_eof_before_job_termination() {
        let dir = tempfile::tempdir().unwrap();
        let token = SecretToken::from_value("b".repeat(64)).unwrap();
        let mut spec = test_spec(&token, dir.path());
        // `set /p` blocks while stdin stays open and exits 0 as soon as Desktop
        // drops its stdin pipe write end, proving graceful exit happens before
        // `TerminateJobObject` (which would exit non-zero).
        spec.args = vec!["/C".into(), "set /p _= & exit /b 0".into()];
        let mut process = CoreProcess::spawn(spec).unwrap();
        std::thread::sleep(Duration::from_millis(120));
        assert!(process.try_wait().unwrap().is_none());
        let started = std::time::Instant::now();
        let status = process.shutdown(Duration::from_secs(5)).unwrap();
        assert!(status.success(), "expected clean exit 0, got {status:?}");
        assert!(started.elapsed() < Duration::from_secs(3));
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
