//! Tauri shell for the Progressive Agent desktop client.
//!
//! Phase 1 scope: runtime staging, Core process supervision, one-time token,
//! automatic login and the main WebView. The UI remains the existing WebUI;
//! the shell exposes no Tauri IPC to the page.

use std::ffi::OsStr;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use progressive_agent_desktop_core as shell;
use reqwest::blocking::Client;
use shell::{
    CoreProcess, CoreSpec, DEFAULT_IDLE_TIMEOUT_SECONDS, DesktopLogger, DesktopPaths,
    InstanceState, LoginStatus, PreparedRuntime, RestartBudget, SecretToken, SessionCookie,
    classify_login_status, login_body, login_origin, origin_for, parse_health, probe_instance_lock,
    reserve_loopback_port, session_cookie_from_headers,
};
use tauri::webview::cookie::{Cookie, SameSite};
use tauri::{AppHandle, Manager, RunEvent, WebviewUrl, WebviewWindowBuilder};
use url::Url;

const HEALTH_TIMEOUT: Duration = Duration::from_secs(30);
const STARTUP_ATTEMPTS: usize = 3;
const SHUTDOWN_GRACE: Duration = Duration::from_secs(10);
const STARTUP_RETRY_GRACE: Duration = Duration::from_secs(5);
const CRASH_ATTEMPTS: usize = 3;

#[derive(Default)]
struct ShellState {
    origin: Mutex<Option<String>>,
    process: Mutex<Option<CoreProcess>>,
    logger: Mutex<Option<Arc<DesktopLogger>>>,
    shutting_down: AtomicBool,
}

impl ShellState {
    fn set_logger(&self, logger: Arc<DesktopLogger>) {
        if let Ok(mut slot) = self.logger.lock() {
            *slot = Some(logger);
        }
    }

    fn log(&self, level: &str, message: &str) {
        if let Ok(slot) = self.logger.lock()
            && let Some(logger) = slot.as_ref()
        {
            logger.log(level, message);
        }
    }

    fn set_origin(&self, origin: String) {
        if let Ok(mut slot) = self.origin.lock() {
            *slot = Some(origin);
        }
    }

    fn set_process(&self, process: CoreProcess) {
        if self.shutting_down() {
            let mut process = process;
            let _ = process.shutdown(STARTUP_RETRY_GRACE);
            return;
        }
        let previous = self
            .process
            .lock()
            .ok()
            .and_then(|mut slot| slot.replace(process));
        if let Some(mut previous) = previous {
            let _ = previous.shutdown(STARTUP_RETRY_GRACE);
        }
    }

    fn take_process(&self) -> Option<CoreProcess> {
        self.process.lock().ok().and_then(|mut slot| slot.take())
    }

    fn poll_exit(&self) -> Result<Option<std::process::ExitStatus>, String> {
        let mut slot = self
            .process
            .lock()
            .map_err(|_| "Core process lock is poisoned".to_owned())?;
        match slot.as_mut() {
            Some(process) => process.try_wait().map_err(|error| error.to_string()),
            None => Ok(None),
        }
    }

    fn shutting_down(&self) -> bool {
        self.shutting_down.load(Ordering::SeqCst)
    }

    fn shutdown(&self) {
        if self.shutting_down.swap(true, Ordering::SeqCst) {
            return;
        }
        self.log("info", "desktop shell exiting; stopping Core");
        if let Some(mut process) = self.take_process() {
            let _ = process.shutdown(SHUTDOWN_GRACE);
        }
    }
}

