//! Managed ingress process. The optional loopback listener is private and
//! exists only during a managed child launch, never for Core business RPC.
#[path = "host_loopback.rs"]
mod loopback;
use crate::{
    config::{Config, IngressTransport},
    core::Core,
    wire::{self, Initialize, PluginReady, RpcError},
};
use anyhow::{Context, Result, bail};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    io::{self, Write},
    net::{IpAddr, SocketAddr},
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite},
    process::{Child, Command},
    sync::{Mutex as AsyncMutex, Notify, Semaphore, mpsc},
    task::JoinHandle,
    time::{Instant, timeout, timeout_at},
};
use tokio_util::{
    codec::{FramedRead, FramedWrite, LinesCodec},
    sync::CancellationToken,
};
use uuid::Uuid;

const WORK_LIMIT: usize = 64;
const INGRESS_TOKEN_FILE: &str = "ingress-token";
/// Minimum acceptable ingress token: 32 printable ASCII characters. The
/// generated token is 32 hex digits (128 bits); a configured override must not
/// be weaker than the automatic default.
const INGRESS_TOKEN_MIN_CHARS: usize = 32;
const INGRESS_TOKEN_MAX_CHARS: usize = 4096;
const INGRESS_TOKEN_GENERATION_HINT: &str = "openssl rand -hex 32";
const STARTUP_EXIT_READ_GRACE: Duration = Duration::from_millis(25);
type Input = FramedRead<Box<dyn AsyncRead + Send + Unpin>, LinesCodec>;
type Output = FramedWrite<Box<dyn AsyncWrite + Send + Unpin>, LinesCodec>;

#[derive(Default)]
struct LogDrains(Vec<JoinHandle<()>>);
impl LogDrains {
    fn add(&mut self, name: &'static str, mut stream: impl AsyncRead + Send + Unpin + 'static) {
        self.0.push(tokio::spawn(async move {
            let mut buffer = [0u8; 4096];
            let mut bytes = 0u64;
            while let Ok(n) = stream.read(&mut buffer).await {
                if n == 0 {
                    break;
                }
                bytes = bytes.saturating_add(n as u64);
                // A continuously ready stream must not monopolize the executor.
                tokio::task::yield_now().await;
            }
            if bytes > 0 {
                log::debug!("plugin {name} drained: {bytes} bytes (content suppressed)");
            }
        }));
    }
}
impl Drop for LogDrains {
    fn drop(&mut self) {
        for task in &self.0 {
            task.abort();
        }
    }
}
struct Running {
    instance: Uuid,
    operator: bool,
    child: Child,
    input: Input,
    output: Output,
    _drains: LogDrains,
    #[cfg(windows)]
    _job: Option<crate::platform::WindowsJob>,
    ready: PluginReady,
}

struct ServeOutcome {
    result: Result<()>,
    /// True only when the old instance was stopped to honour an accepted
    /// explicit restart, never when it exited on its own.
    explicit_restart: bool,
}

/// Supervisor restart budget. Unexpected exits are bounded by the configured
/// restart_attempts; an accepted explicit restart is always allowed, even when
/// restart_attempts is zero, and resets the unexpected-exit count.
struct RestartBudget {
    limit: u32,
    attempts: u32,
}

impl RestartBudget {
    fn new(limit: u32) -> Self {
        Self { limit, attempts: 0 }
    }

    fn attempts(&self) -> u32 {
        self.attempts
    }

    fn reset(&mut self) {
        self.attempts = 0;
    }

    fn next_unexpected_delay(&mut self) -> Option<Duration> {
        if self.attempts >= self.limit {
            return None;
        }
        self.attempts += 1;
        Some(Duration::from_millis(
            200 * u64::from(self.attempts.min(10)),
        ))
    }
}

#[derive(Debug, PartialEq, Eq)]
enum RestartPlan {
    Explicit,
    Retry(Duration),
    Stop,
}

fn plan_restart(explicit_restart: bool, budget: &mut RestartBudget) -> RestartPlan {
    if explicit_restart {
        budget.reset();
        RestartPlan::Explicit
    } else if let Some(delay) = budget.next_unexpected_delay() {
        RestartPlan::Retry(delay)
    } else {
        RestartPlan::Stop
    }
}

