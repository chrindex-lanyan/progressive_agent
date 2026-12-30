//! Tauri shell for the Progressive Agent desktop client.
//!
//! Supervises the bundled Core and WebUI ingress on an ephemeral loopback port
//! with a one-time token, single-instance activation, tray lifecycle, bounded
//! crash restarts, download save dialogs and copyable error UX. The UI remains
//! the existing WebUI; the shell exposes no Tauri IPC to the page.

#[cfg(windows)]
mod browser_host;
#[cfg(windows)]
mod browser_view;
mod dialog;
#[cfg(target_os = "linux")]
mod linux_clipboard;
#[cfg(target_os = "linux")]
mod linux_graphics;

use std::ffi::OsString;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(target_os = "linux")]
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use progressive_agent_desktop_core as shell;
use reqwest::blocking::Client;
use shell::{
    CliAction, CoreProcess, CoreSpec, DEFAULT_IDLE_TIMEOUT_SECONDS, DESKTOP_BOOT_CLOAK_SCRIPT,
    DesktopLogger, DesktopPaths, InstanceState, LaunchOptions, LoginStatus, OpenTargetKind,
    PreparedRuntime, RestartBudget, SecretToken, SessionCookie, build_core_args,
    build_fallback_login_script, classify_login_status, file_len_or_zero, format_open_failure,
    login_body, login_origin, open_external_target, origin_for, parse_args, parse_health,
    probe_instance_lock, read_tail_since, reserve_loopback_port, sanitize_window_title,
    session_cookie_from_headers, single_instance_conflict_notice, stderr_indicates_instance_in_use,
    suggested_download_filename,
};
#[cfg(not(any(target_os = "linux", windows)))]
use tauri::webview::DownloadEvent;
#[cfg(not(target_os = "linux"))]
use tauri::webview::cookie::{Cookie, SameSite};
use tauri::webview::{NewWindowResponse, PageLoadEvent};
use tauri::{AppHandle, Manager, RunEvent, WebviewUrl, WebviewWindowBuilder};
use url::Url;

const HEALTH_TIMEOUT: Duration = Duration::from_secs(30);
const STARTUP_ATTEMPTS: usize = 3;
const SHUTDOWN_GRACE: Duration = Duration::from_secs(10);
const STARTUP_RETRY_GRACE: Duration = Duration::from_secs(5);
const CRASH_ATTEMPTS: usize = 3;
const STDERR_SCAN_LIMIT: u64 = 64 * 1024;

struct ShellState {
    launch: LaunchOptions,
    #[cfg(target_os = "linux")]
    graphics: shell::GraphicsStartup,
    origin: Mutex<Option<String>>,
    data_dir: Mutex<Option<PathBuf>>,
    process: Mutex<Option<CoreProcess>>,
    logger: Mutex<Option<Arc<DesktopLogger>>>,
    pending_startup_error: Mutex<Option<String>>,
    fallback_login: Mutex<Option<(String, SecretToken)>>,
    cancelled_downloads: Mutex<Vec<String>>,
    splash_ready: AtomicBool,
    #[cfg(windows)]
    windows_controls_ready: AtomicBool,
    webui_loaded: AtomicBool,
    fatal_error: AtomicBool,
    confirming_close: AtomicBool,
    shutting_down: AtomicBool,
}

impl ShellState {
    fn new(
        launch: LaunchOptions,
        #[cfg(target_os = "linux")] graphics: shell::GraphicsStartup,
    ) -> Self {
        Self {
            launch,
            #[cfg(target_os = "linux")]
            graphics,
            origin: Mutex::new(None),
            data_dir: Mutex::new(None),
            process: Mutex::new(None),
            logger: Mutex::new(None),
            pending_startup_error: Mutex::new(None),
            fallback_login: Mutex::new(None),
            cancelled_downloads: Mutex::new(Vec::new()),
            splash_ready: AtomicBool::new(false),
            #[cfg(windows)]
            windows_controls_ready: AtomicBool::new(false),
            webui_loaded: AtomicBool::new(false),
            fatal_error: AtomicBool::new(false),
            confirming_close: AtomicBool::new(false),
            shutting_down: AtomicBool::new(false),
        }
    }
    #[cfg(windows)]
    fn mark_windows_controls_ready(&self) {
        self.windows_controls_ready.store(true, Ordering::SeqCst);
    }

    #[cfg(windows)]
    fn windows_controls_ready(&self) -> bool {
        self.windows_controls_ready.load(Ordering::SeqCst)
    }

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

    fn set_data_dir(&self, data_dir: PathBuf) {
        if let Ok(mut slot) = self.data_dir.lock() {
            *slot = Some(data_dir);
        }
    }

    fn data_dir(&self) -> Option<PathBuf> {
        self.data_dir
            .lock()
            .ok()
            .and_then(|slot| slot.clone())
            .or_else(|| {
                DesktopPaths::from_launch_options(&self.launch)
                    .ok()
                    .map(|paths| paths.data_dir)
            })
    }

    fn set_origin(&self, origin: String) {
        if let Ok(mut slot) = self.origin.lock() {
            *slot = Some(origin);
        }
    }

    fn origin(&self) -> Option<String> {
        self.origin.lock().ok().and_then(|slot| slot.clone())
    }

    fn set_pending_startup_error(&self, message: String) {
        if let Ok(mut slot) = self.pending_startup_error.lock() {
            *slot = Some(message);
        }
    }

    fn take_pending_startup_error(&self) -> Option<String> {
        self.pending_startup_error
            .lock()
            .ok()
            .and_then(|mut slot| slot.take())
    }

    fn set_fallback_login(&self, origin: String, token: SecretToken) {
        if let Ok(mut slot) = self.fallback_login.lock() {
            *slot = Some((origin, token));
        }
    }

    fn clear_fallback_login(&self) {
        if let Ok(mut slot) = self.fallback_login.lock() {
            *slot = None;
        }
    }

    fn take_fallback_login(&self) -> Option<(String, SecretToken)> {
        self.fallback_login
            .lock()
            .ok()
            .and_then(|mut slot| slot.take())
    }

    fn mark_splash_ready(&self) {
        self.splash_ready.store(true, Ordering::SeqCst);
    }

    fn reset_splash_ready(&self) {
        self.splash_ready.store(false, Ordering::SeqCst);
    }

    fn splash_ready(&self) -> bool {
        self.splash_ready.load(Ordering::SeqCst)
    }

    fn mark_webui_loaded(&self) {
        self.webui_loaded.store(true, Ordering::SeqCst);
        let _ = self.take_pending_startup_error();
    }

    fn webui_loaded(&self) -> bool {
        self.webui_loaded.load(Ordering::SeqCst)
    }

    #[cfg_attr(windows, allow(dead_code))]
    fn mark_download_cancelled(&self, url: &Url) {
        if let Ok(mut list) = self.cancelled_downloads.lock() {
            if list.len() >= 16 {
                list.remove(0);
            }
            list.push(url.as_str().to_owned());
        }
    }

    #[cfg_attr(windows, allow(dead_code))]
    fn take_download_cancelled(&self, url: &Url) -> bool {
        if let Ok(mut list) = self.cancelled_downloads.lock()
            && let Some(pos) = list.iter().position(|item| item == url.as_str())
        {
            list.swap_remove(pos);
            return true;
        }
        false
    }

    fn try_begin_close_confirm(&self) -> bool {
        self.confirming_close
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
    }