pub fn run() {
    let state = Arc::new(ShellState::default());
    let setup_state = state.clone();
    let tray_available = Arc::new(AtomicBool::new(false));
    let close_tray_available = tray_available.clone();
    let app = tauri::Builder::default()
        // Must be registered before any other plugin. A second launch only
        // focuses the existing window; it never starts another Core.
        .plugin(tauri_plugin_single_instance::init(|app, _argv, _cwd| {
            show_main_window(app);
        }))
        .manage(state.clone())
        .on_window_event(move |window, event| {
            if let tauri::WindowEvent::CloseRequested { api, .. } = event
                && close_tray_available.load(Ordering::SeqCst)
            {
                // With a visible tray the window can be hidden safely; the tray
                // menu is the only path that stops Core.
                api.prevent_close();
                let _ = window.hide();
            }
        })
        .setup(move |app| {
            let navigation_state = setup_state.clone();
            let _window =
                WebviewWindowBuilder::new(app, "main", WebviewUrl::App("index.html".into()))
                    .title("Progressive Agent")
                    .inner_size(1280.0, 820.0)
                    .min_inner_size(1024.0, 700.0)
                    .visible(true)
                    .on_navigation(move |url| {
                        let origin = navigation_state
                            .origin
                            .lock()
                            .ok()
                            .and_then(|origin| origin.clone());
                        match shell::navigation_decision(url, origin.as_deref()) {
                            shell::NavigationDecision::Allow => true,
                            shell::NavigationDecision::OpenExternal => {
                                open_external(url.as_str());
                                false
                            }
                            shell::NavigationDecision::Deny => false,
                        }
                    })
                    .build()?;
            let setup_tray_state = tray_available.clone();
            if let Err(error) = setup_tray(app, &setup_tray_state) {
                eprintln!("desktop: cannot create tray icon: {error}");
            }
            let handle = app.handle().clone();
            let startup_state = setup_state.clone();
            std::thread::Builder::new()
                .name("desktop-supervisor".into())
                .spawn(move || {
                    start_backend(handle, startup_state);
                    // Linux PR_SET_PDEATHSIG is tied to the thread that
                    // created Core, not to the whole process. If this thread
                    // exits after startup, Core would receive SIGTERM even
                    // though the desktop is still running. Park until the
                    // shell process exits; the main thread handles shutdown.
                    loop {
                        std::thread::park();
                    }
                })?;
            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("cannot build the Progressive Agent desktop shell");
    app.run(move |_, event| {
        if matches!(event, RunEvent::Exit) {
            state.shutdown();
        }
    });
}

fn setup_tray(app: &tauri::App, available: &AtomicBool) -> tauri::Result<()> {
    use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
    use tauri::tray::TrayIconBuilder;

    let show = MenuItem::with_id(app, "tray-show", "显示主窗口", true, None::<&str>)?;
    let logs = MenuItem::with_id(app, "tray-logs", "打开日志目录", true, None::<&str>)?;
    let version = MenuItem::with_id(
        app,
        "tray-version",
        format!("版本 {}", env!("CARGO_PKG_VERSION")),
        false,
        None::<&str>,
    )?;
    let quit = MenuItem::with_id(app, "tray-quit", "退出", true, None::<&str>)?;
    let menu = Menu::with_items(
        app,
        &[
            &show,
            &logs,
            &PredefinedMenuItem::separator(app)?,
            &version,
            &quit,
        ],
    )?;
    let data_dir = DesktopPaths::from_process_environment()
        .ok()
        .map(|paths| paths.data_dir);
    TrayIconBuilder::with_id("main")
        .icon(tauri::image::Image::from_bytes(include_bytes!(
            "../icons/32x32.png"
        ))?)
        .tooltip("Progressive Agent")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(move |app, event| {
            if event.id() == "tray-show" {
                show_main_window(app);
            } else if event.id() == "tray-logs" {
                if let Some(path) = data_dir.as_deref() {
                    let core_logs = path.join("logs");
                    open_path(if core_logs.is_dir() { &core_logs } else { path });
                }
            } else if event.id() == "tray-quit" {
                app.exit(0);
            }
        })
        .build(app)?;
    available.store(true, Ordering::SeqCst);
    Ok(())
}

fn show_main_window(app: &AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.show();
        let _ = window.set_focus();
    }
}

fn start_backend(handle: AppHandle, state: Arc<ShellState>) {
    let paths = match DesktopPaths::from_process_environment() {
        Ok(paths) => paths,
        Err(error) => {
            show_error(&handle, &state, &format!("无法确定 Core 数据目录：{error}"));
            return;
        }
    };
    if let Err(error) = paths.ensure() {
        show_error(&handle, &state, &format!("无法创建 Core 数据目录：{error}"));
        return;
    }
    match DesktopLogger::open(&paths.log_file) {
        Ok(logger) => state.set_logger(Arc::new(logger)),
        Err(error) => eprintln!("desktop: cannot open desktop.log: {error}"),
    }
    state.log(
        "info",
        &format!(
            "desktop shell starting; data_dir={} version={}",
            paths.data_dir.display(),
            env!("CARGO_PKG_VERSION")
        ),
    );
    if state.shutting_down() {
        return;
    }
    match probe_instance_lock(&paths.data_dir) {
        Ok(InstanceState::InUse) => {
            show_error(
                &handle,
                &state,
                "已有 Core 正在使用该数据目录。请先关闭现有实例，再启动桌面端。",
            );
            return;
        }
        Ok(InstanceState::Unknown) => {
            state.log(
                "warn",
                "instance lock probe was inconclusive; starting Core",
            );
        }
        Ok(InstanceState::Available) => {}
        Err(error) => {
            state.log(
                "warn",
                &format!("instance lock probe failed; starting Core anyway: {error}"),
            );
        }
    }

    let resource_dir = match handle.path().resource_dir() {
        Ok(path) => path,
        Err(error) => {
            show_error(&handle, &state, &format!("无法解析安装资源目录：{error}"));
            return;
        }
    };
    let runtime_source = std::env::var_os("PA_DESKTOP_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| resource_dir.join("runtime"));
    let runtime = match shell::prepare_runtime(&runtime_source, &paths.data_home) {
        Ok(runtime) => runtime,
        Err(error) => {
            show_error(
                &handle,
                &state,
                &format!(
                    "桌面运行时资源不可用：{error}。请确认已执行 desktop/scripts/stage-runtime.sh，或重新安装应用。"
                ),
            );
            return;
        }
    };
    state.log(
        "info",
        &format!(
            "runtime ready; version={} copied={} root={}",
            runtime.version,
            runtime.copied,
            runtime.root.display()
        ),
    );

    let client = match Client::builder()
        .timeout(Duration::from_secs(3))
        .redirect(reqwest::redirect::Policy::none())
        .build()
    {
        Ok(client) => client,
        Err(error) => {
            show_error(
                &handle,
                &state,
                &format!("无法创建本地 HTTP 客户端：{error}"),
            );
            return;
        }
    };
    // Startup failures and runtime crashes have separate budgets. Startup
    // failures get three port/token attempts; runtime crashes get at most three
    // restarts (1s/2s/4s) for the lifetime of this shell process.
    let mut crashes = RestartBudget::new(CRASH_ATTEMPTS);
    loop {
        let mut startup_retry = RestartBudget::new(STARTUP_ATTEMPTS - 1);
        let mut started = false;
        for attempt in 1..=STARTUP_ATTEMPTS {
            if state.shutting_down() {
                return;
            }
            match start_once(&handle, &state, &paths, &runtime, &client) {
                Ok(()) => {
                    started = true;
                    break;
                }
                Err(StartupError::Fatal(message)) => {
                    state.log("error", &message);
                    show_error(&handle, &state, &message);
                    stop_process(&state);
                    return;
                }
                Err(StartupError::Retry(message)) => {
                    state.log(
                        "warn",
                        &format!("startup attempt {attempt}/{STARTUP_ATTEMPTS} failed: {message}"),
                    );
                    stop_process(&state);
                    let Some(delay) = startup_retry.next_delay() else {
                        show_error(
                            &handle,
                            &state,
                            &format!(
                                "Core 启动失败：{message}。请查看日志 {}。",
                                paths.log_file.display()
                            ),
                        );
                        return;
                    };
                    if !sleep_unless_shutdown(&state, delay) {
                        return;
                    }
                }
            }
        }
        if !started {
            return;
        }
        match monitor_core(&state) {
            MonitorOutcome::ShuttingDown => return,
            MonitorOutcome::Error(message) => {
                state.log("error", &message);
                show_error(&handle, &state, &message);
                stop_process(&state);
                return;
            }
            MonitorOutcome::Exited(status) => {
                state.log(
                    "error",
                    &format!("Core exited unexpectedly ({status}); preparing a restart"),
                );
                stop_process(&state);
                let Some(delay) = crashes.next_delay() else {
                    show_error(
                        &handle,
                        &state,
                        &format!(
                            "Core 连续崩溃，桌面端已停止自动重启。请查看日志 {}。",
                            paths.log_file.display()
                        ),
                    );
                    return;
                };
                state.log("warn", &format!("restarting Core in {}s", delay.as_secs()));
                if !sleep_unless_shutdown(&state, delay) {
                    return;
                }
            }
        }
    }
}

enum MonitorOutcome {
    Exited(std::process::ExitStatus),
    ShuttingDown,
    Error(String),
}

fn monitor_core(state: &ShellState) -> MonitorOutcome {
    loop {
        if state.shutting_down() {
            return MonitorOutcome::ShuttingDown;
        }
        match state.poll_exit() {
            Ok(Some(status)) => return MonitorOutcome::Exited(status),
            Ok(None) => {}
            Err(error) => {
                return MonitorOutcome::Error(format!("无法监视 Core 进程：{error}"));
            }
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

enum StartupError {
    /// Retrying cannot help (authentication failure, malformed install).
    Fatal(String),
    /// A fresh port/token or a Core restart may help.
    Retry(String),
}

fn start_once(
    handle: &AppHandle,
    state: &Arc<ShellState>,
    paths: &DesktopPaths,
    runtime: &PreparedRuntime,
    client: &Client,
) -> std::result::Result<(), StartupError> {
    let port = reserve_loopback_port()
        .map_err(|error| StartupError::Retry(format!("cannot reserve a loopback port: {error}")))?;
    let token = SecretToken::generate()
        .map_err(|error| StartupError::Retry(format!("cannot generate ingress token: {error}")))?;
    let current_dir = std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .unwrap_or_else(|| paths.data_dir.clone());
    let spec = CoreSpec {
        executable: runtime.core.clone(),
        args: Vec::new(),
        data_dir: paths.data_dir.clone(),
        current_dir,
        port,
        idle_timeout_seconds: DEFAULT_IDLE_TIMEOUT_SECONDS,
        token: &token,
    };
    state.log(
        "info",
        &format!(
            "starting Core on 127.0.0.1:{port} (ingress access, idle timeout {DEFAULT_IDLE_TIMEOUT_SECONDS}s)"
        ),
    );
    let process = CoreProcess::spawn(spec)
        .map_err(|error| StartupError::Retry(format!("cannot start Core: {error}")))?;
    state.set_process(process);
    if state.shutting_down() {
        return Err(StartupError::Fatal("desktop is shutting down".into()));
    }

    let health = match wait_ready(client, port, state) {
        Ok(health) => health,
        Err(ReadyError::Cancelled) => {
            return Err(StartupError::Fatal("desktop is shutting down".into()));
        }
        Err(ReadyError::Exited(status, detail)) => {
            let instance = stderr_tail_mentions(
                &paths.data_dir,
                "storage is already locked by another instance",
            );
            if instance {
                return Err(StartupError::Fatal(
                    "已有 Core 正在使用该数据目录。请先关闭现有实例，再启动桌面端。".into(),
                ));
            }
            let status = status
                .map(|status| status.to_string())
                .unwrap_or_else(|| "unknown".into());
            return Err(StartupError::Retry(format!(
                "Core exited before becoming ready ({status}): {detail}"
            )));
        }
        Err(ReadyError::Timeout) => {
            return Err(StartupError::Retry(
                "Core did not report ready within 30 seconds".into(),
            ));
        }
        Err(ReadyError::Malformed(message)) => {
            return Err(StartupError::Retry(format!(
                "Core health endpoint was malformed: {message}"
            )));
        }
    };
    state.log(
        "info",
        &format!(
            "Core is ready; version={}",
            health.version.as_deref().unwrap_or("unknown")
        ),
    );

    let session = match login(client, port, token.expose(), state) {
        Ok(session) => session,
        Err(LoginError::Fatal(message)) => return Err(StartupError::Fatal(message)),
        Err(LoginError::Retry(message)) => return Err(StartupError::Retry(message)),
    };
    let origin = origin_for(port);
    state.set_origin(origin.clone());
    let window_handle = handle.clone();
    let error_state = state.clone();
    let navigation_origin = origin.clone();
    if let Err(error) = handle.run_on_main_thread(move || {
        let Some(window) = window_handle.get_webview_window("main") else {
            show_error_via_handle(
                &window_handle,
                &error_state,
                "主窗口不存在，无法完成自动登录",
            );
            return;
        };
        let cookie = Cookie::build((session.name, session.value))
            .domain("127.0.0.1")
            .path("/")
            .http_only(true)
            .same_site(SameSite::Strict)
            .secure(false)
            .build();
        if let Err(error) = window.set_cookie(cookie) {
            show_error_in_window(
                &window,
                &error_state,
                &format!(
                    "无法把登录 Cookie 写入 WebView：{error}。请重启应用；若持续失败，请提交日志。"
                ),
            );
            return;
        }
        let url = match Url::parse(&navigation_origin) {
            Ok(url) => url,
            Err(error) => {
                show_error_in_window(
                    &window,
                    &error_state,
                    &format!("内部错误：无法解析 WebUI 地址：{error}"),
                );
                return;
            }
        };
        if let Err(error) = window.navigate(url) {
            show_error_in_window(&window, &error_state, &format!("无法打开 WebUI：{error}"));
        }
    }) {
        return Err(StartupError::Fatal(format!(
            "cannot schedule the WebView login: {error}"
        )));
    }
    state.log("info", "session established; WebUI navigation scheduled");
    Ok(())
}

enum ReadyError {
    Cancelled,
    Exited(Option<std::process::ExitStatus>, String),
    Timeout,
    Malformed(String),
}

fn wait_ready(
    client: &Client,
    port: u16,
    state: &ShellState,
) -> std::result::Result<shell::auth::Health, ReadyError> {
    let url = format!("{}/healthz", origin_for(port));
    let deadline = Instant::now() + HEALTH_TIMEOUT;
    loop {
        if state.shutting_down() {
            return Err(ReadyError::Cancelled);
        }
        match state.poll_exit() {
            Ok(Some(status)) => {
                return Err(ReadyError::Exited(
                    Some(status),
                    "Core exited while waiting for readiness".into(),
                ));
            }
            Ok(None) => {}
            Err(error) => return Err(ReadyError::Exited(None, error)),
        }
        if Instant::now() >= deadline {
            return Err(ReadyError::Timeout);
        }
        if let Ok(response) = client.get(&url).send() {
            let mut body = Vec::new();
            if response.take(64 * 1024).read_to_end(&mut body).is_ok() {
                match parse_health(&body) {
                    Ok(health) if health.ready => return Ok(health),
                    Ok(_) => {}
                    Err(error) => {
                        return Err(ReadyError::Malformed(error.to_string()));
                    }
                }
            }
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        std::thread::sleep(Duration::from_millis(200).min(remaining));
    }
}

enum LoginError {
    Fatal(String),
    Retry(String),
}

fn login(
    client: &Client,
    port: u16,
    token: &str,
    state: &ShellState,
) -> std::result::Result<SessionCookie, LoginError> {
    let url = format!("{}/api/login", origin_for(port));
    let origin = login_origin(port);
    let body = login_body(token);
    let mut rate_limit_retried = false;
    let mut not_ready_retried = false;
    loop {
        if state.shutting_down() {
            return Err(LoginError::Fatal("desktop is shutting down".into()));
        }
        let response = client
            .post(&url)
            .header("Origin", &origin)
            .header("Content-Type", "application/json")
            .body(body.clone())
            .send()
            .map_err(|error| LoginError::Retry(format!("login request failed: {error}")))?;
        let status = classify_login_status(response.status().as_u16());
        match status {
            LoginStatus::Success => {
                let headers: Vec<String> = response
                    .headers()
                    .get_all(reqwest::header::SET_COOKIE)
                    .iter()
                    .filter_map(|value| value.to_str().ok().map(str::to_owned))
                    .collect();
                return session_cookie_from_headers(&headers).ok_or_else(|| {
                    LoginError::Retry(
                        "login succeeded but the response carried no recognized session cookie"
                            .into(),
                    )
                });
            }
            LoginStatus::Unauthorized => {
                return Err(LoginError::Fatal(
                    "Core 拒绝了自动登录凭据。请重启应用；若持续失败，请提交日志。".into(),
                ));
            }
            LoginStatus::RateLimited if !rate_limit_retried => {
                rate_limit_retried = true;
                if !sleep_unless_shutdown(state, Duration::from_secs(2)) {
                    return Err(LoginError::Fatal("desktop is shutting down".into()));
                }
            }
            LoginStatus::RateLimited => {
                return Err(LoginError::Fatal(
                    "自动登录被限速。请等待后重启应用。".into(),
                ));
            }
            LoginStatus::NotReady if !not_ready_retried => {
                not_ready_retried = true;
                if !sleep_unless_shutdown(state, Duration::from_millis(500)) {
                    return Err(LoginError::Fatal("desktop is shutting down".into()));
                }
            }
            LoginStatus::NotReady => {
                return Err(LoginError::Retry(
                    "Core reported ready but login is still unavailable".into(),
                ));
            }
            LoginStatus::Other(code) => {
                return Err(LoginError::Fatal(format!(
                    "自动登录返回未预期的 HTTP {code}"
                )));
            }
        }
    }
}

fn stop_process(state: &ShellState) {
    if let Some(mut process) = state.take_process() {
        state.log(
            "info",
            "stopping Core after an unsuccessful startup attempt",
        );
        let _ = process.shutdown(STARTUP_RETRY_GRACE);
    }
}

fn sleep_unless_shutdown(state: &ShellState, duration: Duration) -> bool {
    let deadline = Instant::now() + duration;
    loop {
        if state.shutting_down() {
            return false;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return true;
        }
        std::thread::sleep(remaining.min(Duration::from_millis(100)));
    }
}

fn stderr_tail_mentions(data_dir: &Path, needle: &str) -> bool {
    let path = data_dir.join("core.stderr.log");
    let Ok(mut file) = std::fs::File::open(path) else {
        return false;
    };
    let Ok(metadata) = file.metadata() else {
        return false;
    };
    let start = metadata.len().saturating_sub(64 * 1024);
    if file.seek(SeekFrom::Start(start)).is_err() {
        return false;
    }
    let mut tail = Vec::new();
    if file.take(64 * 1024).read_to_end(&mut tail).is_err() {
        return false;
    }
    String::from_utf8_lossy(&tail).contains(needle)
}

fn open_external(url: &str) {
    open_with_xdg_open(OsStr::new(url));
}

fn open_path(path: &Path) {
    open_with_xdg_open(path.as_os_str());
}

fn open_with_xdg_open(target: &OsStr) {
    match std::process::Command::new("xdg-open")
        .arg(target)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(mut child) => {
            let _ = std::thread::Builder::new()
                .name("open-external".into())
                .spawn(move || {
                    let _ = child.wait();
                });
        }
        Err(error) => eprintln!("desktop: cannot open external link: {error}"),
    }
}

fn show_error(handle: &AppHandle, state: &Arc<ShellState>, message: &str) {
    show_error_via_handle(handle, state, message);
}

fn show_error_via_handle(handle: &AppHandle, state: &Arc<ShellState>, message: &str) {
    let main_handle = handle.clone();
    let message = message.to_owned();
    let state = state.clone();
    let _ = handle.run_on_main_thread(move || {
        if let Some(window) = main_handle.get_webview_window("main") {
            show_error_in_window(&window, &state, &message);
        }
    });
}

fn show_error_in_window(window: &tauri::WebviewWindow, state: &ShellState, message: &str) {
    state.log("error", message);
    let literal =
        serde_json::to_string(message).unwrap_or_else(|_| "\"桌面端启动失败\"".to_owned());
    let script =
        format!("window.__desktopStartupError && window.__desktopStartupError({literal});");
    if let Err(error) = window.eval(&script) {
        eprintln!("desktop: cannot display startup error in the WebView: {error}");
    }
}