pub async fn run(config: &Config, core: Arc<Core>, shutdown: CancellationToken) -> Result<()> {
    let work = Arc::new(Semaphore::new(WORK_LIMIT));
    let first = start(config, &shutdown, None).await?;
    core.plugin_running(first.instance, &first.ready);
    core.recover_team_dispatches().await?;
    core.activate_services()?;
    core.start_team_coordinator().await?;
    core.mark_initialized()?;
    log::info!(
        "core initialized; endpoint={}; logical-client limit={}; authentication=plugin-managed",
        safe_endpoint(&first.ready.endpoint),
        config.max_clients
    );
    let mut current = Some(first);
    let mut budget = RestartBudget::new(config.ingress.restart_attempts);
    loop {
        let mut explicit_restart = false;
        if let Some(plugin) = current.take() {
            let instance = plugin.instance;
            let outcome = serve(plugin, config, core.clone(), shutdown.clone(), work.clone()).await;
            let reclaimed = core.clear_instance(instance);
            if outcome.explicit_restart {
                core.plugin_stopped_explicit(instance);
            } else {
                core.plugin_stopped(instance);
            }
            log::info!(
                "plugin instance stopped; reclaimed {} logical clients",
                reclaimed
            );
            if shutdown.is_cancelled() {
                break;
            }
            if let Err(error) = &outcome.result {
                log::warn!("ingress unavailable: {error}");
            }
            explicit_restart = outcome.explicit_restart;
        }
        if shutdown.is_cancelled() {
            break;
        }
        match plan_restart(explicit_restart, &mut budget) {
            RestartPlan::Explicit => {
                log::info!("explicit restart accepted; starting a new ingress instance");
            }
            RestartPlan::Retry(delay) => {
                core.plugin_restarting(budget.attempts());
                tokio::select! { _ = shutdown.cancelled() => break, _ = tokio::time::sleep(delay) => {} }
            }
            RestartPlan::Stop => {
                core.plugin_failed(budget.attempts());
                log::warn!(
                    "ingress restart limit reached; core remains running for accepted work; stop and repair configuration to reconnect"
                );
                shutdown.cancelled().await;
                break;
            }
        }
        match start(config, &shutdown, None).await {
            Ok(plugin) => {
                core.plugin_running(plugin.instance, &plugin.ready);
                budget.reset();
                log::info!(
                    "ingress restarted; endpoint={}",
                    safe_endpoint(&plugin.ready.endpoint)
                );
                current = Some(plugin);
            }
            Err(error) => {
                if explicit_restart {
                    log::warn!("explicit restart attempt failed: {error}");
                } else {
                    log::warn!(
                        "ingress restart attempt {} failed: {error}",
                        budget.attempts()
                    );
                }
            }
        }
    }
    core.shutdown();
    let drain = work.acquire_many(WORK_LIMIT as u32);
    if timeout(
        Duration::from_millis(config.ingress.shutdown_timeout_ms),
        drain,
    )
    .await
    .is_err()
    {
        log::warn!(
            "accepted operations are still completing; persistent storage recovery remains authoritative"
        );
    }
    Ok(())
}

#[cfg(any(target_os = "linux", windows))]
async fn workspace_ingress_stopping(
    child: &mut Child,
    input: &mut Input,
    stop: &CancellationToken,
) -> bool {
    loop {
        tokio::select! {
            biased;
            _ = stop.cancelled() => return true,
            _ = child.wait() => return false,
            frame = input.next() => match frame {
                // Business RPC uses the private Core socket. Drain only
                // valid control envelopes here, without dispatching them.
                Some(Ok(line)) if valid_managed_control_frame(&line) => {},
                Some(_) | None => return false,
            },
        }
    }
}

#[cfg(any(target_os = "linux", windows))]
fn valid_managed_control_frame(line: &str) -> bool {
    let Ok(frame) = serde_json::from_str::<Value>(line) else {
        return false;
    };
    let Some(object) = frame.as_object() else {
        return false;
    };
    if object.contains_key("method") {
        return !object.contains_key("result")
            && !object.contains_key("error")
            && wire::validate_request(&frame).is_ok();
    }
    if object.get("jsonrpc").and_then(Value::as_str) != Some("2.0")
        || !object.get("id").is_some_and(wire::valid_id)
        || object.contains_key("params")
    {
        return false;
    }
    match (object.contains_key("result"), object.get("error")) {
        (true, None) => true,
        (false, Some(error)) => {
            error.is_object() && <RpcError as serde::Deserialize>::deserialize(error).is_ok()
        }
        _ => false,
    }
}

pub(crate) fn ingress_port(ready: &PluginReady) -> u16 {
    url::Url::parse(&ready.endpoint)
        .ok()
        .and_then(|endpoint| endpoint.port_or_known_default())
        .unwrap_or(0)
}

/// Optional UI connection for the Core workspace service. The normal
/// PluginReady handshake still supervises the child, but business requests
/// use the private Core endpoint, not this control channel.
#[cfg(any(target_os = "linux", windows))]
pub async fn run_workspace_ingress(
    config: &Config,
    socket: &Path,
    stop: CancellationToken,
    webui_port: Arc<std::sync::atomic::AtomicU16>,
) {
    let mut budget = RestartBudget::new(config.ingress.restart_attempts);
    loop {
        if stop.is_cancelled() {
            return;
        }
        match start(config, &stop, Some(socket)).await {
            Ok(mut plugin) => {
                webui_port.store(
                    ingress_port(&plugin.ready),
                    std::sync::atomic::Ordering::Relaxed,
                );
                let stopping =
                    workspace_ingress_stopping(&mut plugin.child, &mut plugin.input, &stop).await;
                if stopping {
                    let deadline = Duration::from_millis(config.ingress.shutdown_timeout_ms);
                    let _ = timeout(deadline, async {
                        let _ = plugin
                            .output
                            .send(
                                wire::request("core:shutdown", "plugin.shutdown", json!({}))
                                    .to_string(),
                            )
                            .await;
                        // Legacy plugins may use stdin EOF to exit. With TCP,
                        // leave the write half open until the child consumes
                        // plugin.shutdown; early EOF cancels its control reader.
                        if config.ingress.transport == IngressTransport::Stdio {
                            drop(plugin.output);
                        }
                        plugin.child.wait().await
                    })
                    .await;
                }
                if plugin.child.try_wait().ok().flatten().is_none() {
                    let _ = plugin.child.kill().await;
                }
                let _ = plugin.child.wait().await;
                if stopping {
                    return;
                }
                eprintln!("progressive-agent: WebUI stopped; Core workspaces are still running");
            }
            Err(_) if !stop.is_cancelled() => {
                eprintln!(
                    "progressive-agent: WebUI could not start; Core workspaces remain available locally"
                );
            }
            Err(_) => return,
        }
        let Some(delay) = budget.next_unexpected_delay() else {
            return;
        };
        tokio::select! { _ = stop.cancelled() => return, _ = tokio::time::sleep(delay) => {} }
    }
}