    fn finish_close_confirm(&self) {
        self.confirming_close.store(false, Ordering::SeqCst);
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

    fn has_active_core(&self) -> bool {
        self.process.lock().ok().is_some_and(|slot| slot.is_some())
    }

    fn mark_fatal_error(&self) {
        self.fatal_error.store(true, Ordering::SeqCst);
    }

    fn clear_fatal_error(&self) {
        self.fatal_error.store(false, Ordering::SeqCst);
    }

    fn fatal_error(&self) -> bool {
        self.fatal_error.load(Ordering::SeqCst)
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
        self.clear_fallback_login();
        self.log("info", "desktop shell exiting; stopping Core");
        if let Some(mut process) = self.take_process() {
            let _ = process.shutdown(SHUTDOWN_GRACE);
        }
    }
}

pub fn run(launch: LaunchOptions, #[cfg(target_os = "linux")] graphics: shell::GraphicsStartup) {
    // Pin GLib prgname before GTK initializes so Wayland xdg_toplevel app_id
    // and X11 WM_CLASS always match `progressive-agent-desktop.desktop`.
    #[cfg(target_os = "linux")]
    gtk::glib::set_prgname(Some(shell::APP_DESKTOP_ID));

    let state = Arc::new(ShellState::new(
        launch,
        #[cfg(target_os = "linux")]
        graphics,
    ));
    let single_instance_state = state.clone();
    let setup_state = state.clone();
    let close_state = state.clone();
    let tray_available = Arc::new(AtomicBool::new(false));
    let close_tray_available = tray_available.clone();
    let app = tauri::Builder::default()
        // Must be registered before any other plugin. A second launch only
        // focuses the existing window; it never starts another Core.
        .plugin(tauri_plugin_single_instance::init(move |app, argv, cwd| {
            show_main_window(app);
            if let Ok(CliAction::Run(second)) = parse_args(argv, Path::new(&cwd))
                && let Some(notice) = single_instance_conflict_notice(
                    &single_instance_state.launch,
                    single_instance_state.data_dir().as_deref(),
                    &second,
                )
            {
                show_native_error_deferred(
                    app,
                    &single_instance_state,
                    "桌面端已在运行",
                    &notice,
                    None,
                    None,
                );
            }
        }))
        .manage(state.clone())
        .on_window_event(move |window, event| {
            let tauri::WindowEvent::CloseRequested { api, .. } = event else {
                return;
            };
            if close_state.shutting_down() {
                return;
            }
            if close_state.fatal_error() && !close_state.has_active_core() {
                // Startup or recovery already gave up with no running Core;
                // exit cleanly instead of hiding a dead error screen to tray
                // and blocking subsequent single-instance launches.
                close_state.shutdown();
                window.app_handle().exit(0);
                return;
            }
            let tray_created = close_tray_available.load(Ordering::SeqCst);
            let tray_visible = tray_created && tray_host_visible();
            if tray_visible {
                // With a live system tray host the window can be hidden safely;
                // the tray menu is the only path that stops Core.
                api.prevent_close();
                let _ = window.hide();
                return;
            }
            close_state.log(
                "info",
                &format!(
                    "window close will confirm quit (tray_created={tray_created}, tray_visible={tray_visible})"
                ),
            );
            // Without a tray, closing stops Core and any active run; ask first.
            api.prevent_close();
            if !close_state.try_begin_close_confirm() {
                return;
            }
            let app_handle = window.app_handle().clone();
            let confirm_state = close_state.clone();
            let _ = window.app_handle().run_on_main_thread(move || {
                let main_window = app_handle.get_webview_window("main");
                let confirmed = dialog::confirm_quit_without_tray(main_window.as_ref());
                confirm_state.finish_close_confirm();
                if confirmed {
                    confirm_state.shutdown();
                    app_handle.exit(0);
                }
            });
        })
        .setup(move |app| {
            #[cfg(target_os = "linux")]
            let font_diag = {
                gtk::Window::set_default_icon_name(shell::APP_DESKTOP_ID);
                configure_linux_font_rendering()
            };
            #[cfg(not(target_os = "linux"))]
            let font_diag: Option<String> = None;

            let nav_state = setup_state.clone();
            let nav_handle = app.handle().clone();
            let new_win_state = setup_state.clone();
            let new_win_handle = app.handle().clone();
            let dl_state = setup_state.clone();
            let dl_handle = app.handle().clone();
            let load_state = setup_state.clone();

            let builder =
                WebviewWindowBuilder::new(app, "main", WebviewUrl::App("index.html".into()))
                    .title(shell::DEFAULT_WINDOW_TITLE)
                    .inner_size(1280.0, 820.0)
                    .min_inner_size(1024.0, 700.0)
                    .visible(true)
                    // Let HTML5 drag-and-drop reach the WebUI directly instead of
                    // intercepting it in Tauri's native drag-drop handler.
                    .disable_drag_drop_handler()
                    // Allow WebUI's copy buttons to write to the system clipboard.
                    .enable_clipboard_access()
                    // Seed WebUI's pre-paint boot cloak before `theme.js` runs on
                    // the loopback origin so cold launches never flash `#login-view`.
                    .initialization_script(DESKTOP_BOOT_CLOAK_SCRIPT)
                    .on_document_title_changed(|window, title| {
                        let _ = window.set_title(&sanitize_window_title(&title));
                    })
                    .on_page_load(move |window, payload| {
                        if payload.event() != PageLoadEvent::Finished {
                            #[cfg(windows)]
                            browser_host::hide_all();
                            return;
                        }
                        let url = payload.url();
                        if shell::is_app_asset_url(url) {
                            load_state.mark_splash_ready();
                            #[cfg(windows)]
                            if load_state.windows_controls_ready() {
                                let _ = window.eval(WINDOWS_ACTIVATE_TITLEBAR_SCRIPT);
                            }
                            if let Some(message) = load_state.take_pending_startup_error() {
                                let _ = eval_splash_error(&window, &message);
                            }
                            return;
                        }
                        if let Some(origin) = load_state.origin()
                            && Url::parse(&origin)
                                .is_ok_and(|expected| expected.origin() == url.origin())
                        {
                            load_state.mark_webui_loaded();
                            // The injected startup script is immutable across reloads.
                            #[cfg(target_os = "linux")]
                            let _ = window.eval(linux_graphics::update_script(linux_graphics::saved(&load_state)));
                            if let Some((expected_origin, token)) = load_state.take_fallback_login()
                                && Url::parse(&expected_origin)
                                    .is_ok_and(|expected| expected.origin() == url.origin())
                            {
                                match build_fallback_login_script(&expected_origin, token.expose())
                                {
                                    Ok(script) => {
                                        if let Err(error) = window.eval(&script) {
                                            load_state.log(
                                                "error",
                                                &format!("fallback login eval failed: {error}"),
                                            );
                                        }
                                    }
                                    Err(error) => {
                                        load_state.log(
                                            "error",
                                            &format!("cannot build fallback login script: {error}"),
                                        );
                                    }
                                }
                            }
                        }
                    })
                    .on_navigation(move |url| {
                        let origin = nav_state.origin();
                        match shell::navigation_decision(url, origin.as_deref()) {
                            shell::NavigationDecision::Allow => true,
                            shell::NavigationDecision::OpenExternal => {
                                open_external(&nav_handle, &nav_state, url.as_str());
                                false
                            }
                            shell::NavigationDecision::Deny => false,
                        }
                    })
                    .on_new_window(move |url, _features| {
                        let origin = new_win_state.origin();
                        match shell::navigation_decision(&url, origin.as_deref()) {
                            shell::NavigationDecision::Allow => {
                                let handle = new_win_handle.clone();
                                let _ = new_win_handle.run_on_main_thread(move || {
                                    if let Some(window) = handle.get_webview_window("main") {
                                        let _ = window.navigate(url);
                                    }
                                });
                            }
                            shell::NavigationDecision::OpenExternal => {
                                open_external(&new_win_handle, &new_win_state, url.as_str());
                            }
                            shell::NavigationDecision::Deny => {
                                new_win_state.log(
                                    "warn",
                                    &format!("denied new window for scheme {}", url.scheme()),
                                );
                            }
                        }
                        NewWindowResponse::Deny
                    });
            // Desktop draws its own unified 3-column titlebar (topbar + window controls
            // in the WebUI) on Linux and Windows so the shell has a single native surface.
            #[cfg(any(target_os = "linux", windows))]
            let builder = builder.decorations(false);
            #[cfg(target_os = "linux")]
            let builder = builder.initialization_script("window.__PA_CLIPBOARD_FILES__ = true;");
            #[cfg(not(any(target_os = "linux", windows)))]
            let builder = builder.on_download(move |_webview, event| match event {
                DownloadEvent::Requested { url, destination } => {
                    let Some(origin) = dl_state.origin() else {
                        dl_state.mark_download_cancelled(&url);
                        return false;
                    };
                    if !shell::download_allowed(&url, &origin) {
                        dl_state.log(
                            "warn",
                            &format!("blocked download from disallowed origin {}", url),
                        );
                        dl_state.mark_download_cancelled(&url);
                        return false;
                    }
                    let suggested = suggested_download_filename(&url, destination);
                    let default_dir = destination
                        .parent()
                        .filter(|dir| dir.is_dir())
                        .map(Path::to_path_buf)
                        .or_else(|| {
                            user_home_dir()
                                .map(|home| home.join("Downloads"))
                                .filter(|path| path.is_dir())
                        })
                        .or_else(|| user_home_dir().filter(|path| path.is_dir()));
                    let main_window = dl_handle.get_webview_window("main");
                    let Some(chosen) = dialog::choose_save_path(
                        main_window.as_ref(),
                        &suggested,
                        default_dir.as_deref(),
                    ) else {
                        dl_state.mark_download_cancelled(&url);
                        return false;
                    };
                    *destination = chosen;
                    true
                }
                DownloadEvent::Finished { url, path, success } => {
                    if !success && !dl_state.take_download_cancelled(&url) {
                        let target = path
                            .as_ref()
                            .map(|path| path.display().to_string())
                            .unwrap_or_else(|| url.to_string());
                        let message = format!("文件下载未完成：{target}");
                        dl_state.log("error", &message);
                        let handle = dl_handle.clone();
                        let _ = dl_handle.run_on_main_thread(move || {
                            let main_window = handle.get_webview_window("main");
                            dialog::show_error(
                                main_window.as_ref(),
                                "下载失败",
                                &message,
                                Some("复制路径"),
                                Some(&target),
                            );
                        });
                    }
                    true
                }
                _ => true,
            });
            let main_window = builder.build()?;
            #[cfg(windows)]
            browser_host::start(&main_window);
            #[cfg(target_os = "linux")]
            attach_linux_download_handler(&main_window, dl_state, dl_handle);
            #[cfg(windows)]
            attach_windows_download_handler(&main_window, dl_state, dl_handle);
            #[cfg(target_os = "linux")]
            attach_linux_webview(&main_window, setup_state.clone());
            #[cfg(windows)]
            attach_windows_window_controls(&main_window, setup_state.clone());
            let setup_tray_state = tray_available.clone();
            if let Err(error) = setup_tray(app, &setup_tray_state, &setup_state) {
                eprintln!("desktop: cannot create tray icon: {error}");
            }
            let handle = app.handle().clone();
            let startup_state = setup_state.clone();
            std::thread::Builder::new()
                .name("desktop-supervisor".into())
                .spawn(move || {
                    start_backend(handle, startup_state, font_diag);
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

#[cfg(target_os = "linux")]
fn configure_linux_font_rendering() -> Option<String> {
    use gtk::prelude::{GtkSettingsExt, MonitorExt};

    let display = gdk::Display::default();
    let display_name = display
        .as_ref()
        .map(|d| d.name().to_string())
        .unwrap_or_else(|| "unknown".to_owned());
    let scale = display
        .as_ref()
        .and_then(|d| d.primary_monitor().or_else(|| d.monitor(0)))
        .map(|m| m.scale_factor())
        .unwrap_or(1);

    let preserved =
        std::env::var_os("PA_DESKTOP_PRESERVE_GTK_XFT").is_some_and(|v| !v.is_empty() && v != "0");
    let settings = gtk::Settings::default()?;
    if !preserved {
        if settings.gtk_xft_antialias() <= 0 {
            settings.set_gtk_xft_antialias(1);
        }
        if settings.gtk_xft_hinting() <= 0 {
            settings.set_gtk_xft_hinting(1);
        }
        let hintstyle = settings
            .gtk_xft_hintstyle()
            .map(|s| s.to_string())
            .unwrap_or_default();
        if hintstyle.is_empty() || hintstyle.eq_ignore_ascii_case("hintnone") {
            settings.set_gtk_xft_hintstyle(Some("hintslight"));
        }
        let rgba = settings
            .gtk_xft_rgba()
            .map(|s| s.to_string())
            .unwrap_or_default();
        if rgba.is_empty() || rgba.eq_ignore_ascii_case("none") {
            // GNOME defaults to grayscale antialiasing, which softens
            // WebKitGTK text on 1x and Wayland fractional-scaled displays;
            // enable RGB subpixel rendering unless the user configured a
            // specific subpixel order (bgr/vrgb/vbgr).
            settings.set_gtk_xft_rgba(Some("rgb"));
        }
    }
    Some(format!(
        "linux font/display: display={display_name} scale={scale} xft_aa={} xft_hint={} xft_hintstyle={} xft_rgba={} gdk_backend={} wayland={} dmabuf_disabled={} freetype_props={}",
        settings.gtk_xft_antialias(),
        settings.gtk_xft_hinting(),
        settings
            .gtk_xft_hintstyle()
            .map(|s| s.to_string())
            .unwrap_or_default(),
        settings
            .gtk_xft_rgba()
            .map(|s| s.to_string())
            .unwrap_or_default(),
        std::env::var("GDK_BACKEND").unwrap_or_default(),
        std::env::var("WAYLAND_DISPLAY").unwrap_or_default(),
        std::env::var(shell::WEBKIT_DISABLE_DMABUF_RENDERER).unwrap_or_default(),
        std::env::var(shell::FREETYPE_PROPERTIES).unwrap_or_default(),
    ))
}

/// Report the WebView's own policy. DMA-BUF controls buffer sharing and
/// disabling it alone does not establish that rendering is software-only.
#[cfg(target_os = "linux")]
fn linux_graphics_script(
    settings: &webkit2gtk::Settings,
    graphics: shell::GraphicsStartup,
) -> webkit2gtk::UserScript {
    use gtk::prelude::ObjectExt;
    use webkit2gtk::{
        HardwareAccelerationPolicy, SettingsExt, UserContentInjectedFrames, UserScriptInjectionTime,
    };

    let policy = match settings.hardware_acceleration_policy() {
        HardwareAccelerationPolicy::Always => "always",
        HardwareAccelerationPolicy::OnDemand => "on-demand",
        HardwareAccelerationPolicy::Never => "never",
        _ => "unknown",
    };
    let backend = gdk::Display::default().map(|display| display.type_().name());
    // SAFETY: WebKitGTK is initialized and these version getters take no arguments.
    let version = unsafe {
        use webkit2gtk::ffi::*;
        format!(
            "{}.{}.{}",
            webkit_get_major_version(),
            webkit_get_minor_version(),
            webkit_get_micro_version()
        )
    };
    let enabled = |key| std::env::var_os(key).is_some_and(|v| v != "0");
    let info = serde_json::json!({
        "policy": policy,
        "backend": backend,
        "mode": graphics.mode,
        "startupMode": graphics.mode,
        "profile": graphics.profile(),
        "nvidia": graphics.nvidia,
        "webkitVersion": version,
        "dmabufDisabled": enabled(shell::WEBKIT_DISABLE_DMABUF_RENDERER),
        "forceShm": enabled("WEBKIT_DMABUF_RENDERER_FORCE_SHM"),
    });
    webkit2gtk::UserScript::new(
        &format!("window.__PA_WEBKIT_GRAPHICS__ = {info};"),
        UserContentInjectedFrames::TopFrame,
        UserScriptInjectionTime::Start,
        &[],
        &[],
    )
}

/// WebKit can mask the WebGL renderer even on software-only machines. Keep
/// the native diagnostic page separate from WebUI and its script handlers.
#[cfg(target_os = "linux")]
fn show_linux_graphics(view: &webkit2gtk::WebView) {
    use gtk::prelude::*;
    use webkit2gtk::WebViewExt;

    let Some(parent) = view
        .toplevel()
        .and_then(|w| w.downcast::<gtk::Window>().ok())
    else {
        return;
    };
    let dialog = gtk::Window::builder()
        .title("WebKitGTK 图形诊断")
        .transient_for(&parent)
        .destroy_with_parent(true)
        .modal(true)
        .default_width(800)
        .default_height(600)
        .build();
    let report = webkit2gtk::WebView::new();
    dialog.add(&report);
    report.load_uri("webkit://gpu");
    dialog.show_all();
}

/// Window controls and the native clipboard file chooser for the Linux shell.
///
/// The WebUI is served from the loopback origin and has no Tauri IPC access.
/// A dedicated WebKit script message handler keeps the bridge to fixed
/// actions with no arguments and no page-controlled target.
#[cfg(target_os = "linux")]
fn attach_linux_webview(window: &tauri::WebviewWindow, state: Arc<ShellState>) {
    use gtk::prelude::ObjectExt;
    use javascriptcore::ValueExt;
    use webkit2gtk::{SettingsExt, UserContentManagerExt, WebViewExt};

    const HANDLER: &str = "paDesktopWindow";
    let control_window = window.clone();
    let fallback_window = window.clone();
    if let Err(error) = window.with_webview(move |platform| {
        let webview = platform.inner();
        linux_clipboard::attach(&webview, state.clone());
        let Some(manager) = webview.user_content_manager() else {
            let _ = control_window.set_decorations(true);
            return;
        };
        if let Some(settings) = WebViewExt::settings(&webview) {
            // Native-browser wheel responsiveness: WebKitGTK animates wheel
            // scrolling by default, which feels laggy under software/remote
            // compositing compared with Firefox/Chromium.
            settings.set_enable_smooth_scrolling(false);
            manager.add_script(&linux_graphics_script(&settings, state.graphics));
        }
        if !manager.register_script_message_handler(HANDLER) {
            let _ = control_window.set_decorations(true);
            return;
        }
        let main_view = webview.downgrade();
        manager.connect_script_message_received(Some(HANDLER), move |_, result| {
            let Some(value) = result.js_value() else {
                return;
            };
            match value.to_str().as_str() {
                action if action.starts_with("graphics-") => {
                    if let Some(view) = main_view.upgrade()
                        && let Some(url) = view.uri().and_then(|uri| Url::parse(&uri).ok())
                        && state.origin().as_deref() == Some(&url.origin().ascii_serialization())
                    {
                        let mode = match action {
                            "graphics-info" => return show_linux_graphics(&view),
                            "graphics-mode-auto" => shell::GraphicsMode::Auto,
                            "graphics-mode-shm" => shell::GraphicsMode::Shm,
                            "graphics-mode-software" => shell::GraphicsMode::Software,
                            _ => return,
                        };
                        let _ = linux_graphics::save(&state, Some(&control_window), mode);
                    }
                }
                "minimize" => {
                    let _ = control_window.minimize();
                }
                "toggle-maximize" => {
                    if control_window.is_maximized().unwrap_or(false) {
                        let _ = control_window.unmaximize();
                    } else {
                        let _ = control_window.maximize();
                    }
                }
                "close" => {
                    let _ = control_window.close();
                }
                "drag" => {
                    let _ = control_window.start_dragging();
                }
                _ => {}
            }
        });
    }) {
        eprintln!(
            "progressive-agent-desktop: failed to attach frameless window controls ({error}); restoring native decorations"
        );
        let _ = fallback_window.set_decorations(true);
    }
}

#[cfg(windows)]
const WINDOWS_ACTIVATE_TITLEBAR_SCRIPT: &str = "window.__PA_DESKTOP_WINDOW__ = true; window.__paActivateDesktopTitlebar && window.__paActivateDesktopTitlebar();";

/// Minimal fixed-action window controls bridge for the frameless Windows WebView2 shell.
///
/// Registers a multicast WebView2 `WebMessageReceived` handler for browser layout and
/// four exact `paDesktopWindow:*` commands and injects `window.__PA_DESKTOP_WINDOW__ = true`
/// at document creation once registered (plus activates any already-loaded splash document).
/// No Tauri IPC is exposed to the page.
#[cfg(windows)]
fn attach_windows_window_controls(window: &tauri::WebviewWindow, state: Arc<ShellState>) {
    use webview2_com::{
        AddScriptToExecuteOnDocumentCreatedCompletedHandler, WebMessageReceivedEventHandler,
    };
    use windows_core::{HSTRING, PWSTR};

    let script_source = if browser_host::token().is_some() {
        "window.__PA_DESKTOP_WINDOW__ = true; window.__PA_DESKTOP_BROWSER__ = true;"
    } else {
        "window.__PA_DESKTOP_WINDOW__ = true;"
    };
    let control_window = window.clone();
    let fallback_window = window.clone();
    if let Err(error) = window.with_webview(move |platform| {
        // SAFETY: `platform.controller()` returns the live WebView2 controller on the UI thread.
        let core = match unsafe { platform.controller().CoreWebView2() } {
            Ok(core) => core,
            Err(err) => {
                eprintln!(
                    "progressive-agent-desktop: failed to access CoreWebView2 ({err}); restoring native decorations"
                );
                let _ = control_window.set_decorations(true);
                return;
            }
        };
        let action_window = control_window.clone();
        let origin_state = state.clone();
        let handler = WebMessageReceivedEventHandler::create(Box::new(move |_webview, args| {
            if let Some(args) = args {
                let mut src_raw = PWSTR::null();
                // SAFETY: `Source` writes a CoTaskMem-allocated UTF-16 URL; `take_pwstr` frees it.
                let allowed_source = unsafe { args.Source(&mut src_raw) }.is_ok()
                    && !src_raw.is_null()
                    && Url::parse(&webview2_com::take_pwstr(src_raw)).is_ok_and(|src| {
                        shell::is_app_asset_url(&src)
                            || origin_state
                                .origin()
                                .is_some_and(|origin| src.origin().ascii_serialization() == origin)
                    });
                if !allowed_source {
                    return Ok(());
                }
                let mut raw = PWSTR::null();
                // SAFETY: `TryGetWebMessageAsString` writes a CoTaskMem-allocated UTF-16
                // pointer when the web message is a string; `take_pwstr` converts and frees it.
                if unsafe { args.TryGetWebMessageAsString(&mut raw) }.is_ok() && !raw.is_null() {
                    let text = webview2_com::take_pwstr(raw);
                    if let Some(layout) = text.strip_prefix("paBrowser:") {
                        browser_host::layout(layout);
                        return Ok(());
                    }
                    match text.as_str() {
                        "paDesktopWindow:minimize" => {
                            let _ = action_window.minimize();
                        }
                        "paDesktopWindow:toggle-maximize" => {
                            if action_window.is_maximized().unwrap_or(false) {
                                let _ = action_window.unmaximize();
                            } else {
                                let _ = action_window.maximize();
                            }
                        }
                        "paDesktopWindow:close" => {
                            let _ = action_window.close();
                        }
                        "paDesktopWindow:drag" => {
                            let _ = action_window.start_dragging();
                        }
                        _ => {}
                    }
                }
            }
            Ok(())
        }));
        let mut token = 0i64;
        // SAFETY: `core` is a live `ICoreWebView2` COM interface on the UI thread.
        if let Err(err) = unsafe { core.add_WebMessageReceived(&handler, &mut token) } {
            eprintln!(
                "progressive-agent-desktop: failed to register WebView2 window handler ({err}); restoring native decorations"
            );
            let _ = control_window.set_decorations(true);
            return;
        }
        let script = HSTRING::from(script_source);
        let script_window = control_window.clone();
        let script_state = state.clone();
        let completed = AddScriptToExecuteOnDocumentCreatedCompletedHandler::create(Box::new(
            move |result, _| {
                if let Err(error) = result {
                    eprintln!(
                        "progressive-agent-desktop: failed to inject WebView2 chrome flag asynchronously ({error}); restoring native decorations"
                    );
                    let _ = script_window.set_decorations(true);
                } else {
                    script_state.mark_windows_controls_ready();
                    // `builder.build()` already started navigating to `index.html`
                    // before `AddScriptToExecuteOnDocumentCreated` finished; activate
                    // the splash titlebar retroactively if the page is already loaded.
                    let _ = script_window.eval(WINDOWS_ACTIVATE_TITLEBAR_SCRIPT);
                }
                Ok(())
            },
        ));
        // SAFETY: `script` and `completed` remain valid across the COM call.
        if let Err(err) = unsafe { core.AddScriptToExecuteOnDocumentCreated(&script, &completed) } {
            eprintln!(
                "progressive-agent-desktop: failed to inject WebView2 chrome flag ({err}); restoring native decorations"
            );
            let _ = control_window.set_decorations(true);
        }
    }) {
        eprintln!(
            "progressive-agent-desktop: failed to attach frameless window controls ({error}); restoring native decorations"
        );
        let _ = fallback_window.set_decorations(true);
    }
}

#[cfg(any(target_os = "linux", windows))]
#[derive(serde::Serialize)]
#[serde(tag = "status", content = "path", rename_all = "snake_case")]
enum DownloadResult<'a> {
    Saved(&'a str),
    #[cfg(windows)]
    Unconfirmed(&'a str),
    Cancelled,
    Failed,
}

// The blob URL ties the native completion to a single export. A later session
// or another document must never inherit the previous user's save location.
#[cfg(any(target_os = "linux", windows))]
fn download_result_script(origin: &str, url: &Url, result: DownloadResult<'_>) -> Option<String> {
    if url.scheme() != "blob" || !shell::download_allowed(url, origin) {
        return None;
    }
    let detail = serde_json::json!({"url": url.as_str(), "result": result});
    let origin = serde_json::json!(origin);
    Some(format!(
        r#"if (location.origin === {origin}) window.dispatchEvent(new CustomEvent("pa-download-result", {{detail:{detail}}}));"#
    ))
}

#[cfg(any(target_os = "linux", windows))]
fn report_download(handle: &AppHandle, state: &ShellState, url: &Url, result: DownloadResult<'_>) {
    if let Some(origin) = state.origin()
        && let Some(script) = download_result_script(&origin, url, result)
        && let Some(window) = handle.get_webview_window("main")
    {
        let _ = window.eval(&script);
    }
}

/// Deferred WebView2 download handler on Windows.
///
/// Uses `ICoreWebView2_4::add_DownloadStarting` with `args.GetDeferral()` so
/// modal `GetSaveFileNameW` / `MessageBoxW` calls NEVER run synchronously inside
/// a WebView2 COM event callback (preventing WebView2 re-entrancy freezes or
/// crashes), while keeping all `!Send` STA COM objects strictly on the UI thread.
#[cfg(windows)]
fn attach_windows_download_handler(
    window: &tauri::WebviewWindow,
    state: Arc<ShellState>,
    handle: AppHandle,
) {
    use std::cell::RefCell;
    use webview2_com::Microsoft::Web::WebView2::Win32::{
        COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_USER_CANCELED,
        COREWEBVIEW2_DOWNLOAD_STATE_COMPLETED, COREWEBVIEW2_DOWNLOAD_STATE_INTERRUPTED,
        ICoreWebView2_4, ICoreWebView2Deferral, ICoreWebView2DownloadStartingEventArgs,
    };
    use webview2_com::{DownloadStartingEventHandler, StateChangedEventHandler};
    use windows_core::{HSTRING, Interface, PWSTR};

    struct PendingWindowsDownload {
        args: ICoreWebView2DownloadStartingEventArgs,
        deferral: ICoreWebView2Deferral,
        url: Url,
        suggested: String,
        default_dir: Option<PathBuf>,
    }

    thread_local! {
        static PENDING_DOWNLOAD: RefCell<Option<PendingWindowsDownload>> = const { RefCell::new(None) };
    }

    let dialog_active = Arc::new(AtomicBool::new(false));
    let log_state = state.clone();
    if let Err(error) = window.with_webview(move |platform| {
        // SAFETY: `platform.controller()` returns the live WebView2 controller on the UI thread.
        let core = match unsafe { platform.controller().CoreWebView2() } {
            Ok(core) => core,
            Err(err) => {
                state.log("error", &format!("cannot access CoreWebView2 for downloads: {err}"));
                return;
            }
        };
        let Ok(core4) = core.cast::<ICoreWebView2_4>() else {
            state.log("warn", "WebView2 runtime does not expose ICoreWebView2_4; downloads stay default");
            return;
        };

        let register_state = state.clone();
        let handler = DownloadStartingEventHandler::create(Box::new(move |_webview, args| {
            let Some(args) = args else {
                return Ok(());
            };
            // SAFETY: `DownloadOperation` returns the download COM object for this event.
            let Ok(operation) = (unsafe { args.DownloadOperation() }) else {
                let _ = unsafe { args.SetCancel(true) };
                return Ok(());
            };
            let mut uri_raw = PWSTR::null();
            // SAFETY: `Uri` writes a CoTaskMem-allocated UTF-16 string; `take_pwstr` frees it.
            let uri_str = if unsafe { operation.Uri(&mut uri_raw) }.is_ok() && !uri_raw.is_null() {
                webview2_com::take_pwstr(uri_raw)
            } else {
                let _ = unsafe { args.SetCancel(true) };
                return Ok(());
            };
            let Ok(url) = Url::parse(&uri_str) else {
                let _ = unsafe { args.SetCancel(true) };
                return Ok(());
            };
            let Some(origin) = state.origin() else {
                let _ = unsafe { args.SetCancel(true) };
                return Ok(());
            };
            if !shell::download_allowed(&url, &origin) {
                state.log("warn", &format!("blocked download from disallowed origin {url}"));
                let _ = unsafe { args.SetCancel(true) };
                return Ok(());
            }
            if dialog_active.swap(true, Ordering::AcqRel) {
                state.log("warn", &format!("ignored concurrent download while save dialog is open: {url}"));
                let _ = unsafe { args.SetCancel(true) };
                report_download(&handle, &state, &url, DownloadResult::Failed);
                return Ok(());
            }

            let mut result_raw = PWSTR::null();
            // SAFETY: `ResultFilePath` returns WebView2's default target path.
            let default_path = if unsafe { args.ResultFilePath(&mut result_raw) }.is_ok()
                && !result_raw.is_null()
            {
                PathBuf::from(webview2_com::take_pwstr(result_raw))
            } else {
                PathBuf::new()
            };
            let suggested = suggested_download_filename(&url, &default_path);
            let default_dir = default_path
                .parent()
                .filter(|dir| dir.is_dir())
                .map(Path::to_path_buf)
                .or_else(|| {
                    user_home_dir()
                        .map(|home| home.join("Downloads"))
                        .filter(|path| path.is_dir())
                })
                .or_else(|| user_home_dir().filter(|path| path.is_dir()));

            // Defer completion so `DownloadStarting` returns immediately before any modal UI.
            let deferral = match unsafe { args.GetDeferral() } {
                Ok(d) => d,
                Err(_) => {
                    dialog_active.store(false, Ordering::Release);
                    let _ = unsafe { args.SetCancel(true) };
                    report_download(&handle, &state, &url, DownloadResult::Failed);
                    return Ok(());
                }
            };
            PENDING_DOWNLOAD.with(|slot| {
                *slot.borrow_mut() = Some(PendingWindowsDownload {
                    args,
                    deferral,
                    url,
                    suggested,
                    default_dir,
                });
            });

            let run_handle = handle.clone();
            let run_state = state.clone();
            let run_active = dialog_active.clone();
            // Bounce via a worker thread so `run_on_main_thread` queues onto the Win32
            // event loop instead of executing inline on the COM callback stack.
            let _ = std::thread::Builder::new()
                .name("win-download-defer".into())
                .spawn(move || {
                    let ui_handle = run_handle.clone();
                    let _ = run_handle.run_on_main_thread(move || {
                        let pending = PENDING_DOWNLOAD.with(|slot| slot.borrow_mut().take());
                        let Some(pending) = pending else {
                            run_active.store(false, Ordering::Release);
                            return;
                        };
                        let main_window = ui_handle.get_webview_window("main");
                        let chosen = dialog::choose_save_path(
                            main_window.as_ref(),
                            &pending.suggested,
                            pending.default_dir.as_deref(),
                        );
                        match chosen {
                            Some(chosen_path) => {
                                let chosen_h = HSTRING::from(chosen_path.as_os_str());
                                // SAFETY: `pending.args` is a live STA COM object on the UI thread.
                                let prepared = unsafe {
                                    pending.args.SetResultFilePath(&chosen_h)
                                        .and_then(|_| pending.args.SetHandled(true))
                                        .and_then(|_| pending.args.DownloadOperation())
                                };
                                if let Ok(op) = prepared {
                                    let done_state = run_state.clone();
                                    let done_handle = ui_handle.clone();
                                    let target_display = chosen_path.display().to_string();
                                    let url = pending.url.clone();
                                    let mut state_token = 0i64;
                                    let state_handler =
                                        StateChangedEventHandler::create(Box::new(
                                            move |sender, _| {
                                                let Some(op) = sender else {
                                                    return Ok(());
                                                };
                                                let mut dl_state =
                                                    COREWEBVIEW2_DOWNLOAD_STATE_COMPLETED;
                                                // SAFETY: `State` queries the current download state.
                                                if unsafe { op.State(&mut dl_state) }.is_err() {
                                                    return Ok(());
                                                }
                                                if dl_state == COREWEBVIEW2_DOWNLOAD_STATE_COMPLETED {
                                                    report_download(&done_handle, &done_state, &url, DownloadResult::Saved(&target_display));
                                                } else if dl_state == COREWEBVIEW2_DOWNLOAD_STATE_INTERRUPTED
                                                {
                                                    let mut reason =
                                                        COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_USER_CANCELED;
                                                    let is_user_cancel = unsafe {
                                                        op.InterruptReason(&mut reason)
                                                    }
                                                    .is_ok()
                                                        && reason
                                                            == COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_USER_CANCELED;
                                                    if is_user_cancel {
                                                        report_download(&done_handle, &done_state, &url, DownloadResult::Cancelled);
                                                    } else {
                                                        report_download(&done_handle, &done_state, &url, DownloadResult::Failed);
                                                        let message =
                                                            format!("文件下载未完成：{target_display}");
                                                        show_native_error_deferred(
                                                            &done_handle,
                                                            &done_state,
                                                            "下载失败",
                                                            &message,
                                                            Some("复制路径"),
                                                            Some(&target_display),
                                                        );
                                                    }
                                                }
                                                Ok(())
                                            },
                                        ));
                                    // SAFETY: `op` is a live download operation on the UI thread.
                                    if let Err(err) = unsafe {
                                        op.add_StateChanged(&state_handler, &mut state_token)
                                    } {
                                        // The destination was accepted. Only completion tracking failed.
                                        run_state.log("warn", &format!("cannot track WebView2 download: {err}"));
                                        report_download(
                                            &ui_handle,
                                            &run_state,
                                            &pending.url,
                                            DownloadResult::Unconfirmed(&chosen_path.to_string_lossy()),
                                        );
                                    }
                                } else {
                                    // SAFETY: Never let a rejected path fall back to a different destination.
                                    let _ = unsafe { pending.args.SetCancel(true) };
                                    report_download(&ui_handle, &run_state, &pending.url, DownloadResult::Failed);
                                }
                            }
                            None => {
                                // SAFETY: Cancel the deferred download when the user dismisses the dialog.
                                let _ = unsafe { pending.args.SetCancel(true) };
                                report_download(&ui_handle, &run_state, &pending.url, DownloadResult::Cancelled);
                            }
                        }
                        run_active.store(false, Ordering::Release);
                        // SAFETY: Complete the deferral on the UI thread.
                        let _ = unsafe { pending.deferral.Complete() };
                    });
                });
            Ok(())
        }));

        let mut token = 0i64;
        // SAFETY: `core4` is a live `ICoreWebView2_4` COM interface on the UI thread.
        if let Err(err) = unsafe { core4.add_DownloadStarting(&handler, &mut token) } {
            register_state.log("error", &format!("failed to register WebView2 download handler: {err}"));
        }
    }) {
        log_state.log("error", &format!("failed to attach Windows download handler: {error}"));
    }
}

fn user_home_dir() -> Option<PathBuf> {
    let abs_env = |name: &str| {
        std::env::var_os(name)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
    };
    #[cfg(windows)]
    {
        abs_env("USERPROFILE").or_else(|| abs_env("HOME"))
    }
    #[cfg(not(windows))]
    {
        abs_env("HOME")
    }
}

fn setup_tray(
    app: &tauri::App,
    available: &AtomicBool,
    state: &Arc<ShellState>,
) -> tauri::Result<()> {
    use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
    use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};

    let show = MenuItem::with_id(app, "tray-show", "显示主窗口", true, None::<&str>)?;
    let logs = MenuItem::with_id(app, "tray-logs", "打开日志目录", true, None::<&str>)?;
    #[cfg(target_os = "linux")]
    let graphics = MenuItem::with_id(app, "tray-graphics", "图形模式…", true, None::<&str>)?;
    let version = MenuItem::with_id(
        app,
        "tray-version",
        format!("版本 {}", env!("PA_APP_VERSION")),
        false,
        None::<&str>,
    )?;
    let quit = MenuItem::with_id(
        app,
        "tray-quit",
        "退出应用（停止运行中的任务）",
        true,
        None::<&str>,
    )?;
    let menu = Menu::with_items(
        app,
        &[
            &show,
            &logs,
            #[cfg(target_os = "linux")]
            &graphics,
            &PredefinedMenuItem::separator(app)?,
            &version,
            &quit,
        ],
    )?;
    let menu_state = state.clone();
    TrayIconBuilder::with_id("main")
        .icon(tauri::image::Image::from_bytes(include_bytes!(
            "../icons/32x32.png"
        ))?)
        .tooltip(shell::DEFAULT_WINDOW_TITLE)
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                show_main_window(tray.app_handle());
            }
        })
        .on_menu_event(move |app, event| {
            #[cfg(target_os = "linux")]
            if event.id() == "tray-graphics" {
                let handle = app.clone();
                let state = menu_state.clone();
                let _ = app.run_on_main_thread(move || {
                    linux_graphics::choose(&state, handle.get_webview_window("main").as_ref());
                });
                return;
            }
            if event.id() == "tray-show" {
                show_main_window(app);
            } else if event.id() == "tray-logs" {
                if let Some(path) = menu_state.data_dir() {
                    open_path(app, &menu_state, &path);
                } else {
                    show_native_error(
                        app,
                        &menu_state,
                        "无法打开日志目录",
                        "无法解析 Core 数据目录，请检查 PA_DATA_DIR、HOME 或 USERPROFILE 环境变量。",
                        None,
                        None,
                    );
                }
            } else if event.id() == "tray-quit" {
                menu_state.shutdown();
                app.exit(0);
            }
        })
        .build(app)?;
    // Record that our tray icon was constructed; live host visibility is
    // probed dynamically on window close so startup races with GNOME Shell
    // extensions never permanently disable hide-to-tray.
    available.store(true, Ordering::SeqCst);
    Ok(())
}

#[cfg(target_os = "linux")]
fn tray_host_visible() -> bool {
    use gtk::gio::{BusType, Cancellable, DBusCallFlags, bus_get_sync};
    use gtk::glib::{Variant, prelude::ToVariant};
    use gtk::prelude::{ObjectExt, WidgetExt};

    // With no StatusNotifierWatcher, AppIndicator can fall back to a GTK
    // status icon. Its X11 GtkTrayIcon is a GtkPlug: only an embedded icon
    // gives the user a way back, even if no D-Bus tray service exists.
    if gtk::Window::list_toplevels().iter().any(|widget| {
        widget.type_().name() == "GtkTrayIcon"
            && widget.is_visible()
            && widget.property::<bool>("embedded")
    }) {
        return true;
    }
    let Ok(bus) = bus_get_sync(BusType::Session, None::<&Cancellable>) else {
        return false;
    };
    for service in [
        "org.kde.StatusNotifierWatcher",
        "org.freedesktop.StatusNotifierWatcher",
    ] {
        let host_params = (service, "IsStatusNotifierHostRegistered").to_variant();
        if let Ok(reply) = bus.call_sync(
            Some(service),
            "/StatusNotifierWatcher",
            "org.freedesktop.DBus.Properties",
            "Get",
            Some(&host_params),
            None,
            DBusCallFlags::NONE,
            500,
            None::<&Cancellable>,
        ) && let Some(boxed) = reply.try_child_get::<Variant>(0).ok().flatten()
            && boxed.get::<bool>().unwrap_or(false)
        {
            return true;
        }
    }
    // Fallback: check whether any StatusNotifierHost bus name is registered.
    if let Ok(reply) = bus.call_sync(
        Some("org.freedesktop.DBus"),
        "/org/freedesktop/DBus",
        "org.freedesktop.DBus",
        "ListNames",
        None,
        None,
        DBusCallFlags::NONE,
        500,
        None::<&Cancellable>,
    ) && let Some(names) = reply.try_child_get::<Vec<String>>(0).ok().flatten()
        && names.iter().any(|name| {
            name.starts_with("org.kde.StatusNotifierHost-")
                || name.starts_with("org.freedesktop.StatusNotifierHost-")
        })
    {
        return true;
    }
    false
}

#[cfg(not(target_os = "linux"))]
fn tray_host_visible() -> bool {
    true
}

#[cfg(all(test, target_os = "linux"))]
#[test]
#[ignore = "needs an X11 tray and a private session bus (dbus-run-session)"]
fn xembed_icon_without_status_notifier_watcher() {
    use gtk::prelude::{BuilderExtManual, ObjectExt};

    gtk::init().unwrap();
    assert!(!tray_host_visible(), "run under dbus-run-session");

    // Exercise the same GtkStatusIcon fallback used by AppIndicator.
    let builder = gtk::Builder::from_string(
        r#"<interface><object class="GtkStatusIcon" id="icon">
            <property name="icon-name">dialog-information</property>
            <property name="visible">True</property>
        </object></interface>"#,
    );
    let icon = builder.object::<gtk::glib::Object>("icon").unwrap();
    let context = gtk::glib::MainContext::default();
    let deadline = Instant::now() + Duration::from_secs(4);
    while !icon.property::<bool>("embedded") && Instant::now() < deadline {
        context.iteration(false);
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(icon.property::<bool>("embedded"), "needs an X11 tray");
    assert!(tray_host_visible());

    icon.set_property("visible", false);
    assert!(!tray_host_visible());
}

#[cfg(target_os = "linux")]
fn attach_linux_download_handler(
    window: &tauri::WebviewWindow,
    dl_state: Arc<ShellState>,
    dl_handle: AppHandle,
) {
    use std::cell::Cell;
    use std::rc::Rc;

    use webkit2gtk::{DownloadExt, URIRequestExt, WebContextExt, WebViewExt};

    struct ResetGuard(Rc<Cell<bool>>);
    impl Drop for ResetGuard {
        fn drop(&mut self) {
            self.0.set(false);
        }
    }

    let _ = window.with_webview(move |platform| {
        let wv = platform.inner();
        let Some(web_context) = wv.context() else {
            return;
        };
        let choosing = Rc::new(Cell::new(false));
        web_context.connect_download_started(move |_ctx, download| {
            let failed = Rc::new(Cell::new(false));
            let state_decide = dl_state.clone();
            let handle_decide = dl_handle.clone();
            let choosing_decide = choosing.clone();
            download.connect_decide_destination(move |dl, suggested_filename| {
                let Some(raw_uri) = dl.request().and_then(|req| req.uri()) else {
                    dl.cancel();
                    return true;
                };
                let Ok(url) = Url::parse(raw_uri.as_str()) else {
                    dl.cancel();
                    return true;
                };
                let Some(origin) = state_decide.origin() else {
                    state_decide.mark_download_cancelled(&url);
                    dl.cancel();
                    return true;
                };
                if !shell::download_allowed(&url, &origin) {
                    state_decide.log(
                        "warn",
                        &format!("blocked download from disallowed origin {}", url),
                    );
                    state_decide.mark_download_cancelled(&url);
                    dl.cancel();
                    return true;
                }
                if choosing_decide.replace(true) {
                    state_decide.log(
                        "warn",
                        "ignored concurrent download while save dialog is already open",
                    );
                    report_download(&handle_decide, &state_decide, &url, DownloadResult::Failed);
                    state_decide.mark_download_cancelled(&url);
                    dl.cancel();
                    return true;
                }
                let _guard = ResetGuard(choosing_decide.clone());
                let suggested = suggested_download_filename(&url, Path::new(suggested_filename));
                let default_dir = std::env::var_os("XDG_DOWNLOAD_DIR")
                    .map(PathBuf::from)
                    .filter(|path| path.is_dir())
                    .or_else(|| {
                        std::env::var_os("HOME")
                            .map(|h| PathBuf::from(h).join("Downloads"))
                            .filter(|path| path.is_dir())
                    })
                    .or_else(|| {
                        std::env::var_os("HOME")
                            .map(PathBuf::from)
                            .filter(|path| path.is_dir())
                    });
                let main_window = handle_decide.get_webview_window("main");
                let Some(chosen) = dialog::choose_save_path(
                    main_window.as_ref(),
                    &suggested,
                    default_dir.as_deref(),
                ) else {
                    report_download(
                        &handle_decide,
                        &state_decide,
                        &url,
                        DownloadResult::Cancelled,
                    );
                    state_decide.mark_download_cancelled(&url);
                    dl.cancel();
                    return true;
                };
                dl.set_allow_overwrite(true);
                dl.set_destination(&chosen.to_string_lossy());
                true
            });

            let failed_on_err = failed.clone();
            download.connect_failed(move |_dl, _error| {
                failed_on_err.set(true);
            });

            let state_done = dl_state.clone();
            let handle_done = dl_handle.clone();
            download.connect_finished(move |dl| {
                let Some(raw_uri) = dl.request().and_then(|req| req.uri()) else {
                    return;
                };
                let Ok(url) = Url::parse(raw_uri.as_str()) else {
                    return;
                };
                if state_done.take_download_cancelled(&url) {
                    return;
                }
                if !failed.get()
                    && let Some(path) = dl.destination()
                {
                    report_download(
                        &handle_done,
                        &state_done,
                        &url,
                        DownloadResult::Saved(path.as_str()),
                    );
                    return;
                }
                report_download(&handle_done, &state_done, &url, DownloadResult::Failed);
                let target = dl
                    .destination()
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| url.to_string());
                let message = format!("文件下载未完成：{target}");
                state_done.log("error", &message);
                let handle = handle_done.clone();
                let _ = handle_done.run_on_main_thread(move || {
                    let main_window = handle.get_webview_window("main");
                    dialog::show_error(
                        main_window.as_ref(),
                        "下载失败",
                        &message,
                        Some("复制路径"),
                        Some(&target),
                    );
                });
            });
        });
    });
}

fn resolve_runtime_source(resource_dir: &Path) -> PathBuf {
    if let Some(override_dir) = std::env::var_os("PA_DESKTOP_RUNTIME_DIR")
        && !override_dir.is_empty()
    {
        return PathBuf::from(override_dir);
    }
    #[cfg(target_os = "linux")]
    {
        // Linux AppImage bundles runtime payloads under `usr/share/progressive-agent/runtime`
        // so `linuxdeploy` does not run `patchelf --set-rpath` on static-pie musl binaries
        // (which would alter their SHA-256 digests and break runtime manifest verification).
        if let Some(appdir) = std::env::var_os("APPDIR")
            && !appdir.is_empty()
        {
            let candidate = PathBuf::from(appdir).join("usr/share/progressive-agent/runtime");
            if candidate.join(shell::MANIFEST_FILE).is_file() {
                return candidate;
            }
        }
        if let Some(usr_dir) = resource_dir.parent().and_then(Path::parent) {
            let candidate = usr_dir.join("share/progressive-agent/runtime");
            if candidate.join(shell::MANIFEST_FILE).is_file() {
                return candidate;
            }
        }
    }
    resource_dir.join("runtime")
}

fn show_main_window(app: &AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.unminimize();
        let _ = window.show();
        let _ = window.set_focus();
    }
}

fn start_backend(handle: AppHandle, state: Arc<ShellState>, startup_note: Option<String>) {
    let paths = match DesktopPaths::from_launch_options(&state.launch) {
        Ok(paths) => paths,
        Err(error) => {
            show_error(&handle, &state, &format!("无法确定 Core 数据目录：{error}"));
            return;
        }
    };
    state.set_data_dir(paths.data_dir.clone());
    if let Err(error) = paths.ensure() {
        show_error(&handle, &state, &format!("无法创建 Core 数据目录：{error}"));
        return;
    }
    match DesktopLogger::open(&paths.log_file) {
        Ok(logger) => state.set_logger(Arc::new(logger)),
        Err(error) => eprintln!("desktop: cannot open desktop.log: {error}"),
    }
    if let Some(note) = startup_note {
        state.log("info", &note);
    }
    #[cfg(target_os = "linux")]
    state.log(
        "info",
        &format!(
            "linux graphics: mode={} profile={} nvidia={}",
            state.graphics.mode.as_str(),
            state.graphics.profile(),
            state.graphics.nvidia,
        ),
    );
    let config_note = state
        .launch
        .config_path
        .as_deref()
        .map(|path| format!(" config={}", path.display()))
        .unwrap_or_default();
    state.log(
        "info",
        &format!(
            "desktop shell starting; data_dir={}{config_note} version={}",
            paths.data_dir.display(),
            env!("PA_APP_VERSION")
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
    let runtime_source = resolve_runtime_source(&resource_dir);
    let runtime = match shell::prepare_runtime(&runtime_source, &paths.data_dir) {
        Ok(runtime) => runtime,
        Err(error) => {
            show_error(
                &handle,
                &state,
                &format!(
                    "桌面运行时资源不可用：{error}。请确认已执行运行时暂存脚本，或重新安装应用。"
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
                    stop_process(&state);
                    if !state.shutting_down() {
                        show_error(&handle, &state, &message);
                    }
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
                stop_process(&state);
                show_error(&handle, &state, &message);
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
    let current_dir = user_home_dir().unwrap_or_else(|| paths.data_dir.clone());
    let stderr_log = paths.data_dir.join("core.stderr.log");
    let stderr_offset = file_len_or_zero(&stderr_log);
    let spec = CoreSpec {
        executable: runtime.core.clone(),
        args: build_core_args(state.launch.config_path.as_deref()),
        data_dir: paths.data_dir.clone(),
        current_dir,
        port,
        idle_timeout_seconds: DEFAULT_IDLE_TIMEOUT_SECONDS,
        #[cfg(target_os = "linux")]
        desktop_graphics_env: state.graphics.enabled_variables(),
        token: &token,
    };
    state.log(
        "info",
        &format!(
            "starting Core on 127.0.0.1:{port} (ingress access, idle client release after {DEFAULT_IDLE_TIMEOUT_SECONDS}s)"
        ),
    );
    #[cfg(windows)]
    let browser = browser_host::token();
    #[cfg(not(windows))]
    let browser = None;
    let process = CoreProcess::spawn_with_browser(spec, browser)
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
            let tail = read_tail_since(&stderr_log, stderr_offset, STDERR_SCAN_LIMIT);
            if stderr_indicates_instance_in_use(&tail) {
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
    #[cfg(target_os = "linux")]
    let outcome = {
        let window_handle = handle.clone();
        let nav_state = state.clone();
        let navigation_origin = origin.clone();
        let (tx, rx) = mpsc::sync_channel::<std::result::Result<(), StartupError>>(1);
        if let Err(error) = handle.run_on_main_thread(move || {
            let outcome = (|| -> std::result::Result<(), StartupError> {
                let Some(window) = window_handle.get_webview_window("main") else {
                    return Err(StartupError::Fatal(
                        "主窗口不存在，无法完成自动登录".into(),
                    ));
                };
                let url = match Url::parse(&navigation_origin) {
                    Ok(url) => url,
                    Err(error) => {
                        nav_state.clear_fallback_login();
                        return Err(StartupError::Fatal(format!(
                            "内部错误：无法解析 WebUI 地址：{error}"
                        )));
                    }
                };
                use webkit2gtk::{CookieManagerExt, WebViewExt, WebsiteDataManagerExt};

                let cookie_name = session.name;
                let cookie_value = session.value;
                let uri = url.as_str().to_owned();
                let cb_state = nav_state.clone();
                if let Err(error) = window.with_webview(move |platform| {
                    let wv = platform.inner();
                    let Some(cm) = wv
                        .website_data_manager()
                        .and_then(|manager| manager.cookie_manager())
                    else {
                        cb_state.log(
                            "warn",
                            "WebKitGTK cookie manager unavailable; using one-shot same-origin login fallback",
                        );
                        cb_state.set_fallback_login(navigation_origin, token);
                        cb_state.reset_splash_ready();
                        wv.load_uri(&uri);
                        return;
                    };
                    let mut soup_cookie =
                        soup::Cookie::new(&cookie_name, &cookie_value, "127.0.0.1", "/", -1);
                    soup_cookie.set_http_only(true);
                    soup_cookie.set_same_site_policy(soup::SameSitePolicy::Strict);
                    soup_cookie.set_secure(false);
                    let wv_done = wv.clone();
                    cm.add_cookie(
                        &mut soup_cookie,
                        None::<&gtk::gio::Cancellable>,
                        move |result| {
                            if let Err(err) = result {
                                cb_state.log(
                                    "warn",
                                    &format!(
                                        "WebKitGTK add_cookie failed ({err}); using one-shot same-origin login fallback"
                                    ),
                                );
                                cb_state.set_fallback_login(navigation_origin, token);
                            } else {
                                cb_state.clear_fallback_login();
                                drop(token);
                            }
                            cb_state.reset_splash_ready();
                            wv_done.load_uri(&uri);
                        },
                    );
                }) {
                    nav_state.clear_fallback_login();
                    return Err(StartupError::Fatal(format!("无法访问 WebView：{error}")));
                }
                Ok(())
            })();
            let _ = tx.send(outcome);
        }) {
            return Err(StartupError::Fatal(format!(
                "cannot schedule the WebView login: {error}"
            )));
        }
        match rx.recv() {
            Ok(result) => result,
            Err(_) => Err(StartupError::Fatal(
                "主线程未能完成 WebView 登录调度".into(),
            )),
        }
    };

    #[cfg(not(target_os = "linux"))]
    let outcome = (|| -> std::result::Result<(), StartupError> {
        // `WebviewWindow::cookies()` blocks while pumping WebView2 messages and
        // can deadlock on the UI thread, so drive the WebView2 login flow from
        // this supervisor thread; `WebviewWindow` dispatches internally.
        let Some(window) = handle.get_webview_window("main") else {
            return Err(StartupError::Fatal("主窗口不存在，无法完成自动登录".into()));
        };
        let url = match Url::parse(&origin) {
            Ok(url) => url,
            Err(error) => {
                state.clear_fallback_login();
                return Err(StartupError::Fatal(format!(
                    "内部错误：无法解析 WebUI 地址：{error}"
                )));
            }
        };
        let cookie = Cookie::build((session.name.clone(), session.value.clone()))
            .domain("127.0.0.1")
            .path("/")
            .http_only(true)
            .same_site(SameSite::Strict)
            .secure(false)
            .build();
        // `set_cookie` reports success even when WebView2 rejects the cookie
        // (the runtime only logs it), so read the store back when dispatch succeeds.
        let verified = match window.set_cookie(cookie) {
            Err(error) => {
                state.log(
                    "warn",
                    &format!("WebView set_cookie dispatch failed ({error})"),
                );
                false
            }
            Ok(()) => match window.cookies() {
                Ok(cookies) => cookies.iter().any(|cookie| {
                    cookie.name() == session.name.as_str()
                        && cookie.value() == session.value.as_str()
                }),
                Err(error) => {
                    state.log("warn", &format!("WebView cookie readback failed ({error})"));
                    false
                }
            },
        };
        if verified {
            state.clear_fallback_login();
            drop(token);
        } else {
            state.log(
                "warn",
                &format!(
                    "WebView session cookie {} was not confirmed after set_cookie; using one-shot same-origin login fallback",
                    session.name
                ),
            );
            state.set_fallback_login(origin, token);
        }
        if let Err(error) = window.navigate(url) {
            state.clear_fallback_login();
            return Err(StartupError::Fatal(format!("无法打开 WebUI：{error}")));
        }
        state.reset_splash_ready();
        Ok(())
    })();

    outcome?;
    state.clear_fatal_error();
    state.log("info", "session established; WebUI navigation started");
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
        if let Ok(response) = client.get(&url).send()
            && response.status().is_success()
        {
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

fn open_external(handle: &AppHandle, state: &Arc<ShellState>, url: &str) {
    spawn_system_open(
        handle.clone(),
        state.clone(),
        OpenTargetKind::ExternalUrl,
        OsString::from(url),
        url.to_owned(),
    );
}

fn open_path(handle: &AppHandle, state: &Arc<ShellState>, path: &Path) {
    if !path.is_dir() {
        let display = path.display().to_string();
        let message = format!("日志目录尚不存在或无法访问：\n{display}");
        show_native_error_deferred(
            handle,
            state,
            "无法打开日志目录",
            &message,
            Some("复制路径"),
            Some(&display),
        );
        return;
    }
    spawn_system_open(
        handle.clone(),
        state.clone(),
        OpenTargetKind::LogDirectory,
        path.as_os_str().to_owned(),
        path.display().to_string(),
    );
}

fn spawn_system_open(
    handle: AppHandle,
    state: Arc<ShellState>,
    kind: OpenTargetKind,
    target: OsString,
    display: String,
) {
    let _ = std::thread::Builder::new()
        .name("open-external".into())
        .spawn(move || {
            if let Err(failure) = open_external_target(&target) {
                let message = format_open_failure(kind, &display, &failure);
                let (title, copy_label) = match kind {
                    OpenTargetKind::ExternalUrl => ("无法打开外部链接", "复制链接"),
                    OpenTargetKind::LogDirectory => ("无法打开日志目录", "复制路径"),
                };
                show_native_error(
                    &handle,
                    &state,
                    title,
                    &message,
                    Some(copy_label),
                    Some(&display),
                );
            }
        });
}

fn show_error(handle: &AppHandle, state: &Arc<ShellState>, message: &str) {
    state.mark_fatal_error();
    state.log("error", message);
    if !state.webui_loaded() {
        state.set_pending_startup_error(message.to_owned());
    }
    let main_handle = handle.clone();
    let state = state.clone();
    let message = message.to_owned();
    let _ = handle.run_on_main_thread(move || {
        show_main_window(&main_handle);
        let main_window = main_handle.get_webview_window("main");
        if !state.webui_loaded()
            && state.splash_ready()
            && let Some(window) = main_window.as_ref()
            && eval_splash_error(window, &message).is_ok()
        {
            let _ = state.take_pending_startup_error();
            return;
        }
        // Once WebUI has replaced index.html (or if splash eval fails), show a
        // native error dialog so fatal errors are never silently dropped.
        if state.webui_loaded() || state.splash_ready() || main_window.is_none() {
            let log_dir = state.data_dir().map(|dir| dir.display().to_string());
            dialog::show_error(
                main_window.as_ref(),
                "Progressive Agent 错误",
                &message,
                log_dir.as_ref().map(|_| "复制日志目录"),
                log_dir.as_deref(),
            );
        }
    });
}

fn show_native_error(
    handle: &AppHandle,
    state: &Arc<ShellState>,
    title: &str,
    message: &str,
    copy_label: Option<&str>,
    copy_value: Option<&str>,
) {
    state.log("error", &format!("{title}: {message}"));
    let main_handle = handle.clone();
    let title = title.to_owned();
    let message = message.to_owned();
    let copy_label = copy_label.map(str::to_owned);
    let copy_value = copy_value.map(str::to_owned);
    let _ = handle.run_on_main_thread(move || {
        show_main_window(&main_handle);
        let main_window = main_handle.get_webview_window("main");
        dialog::show_error(
            main_window.as_ref(),
            &title,
            &message,
            copy_label.as_deref(),
            copy_value.as_deref(),
        );
    });
}

/// Queue a native error dialog onto the next UI event-loop turn instead of
/// running synchronously inline inside `WM_COPYDATA` or WebView2 COM callbacks.
fn show_native_error_deferred(
    handle: &AppHandle,
    state: &Arc<ShellState>,
    title: &str,
    message: &str,
    copy_label: Option<&str>,
    copy_value: Option<&str>,
) {
    let handle = handle.clone();
    let state = state.clone();
    let title = title.to_owned();
    let message = message.to_owned();
    let copy_label = copy_label.map(str::to_owned);
    let copy_value = copy_value.map(str::to_owned);
    let _ = std::thread::Builder::new()
        .name("desktop-error-defer".into())
        .spawn(move || {
            show_native_error(
                &handle,
                &state,
                &title,
                &message,
                copy_label.as_deref(),
                copy_value.as_deref(),
            );
        });
}

fn eval_splash_error(window: &tauri::WebviewWindow, message: &str) -> tauri::Result<()> {
    let literal =
        serde_json::to_string(message).unwrap_or_else(|_| r#""桌面端启动失败""#.to_owned());
    let script =
        format!("window.__desktopStartupError && window.__desktopStartupError({literal});");
    window.eval(&script)
}

#[cfg(all(test, any(target_os = "linux", windows)))]
mod download_tests {
    use super::*;

    #[test]
    fn only_current_app_blobs_receive_json_encoded_download_results() {
        let origin = "http://127.0.0.1:18100";
        let url = Url::parse(&format!("blob:{origin}/export-id")).unwrap();
        let path = "D:\\日志 \"report\"\n#1.json";
        let script = download_result_script(origin, &url, DownloadResult::Saved(path)).unwrap();
        assert!(script.contains(&format!("location.origin === \"{origin}\"")));
        assert!(script.contains(url.as_str()));
        assert!(script.contains(&serde_json::to_string(path).unwrap()));
        #[cfg(windows)]
        {
            let script =
                download_result_script(origin, &url, DownloadResult::Unconfirmed(path)).unwrap();
            assert!(script.contains(r#""status":"unconfirmed""#));
            assert!(script.contains(&serde_json::to_string(path).unwrap()));
        }
        for other in [
            "http://127.0.0.1:18100/file",
            "blob:http://127.0.0.1:18200/id",
        ] {
            let url = Url::parse(other).unwrap();
            assert!(download_result_script(origin, &url, DownloadResult::Cancelled).is_none());
        }
    }
}