pub fn executable(config: &Config) -> Result<PathBuf> {
    if let Some(path) = &config.ingress.command {
        return Ok(path.clone());
    }
    let exe = std::env::current_exe().context("cannot locate core executable")?;
    let directory = exe
        .parent()
        .context("core executable has no parent directory")?;
    Ok(default_ingress(directory))
}

/// Release plugins live in separate directories. Cargo builds put executable
/// artifacts side by side; explicit commands remain available for any plugin.
fn webui_install_paths(directory: &Path) -> [PathBuf; 2] {
    let filename = format!("webui{}", std::env::consts::EXE_SUFFIX);
    [
        directory.join("plugins/webui").join(&filename),
        directory.join(filename),
    ]
}

fn default_ingress(directory: &Path) -> PathBuf {
    let [packaged, sibling] = webui_install_paths(directory);
    if executable_file(&packaged) {
        packaged
    } else {
        sibling
    }
}

fn resolve_ingress_launch(
    configured_path: &Path,
    name: &str,
    core_directory: Option<&Path>,
) -> Result<(PathBuf, bool)> {
    let path = crate::platform::canonicalize_normalized(configured_path)
        .context("failed to start configured ingress executable: cannot resolve executable path")?;
    // Trust the installed locations, not whatever a symlink at one of those
    // locations currently points to. Keep explicit sibling WebUI commands
    // working even when the packaged location is also present.
    let operator = name == "webui"
        && core_directory
            .and_then(|directory| crate::platform::canonicalize_normalized(directory).ok())
            .is_some_and(|directory| {
                webui_install_paths(&directory)
                    .iter()
                    .any(|candidate| crate::platform::paths_equal(candidate, &path))
            });
    Ok((path, operator))
}

fn executable_file(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|metadata| {
        if !metadata.is_file() {
            return false;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            metadata.permissions().mode() & 0o111 != 0
        }
        #[cfg(not(unix))]
        {
            true
        }
    })
}

/// A token must carry at least 128 bits of entropy by construction: 32
/// printable ASCII characters (the generated default is 32 hex digits) and no
/// whitespace or control characters. Weak overrides fail closed at startup.
fn valid_ingress_token(token: &str) -> bool {
    (INGRESS_TOKEN_MIN_CHARS..=INGRESS_TOKEN_MAX_CHARS).contains(&token.len())
        && token.bytes().all(|byte| byte.is_ascii_graphic())
}

fn new_ingress_token() -> String {
    Uuid::new_v4().simple().to_string()
}

fn load_or_create_ingress_token(data_dir: &Path) -> io::Result<(String, PathBuf)> {
    let path = data_dir.join(INGRESS_TOKEN_FILE);
    if let Ok(text) = std::fs::read_to_string(&path) {
        let token = text.trim();
        if valid_ingress_token(token) {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if let Ok(metadata) = std::fs::metadata(&path)
                    && metadata.permissions().mode() & 0o077 != 0
                    && let Err(error) =
                        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
                {
                    log::warn!("cannot tighten ingress token permissions: {error}");
                }
            }
            #[cfg(windows)]
            {
                if crate::platform::verify_private_path_security(&path, false).is_err()
                    && let Err(error) = crate::platform::apply_private_dacl(&path, false)
                {
                    log::warn!("cannot tighten ingress token ACL: {error}");
                }
            }
            return Ok((token.to_owned(), path));
        }
        log::warn!(
            "ingress token file is missing, malformed or below the minimum strength; generating a new 128-bit token"
        );
    }
    let token = new_ingress_token();
    let path = save_ingress_token(data_dir, &token)?;
    Ok((token, path))
}

fn save_ingress_token(data_dir: &Path, token: &str) -> io::Result<PathBuf> {
    std::fs::create_dir_all(data_dir)?;
    let path = data_dir.join(INGRESS_TOKEN_FILE);
    #[cfg(windows)]
    {
        let tmp = data_dir.join(format!(".ingress-token-{}.tmp", Uuid::new_v4()));
        let persist = (|| -> io::Result<()> {
            let mut file = crate::platform::create_private_file(&tmp, false)?;
            file.write_all(token.as_bytes())?;
            file.write_all(b"\n")?;
            file.sync_all()?;
            drop(file);
            crate::platform::replace_file(&tmp, &path)
        })();
        if let Err(error) = persist {
            let _ = std::fs::remove_file(&tmp);
            return Err(error);
        }
        Ok(path)
    }
    #[cfg(not(windows))]
    {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            // OpenOptions::mode only applies when the file did not exist.
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
        file.write_all(token.as_bytes())?;
        file.write_all(b"\n")?;
        file.sync_all()?;
        Ok(path)
    }
}

#[cfg(unix)]
fn foreground_terminal() -> bool {
    use std::{
        io::IsTerminal,
        os::fd::{AsFd, AsRawFd},
    };

    let stderr = io::stderr();
    if !(io::stdin().is_terminal() && io::stdout().is_terminal() && stderr.is_terminal()) {
        return false;
    }
    // TTYs alone also match shell jobs launched with `&`. Require stderr
    // to be the controlling terminal and this process group its foreground job.
    let fd = stderr.as_fd();
    // SAFETY: fd is a borrowed, live descriptor; tcgetpgrp only queries it.
    let foreground = unsafe { nix::libc::tcgetpgrp(fd.as_raw_fd()) };
    foreground == nix::unistd::getpgrp().as_raw()
}

#[cfg(windows)]
fn foreground_terminal() -> bool {
    use std::io::IsTerminal;

    // When Desktop supervises Core's stdin as a shutdown pipe, Core is never
    // running interactively in a foreground console.
    if std::env::var_os("PA_SHUTDOWN_ON_STDIN_EOF").is_some_and(|v| v == "1") {
        return false;
    }
    io::stdout().is_terminal() && io::stderr().is_terminal() && io::stdin().is_terminal()
}

#[cfg(not(any(unix, windows)))]
fn foreground_terminal() -> bool {
    false
}

fn terminal_login_allowed(operator: bool, bind: Option<&str>) -> bool {
    // Do not assume a hostname (including localhost) resolves only to loopback.
    operator
        && bind
            .and_then(|bind| bind.parse::<IpAddr>().ok())
            .is_some_and(|ip| ip.is_loopback())
}

struct AutoIngressToken {
    name: String,
    value: String,
    file: Option<PathBuf>,
}

impl AutoIngressToken {
    fn announce(
        &self,
        data_dir: &Path,
        endpoint: &str,
        foreground: bool,
        mut stderr: impl Write,
    ) -> io::Result<()> {
        let loopback = endpoint
            .strip_prefix("http://")
            .and_then(|address| address.parse::<SocketAddr>().ok())
            .is_some_and(|address| address.ip().is_loopback());
        let endpoint = safe_endpoint(endpoint);
        if self.file.is_none()
            && foreground
            && loopback
            && writeln!(
                stderr,
                "progressive-agent: WebUI ready at {endpoint}\nprogressive-agent: WebUI login token: {}",
                self.value
            )
            .is_ok()
        {
            return Ok(());
        }

        let fallback;
        let path = if let Some(path) = &self.file {
            path
        } else {
            // The job may have left the foreground during the handshake.
            // Preserve access using the token the child actually accepted.
            fallback = save_ingress_token(data_dir, &self.value)?;
            &fallback
        };
        let _ = writeln!(
            stderr,
            "progressive-agent: WebUI ready at {endpoint}; token file: {} (0600); set {} to override",
            path.display(),
            self.name,
        );
        Ok(())
    }
}

fn auto_ingress_token(config: &Config, terminal: bool) -> Result<Option<AutoIngressToken>> {
    let Some(name) = config
        .ingress
        .config
        .get("token_env")
        .and_then(Value::as_str)
    else {
        return Ok(None);
    };
    if let Some(value) = std::env::var_os(name)
        && !value.is_empty()
    {
        // The operator explicitly overrode the automatic token. Never
        // silently weaken or replace that choice: reject it up front with
        // actionable guidance instead of letting the plugin start.
        if !value.to_str().is_some_and(valid_ingress_token) {
            bail!(
                "the ingress token in {name} does not meet the minimum strength: use at least \
                 {INGRESS_TOKEN_MIN_CHARS} printable ASCII characters (128 bits), for example \
                 `{INGRESS_TOKEN_GENERATION_HINT}`, then set {name} (the preset WebUI uses \
                 PA_DEBUG_UI_TOKEN); unset it to use an automatically generated token instead"
            );
        }
        return Ok(None);
    }
    let (value, file) = if terminal {
        (new_ingress_token(), None)
    } else {
        let (value, path) = load_or_create_ingress_token(&config.data_dir).with_context(|| {
            format!(
                "cannot prepare the auto-generated ingress token in {}",
                config.data_dir.display()
            )
        })?;
        (value, Some(path))
    };
    Ok(Some(AutoIngressToken {
        name: name.to_owned(),
        value,
        file,
    }))
}

async fn start(
    config: &Config,
    shutdown: &CancellationToken,
    workspace_socket: Option<&Path>,
) -> Result<Running> {
    config.ingress.validate_reserved_environment()?;
    let configured_path = executable(config)?;
    let core_executable = std::env::current_exe().ok();
    let (executable_path, operator) = resolve_ingress_launch(
        &configured_path,
        &config.ingress.name,
        core_executable.as_deref().and_then(Path::parent),
    )?;
    let plugin_program = executable_path.to_string_lossy().into_owned();
    let mut command = Command::new(executable_path);
    command
        .args(&config.ingress.args)
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    crate::platform::inherit_windows_baseline_env_tokio(&mut command);
    crate::platform::configure_no_window_tokio(&mut command);
    if let Some(cwd) = &config.ingress.cwd {
        command.current_dir(cwd);
    }
    for key in &config.ingress.env_allowlist {
        if let Some(value) = std::env::var_os(key) {
            command.env(key, value);
        }
    }
    // A single-workspace preset receives its own scope over the private launch boundary.
    if operator && workspace_socket.is_none() {
        command.env("PA_WEBUI_WORKSPACE_ROOT", &config.workspace_dir);
        command.env("PA_WEBUI_DATA_DIR", &config.data_dir);
    } else {
        command.env_remove("PA_WEBUI_WORKSPACE_ROOT");
        command.env_remove("PA_WEBUI_DATA_DIR");
    }
    command.env_remove(wire::loopback::ENV);
    // A single-root ingress may not inherit a path to a different managed Core.
    command.env_remove("PA_CORE_WORKSPACE_SOCKET");
    if let Some(path) = workspace_socket {
        command.env("PA_CORE_WORKSPACE_SOCKET", path);
    }
    let terminal = terminal_login_allowed(
        operator,
        config.ingress.config.get("bind").and_then(Value::as_str),
    ) && foreground_terminal();
    let auto_token = auto_ingress_token(config, terminal)?;
    if let Some(token) = &auto_token {
        command.env(&token.name, &token.value);
    }
    let instance = Uuid::new_v4();
    let deadline = Instant::now() + Duration::from_millis(config.ingress.startup_timeout_ms);
    let listener = match config.ingress.transport {
        IngressTransport::Stdio => None,
        IngressTransport::Loopback => {
            command.env(wire::loopback::ENV, wire::loopback::MODE);
            Some(tokio::select! {
                biased;
                _ = shutdown.cancelled() => bail!("startup cancelled"),
                result = timeout_at(deadline, loopback::Listener::bind(instance)) => {
                    result.context("plugin startup deadline elapsed")??
                }
            })
        }
    };
    anyhow::ensure!(!shutdown.is_cancelled(), "startup cancelled");
    let mut child = command
        .spawn()
        .context("failed to start configured ingress executable")?;
    #[cfg(windows)]
    let job = crate::platform::WindowsJob::attach_tokio_child(&child, "ingress plugin");
    let mut drains = LogDrains::default();
    drains.add(
        "stderr",
        child.stderr.take().context("plugin stderr missing")?,
    );
    let mut stdout = Some(child.stdout.take().context("plugin stdout missing")?);
    let stdin = child.stdin.take().context("plugin stdin missing")?;
    if listener.is_some() {
        drains.add("stdout", stdout.take().context("plugin stdout missing")?);
    }
    let id = json!(format!("core:init:{instance}"));
    let initialize = Initialize {
        plugin_instance: instance,
        max_clients: config.max_clients,
        core_version: pa_plugin_protocol::APP_VERSION.into(),
        config: config.ingress.config.clone(),
    };
    let handshake = async {
        let (reader, writer): (
            Box<dyn AsyncRead + Send + Unpin>,
            Box<dyn AsyncWrite + Send + Unpin>,
        ) = match listener {
            Some(listener) => {
                // An exit before authentication cannot have produced an
                // initialization response. Do not wait for the listener then.
                let (reader, writer) = tokio::select! {
                    biased;
                    _ = child.wait() => bail!("plugin exited before ready"),
                    result = listener.connect(stdin) => result?,
                };
                (Box::new(reader), Box::new(writer))
            }
            None => (
                Box::new(stdout.context("plugin stdout missing")?),
                Box::new(stdin),
            ),
        };
        let mut input = FramedRead::new(
            reader,
            LinesCodec::new_with_max_length(wire::MAX_FRAME_BYTES),
        );
        let mut output = FramedWrite::new(
            writer,
            LinesCodec::new_with_max_length(wire::MAX_FRAME_BYTES),
        );
        let request = wire::request(
            id.clone(),
            "plugin.initialize",
            serde_json::to_value(initialize)?,
        )
        .to_string();
        let ready = finish_plugin_handshake(&mut input, &id, &plugin_program, &mut child, async {
            output
                .send(request)
                .await
                .context("plugin initialization write failed")
        })
        .await?;
        Ok::<_, anyhow::Error>((ready, input, output))
    };
    let result = tokio::select! {
        biased;
        _ = shutdown.cancelled() => Err(anyhow::anyhow!("startup cancelled")),
        _ = tokio::time::sleep_until(deadline) => Err(anyhow::anyhow!("plugin startup deadline elapsed")),
        result = handshake => {
            if Instant::now() < deadline {
                result
            } else {
                Err(anyhow::anyhow!("plugin startup deadline elapsed"))
            }
        },
    };
    match result {
        Ok((ready, input, output)) => {
            if let Some(token) = &auto_token {
                token
                    .announce(
                        &config.data_dir,
                        &ready.endpoint,
                        token.file.is_none() && foreground_terminal(),
                        io::stderr().lock(),
                    )
                    .context("cannot save the WebUI login token for non-interactive access")?;
            } else if workspace_socket.is_some() {
                eprintln!(
                    "progressive-agent: WebUI ready at {}",
                    safe_endpoint(&ready.endpoint)
                );
            }
            Ok(Running {
                instance,
                operator,
                child,
                input,
                output,
                _drains: drains,
                #[cfg(windows)]
                _job: job,
                ready,
            })
        }
        Err(error) => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            Err(error)
        }
    }
}

async fn finish_plugin_handshake(
    input: &mut Input,
    id: &Value,
    plugin_program: &str,
    child: &mut Child,
    send_initialize: impl Future<Output = Result<()>>,
) -> Result<PluginReady> {
    let frame = tokio::select! {
        biased;
        frame = async {
            send_initialize.await?;
            Ok::<_, anyhow::Error>(input.next().await)
        } => frame?,
        status = child.wait() => {
            status.context("cannot wait for plugin process before ready")?;
            // The exit can be observed before the I/O driver makes an
            // already-written reply readable. Allow that reply through, but
            // don't wait for EOF from inherited handles. The original startup
            // deadline still bounds this read.
            timeout(STARTUP_EXIT_READ_GRACE, input.next()).await.unwrap_or(None)
        }
    };
    let line = match frame {
        Some(Ok(line)) => line,
        Some(Err(error)) => return Err(error).context("invalid initialization frame"),
        None => bail!(
            "plugin exited before ready: {plugin_program}; check the plugin executable, \
             credential reference and bind configuration"
        ),
    };
    let ready = decode_initialization_response(&line, id)?;
    if ready.plugin_type != "access" {
        bail!("unsupported plugin type");
    }
    if ready.endpoint.len() > 1024 || ready.endpoint.chars().any(char::is_control) {
        bail!("invalid reported plugin endpoint");
    }
    if ready.authentication.is_empty()
        || ready.authentication.len() > 64
        || !ready
            .authentication
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
    {
        bail!("invalid reported plugin authentication label");
    }
    anyhow::ensure!(
        child
            .try_wait()
            .context("cannot check plugin process status before ready")?
            .is_none(),
        "plugin exited before ready"
    );
    Ok(ready)
}

fn decode_initialization_response(line: &str, id: &Value) -> Result<PluginReady> {
    use serde_json::value::RawValue;

    // Serde defaults a missing key to None but preserves even a present null
    // as Some(RawValue). The derived struct still rejects duplicate keys.
    fn present_raw_value<'de, D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<&'de RawValue>, D::Error> {
        serde::Deserialize::deserialize(deserializer).map(Some)
    }
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Reply<'a> {
        jsonrpc: String,
        id: Value,
        #[serde(default, borrow, deserialize_with = "present_raw_value")]
        result: Option<&'a RawValue>,
        #[serde(default, borrow, deserialize_with = "present_raw_value")]
        error: Option<&'a RawValue>,
    }

    anyhow::ensure!(
        line.trim_start().starts_with('{'),
        "invalid initialization JSON object"
    );
    let reply: Reply<'_> = serde_json::from_str(line)
        .map_err(|_| anyhow::anyhow!("invalid initialization response"))?;
    anyhow::ensure!(
        reply.jsonrpc == "2.0"
            && &reply.id == id
            && (reply.result.is_some() != reply.error.is_some()),
        "plugin returned an unexpected initialization response"
    );
    if let Some(error) = reply.error {
        let code = serde_json::from_str::<Value>(error.get())
            .ok()
            .and_then(|value| value.get("code").and_then(Value::as_i64))
            .unwrap_or(-32603);
        bail!(
            "plugin initialization failed (code {code}); check its credential reference and bind configuration"
        );
    }
    let result = reply.result.context("plugin ready result missing")?.get();
    anyhow::ensure!(
        result.trim_start().starts_with('{'),
        "invalid plugin ready object"
    );
    // Preserve object keys through the envelope decode. Parsing into Value
    // first would hide repeated keys from the typed PluginReady validation.
    serde_json::from_str(result).map_err(|_| anyhow::anyhow!("invalid plugin ready contract"))
}

fn client_event_frame(core: &Core, instance: Uuid, event: wire::CoreEvent) -> Option<Value> {
    // Registration can have closed between the mutation and delivery. Do not
    // send another ingress's private metadata, including stale references.
    core.references(instance)
        .contains(&event.client_ref)
        .then(|| wire::notification("core.event", json!(event)))
}

async fn write_plugin_frames(
    mut output: Output,
    mut rx: mpsc::Receiver<Value>,
    connection: CancellationToken,
) {
    loop {
        tokio::select! {
            _ = connection.cancelled() => break,
            value = rx.recv() => {
                let Some(mut value) = value else { break; };
                let mut line = value.to_string();
                if line.len() > wire::MAX_FRAME_BYTES {
                    let Some(id) = value.get_mut("id") else { continue; };
                    line = wire::response_too_large_line(id.take());
                }
                if timeout(Duration::from_secs(5), output.send(line)).await.map_or(true, |r| r.is_err()) {
                    connection.cancel(); break;
                }
            }
        }
    }
}

async fn serve(
    mut plugin: Running,
    config: &Config,
    core: Arc<Core>,
    shutdown: CancellationToken,
    work: Arc<Semaphore>,
) -> ServeOutcome {
    let instance = plugin.instance;
    let operator = plugin.operator;
    let disconnected = CancellationToken::new();
    // A cancelled supervisor must close its transport even if dispatches
    // still hold queue senders. Don't leave the detached writer at recv().
    let _disconnect_on_drop = disconnected.clone().drop_guard();
    let (tx, rx) = mpsc::channel::<Value>(128);
    let writer = tokio::spawn(write_plugin_frames(plugin.output, rx, disconnected.clone()));
    let pending = Arc::new(Mutex::new(HashSet::<String>::new()));
    let mut events = core.events();
    let mut client_events = core.client_events();
    let explicit_requested = Arc::new(AsyncMutex::new(false));
    let restart_deadline = Arc::new(Mutex::new(None::<Instant>));
    let restart_notify = Arc::new(Notify::new());
    let shutdown_timeout = Duration::from_millis(config.ingress.shutdown_timeout_ms);
    let mut child_exited = false;
    let outcome: Result<()> = loop {
        tokio::select! {
            _ = shutdown.cancelled() => { core.shutdown(); break Ok(()); }
            _ = disconnected.cancelled() => break Err(anyhow::anyhow!("plugin write channel closed or stalled")),
            status = plugin.child.wait() => {
                child_exited = true;
                break Err(anyhow::anyhow!("plugin process exited ({})", status.map(|s| s.to_string()).unwrap_or_else(|_| "wait error".into())));
            }
            _ = restart_notify.notified() => {
                // The accepted response and the plugin.shutdown request are
                // already queued in the writer FIFO. Stop reading browser work
                // and let the supervisor enforce the exit deadline below.
                break Ok(());
            }
            event = events.recv() => {
                if let Ok(mut event) = event {
                    crate::providers::anthropic::scope_preview_event(&mut event, operator);
                    for client_ref in core.references(instance) {
                        // Slow live consumers can replay durable events by seq; do not block core work.
                        let _ = tx.try_send(wire::notification("core.event", json!(wire::CoreEvent { client_ref, event:event.clone() })));
                    }
                }
            }
            event = client_events.recv() => {
                if let Ok(event) = event
                    && let Some(frame) = client_event_frame(&core, instance, event)
                {
                    // Like session hints, this bounded stream may lose events.
                    // Clients also reconcile Grants and invalidate on reconnect.
                    let _ = tx.try_send(frame);
                }
            }
            frame = plugin.input.next() => {
                let line = match frame { Some(Ok(line)) => line, Some(Err(_)) => break Err(anyhow::anyhow!("invalid or oversized plugin frame")), None => break Err(anyhow::anyhow!("plugin transport read channel closed")) };
                let envelope: Value = match serde_json::from_str(&line) { Ok(v) => v, Err(_) => break Err(anyhow::anyhow!("plugin stdout contained invalid JSON")) };
                if wire::validate_request(&envelope).is_err() { break Err(anyhow::anyhow!("unexpected plugin bridge envelope")); }
                let method = envelope["method"].as_str().expect("validated").to_owned();
                let params = envelope.get("params").cloned().unwrap_or_else(|| json!({}));
                let id = envelope.get("id").cloned();
                let key = id.as_ref().map(Value::to_string);
                if let Some(key) = &key
                    && !pending.lock().unwrap_or_else(|e|e.into_inner()).insert(key.clone())
                { break Err(anyhow::anyhow!("duplicate outstanding plugin request id")); }
                if method == "rpc.dispatch" {
                    match work.clone().try_acquire_owned() {
                        Ok(permit) => {
                            let core = core.clone();
                            let tx = tx.clone();
                            let pending = pending.clone();
                            let alive = disconnected.clone();
                            let explicit = explicit_requested.clone();
                            let deadline_slot = restart_deadline.clone();
                            let notify = restart_notify.clone();
                            tokio::spawn(async move {
                                let result = core.handle_from_ingress(instance, &method, params.clone(), operator).await;
                                let restart = wire::request(
                                    format!("core:restart:{instance}"),
                                    "plugin.shutdown",
                                    json!({}),
                                );
                                if !alive.is_cancelled()
                                    && let Some(deadline) = forward_dispatch_result(
                                        &tx,
                                        id,
                                        &method,
                                        &params,
                                        result,
                                        restart,
                                        &explicit,
                                        shutdown_timeout,
                                        &alive,
                                    )
                                    .await
                                {
                                    *deadline_slot
                                        .lock()
                                        .unwrap_or_else(|error| error.into_inner()) = Some(deadline);
                                    notify.notify_one();
                                }
                                if let Some(key) = key { pending.lock().unwrap_or_else(|e|e.into_inner()).remove(&key); }
                                drop(permit);
                            });
                        }
                        Err(_) => {
                            if let Some(id) = id { send_response(&tx,id,Err(RpcError::new(wire::BUSY,"core request queue is busy")),&disconnected).await; }
                            if let Some(key) = key { pending.lock().unwrap_or_else(|e|e.into_inner()).remove(&key); }
                        }
                    }
                } else {
                    let result = core.handle(instance, &method, params).await;
                    if let Some(id) = id { send_response(&tx,id,result,&disconnected).await; }
                    if let Some(key) = key { pending.lock().unwrap_or_else(|e|e.into_inner()).remove(&key); }
                }
            }
        }
    };
    // A dispatch holds this lock until its accepted response and shutdown have
    // both been queued, or until a failed send has rolled the intent back.
    // This closes the child-exit/send-failure race at the supervisor boundary.
    let explicit_guard = explicit_requested.lock().await;
    let explicit_restart = *explicit_guard && !shutdown.is_cancelled();
    // The supervisor reclaims this instance once its owned process is reaped.
    if shutdown.is_cancelled() {
        // Preserve the existing global-shutdown handshake unless an explicit
        // restart already queued the same request behind its accepted response.
        if !*explicit_guard {
            let _ = timeout(
                shutdown_timeout,
                tx.send(wire::request("core:shutdown", "plugin.shutdown", json!({}))),
            )
            .await;
        }
        if !child_exited
            && timeout(shutdown_timeout, plugin.child.wait())
                .await
                .is_err()
        {
            let _ = plugin.child.kill().await;
        }
    } else if explicit_restart {
        if !child_exited {
            let deadline = *restart_deadline
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            let deadline = deadline.unwrap_or_else(|| Instant::now() + shutdown_timeout);
            let now = Instant::now();
            if now < deadline {
                if timeout(deadline - now, plugin.child.wait()).await.is_err() {
                    disconnected.cancel();
                    let _ = plugin.child.kill().await;
                }
            } else {
                disconnected.cancel();
                let _ = plugin.child.kill().await;
            }
        }
    } else if !child_exited {
        let _ = plugin.child.kill().await;
    }
    let _ = plugin.child.wait().await;
    disconnected.cancel();
    writer.abort();
    ServeOutcome {
        result: outcome,
        explicit_restart,
    }
}
async fn send_response(
    tx: &mpsc::Sender<Value>,
    id: Value,
    result: Result<Value, RpcError>,
    disconnected: &CancellationToken,
) -> bool {
    let message = match result {
        Ok(result) => wire::success(id, result),
        Err(error) => wire::failure(id, error),
    };
    send_value(tx, message, disconnected).await
}

async fn send_value(
    tx: &mpsc::Sender<Value>,
    value: Value,
    disconnected: &CancellationToken,
) -> bool {
    if timeout(Duration::from_secs(5), tx.send(value))
        .await
        .map_or(true, |result| result.is_err())
    {
        disconnected.cancel();
        false
    } else {
        true
    }
}

/// Core validated the forwarded response. Only an explicit plugin.restart with
/// response.result.accepted=true may trigger host-side action: a business
/// error, another method, a direct outer method, or an accepted response for a
/// different request id must never restart anything.
fn accepted_explicit_restart(
    method: &str,
    params: &Value,
    result: &Result<Value, RpcError>,
) -> bool {
    if method != "rpc.dispatch" {
        return false;
    }
    let Ok(result) = result else {
        return false;
    };
    let Some(response) = result.get("response") else {
        return false;
    };
    match params.get("request") {
        Some(Value::Array(requests)) => requests.iter().any(|request| {
            request_is_explicit_restart(request)
                && response_for(request, response).is_some_and(accepted_response)
        }),
        Some(request @ Value::Object(_)) => {
            request_is_explicit_restart(request)
                && response_for(request, response).is_some_and(accepted_response)
        }
        _ => false,
    }
}

fn request_is_explicit_restart(request: &Value) -> bool {
    request.get("method").and_then(Value::as_str) == Some("plugin.restart")
}

fn response_for<'a>(request: &Value, response: &'a Value) -> Option<&'a Value> {
    let id = request.get("id")?;
    match response {
        Value::Array(items) => items
            .iter()
            .find(|item| item.get("id").is_some_and(|value| value == id)),
        Value::Object(_) => response
            .get("id")
            .is_some_and(|value| value == id)
            .then_some(response),
        _ => None,
    }
}

fn accepted_response(response: &Value) -> bool {
    response.get("error").is_none()
        && response
            .get("result")
            .and_then(|result| result.get("accepted"))
            .and_then(Value::as_bool)
            == Some(true)
}

/// Enqueue the forwarded response first and, only when Core proved an explicit
/// restart was accepted, the plugin.shutdown request immediately behind it in
/// the same writer FIFO. Returns the shutdown deadline only when both entries
/// were queued, so an RPC error can never be mistaken for acceptance.
#[allow(clippy::too_many_arguments)]
async fn forward_dispatch_result(
    tx: &mpsc::Sender<Value>,
    id: Option<Value>,
    method: &str,
    params: &Value,
    result: Result<Value, RpcError>,
    restart_request: Value,
    explicit_restart: &AsyncMutex<bool>,
    shutdown_timeout: Duration,
    disconnected: &CancellationToken,
) -> Option<Instant> {
    let accepted = accepted_explicit_restart(method, params, &result);
    let id = id?;
    // Serialize the final supervisor decision with the two queue operations.
    // The intent is visible before shutdown can reach the plugin, but is rolled
    // back before this guard is released if the shutdown cannot be queued.
    let mut explicit_guard = if accepted {
        Some(explicit_restart.lock().await)
    } else {
        None
    };
    let message = match result {
        Ok(result) => wire::success(id, result),
        Err(error) => wire::failure(id, error),
    };
    if !send_value(tx, message, disconnected).await {
        return None;
    }
    if !accepted {
        return None;
    }
    // Record the explicit intent before the plugin can observe the shutdown
    // request, so even an immediate exit is reclaimed as a requested restart.
    let explicit_guard = explicit_guard.as_mut().expect("accepted restart guard");
    let previously_committed = **explicit_guard;
    **explicit_guard = true;
    if !send_value(tx, restart_request, disconnected).await {
        // Another accepted dispatch may already have committed the restart.
        // A later failed send must not erase that earlier commitment.
        **explicit_guard = previously_committed;
        return None;
    }
    Some(Instant::now() + shutdown_timeout)
}
fn safe_endpoint(endpoint: &str) -> &str {
    if endpoint.contains(['@', '?', '#']) || endpoint.chars().any(char::is_control) {
        "<endpoint contains private or invalid components>"
    } else {
        endpoint
    }
}

#[cfg(test)]
#[path = "../tests/unit/host.rs"]
mod tests;
