//! Pure logic for the Progressive Agent desktop shell.
//!
//! The Tauri crate is intentionally thin: process supervision, runtime
//! integrity, one-time token handling, health/login parsing and navigation
//! policy live here so they can be tested without a graphical session.

pub mod auth;
pub mod cli;
pub mod desktop_entry;
pub mod external;
pub mod graphics;
pub mod ingress;
pub mod instance;
pub mod logging;
pub mod navigation;
pub mod paths;
pub mod port;
pub mod restart;
pub mod runtime;
pub mod supervisor;
pub mod token;

pub use auth::{
    DESKTOP_BOOT_CLOAK_SCRIPT, LoginStatus, SESSION_COOKIE_NAMES, SessionCookie,
    build_fallback_login_script, classify_login_status, login_body, login_origin, parse_health,
    session_cookie_from_headers,
};
pub use cli::{
    CliAction, LaunchOptions, parse_args, single_instance_conflict_notice, usage_text,
    validate_launch_options,
};
pub use desktop_entry::{
    APP_DESKTOP_ID, DesktopEntrySync, MANAGED_DESKTOP_MARKER, NO_DESKTOP_ENTRY_ENV,
    escape_desktop_exec_arg, render_managed_desktop_entry, resolve_xdg_data_home,
    sync_appimage_desktop_entry,
};
pub use external::{
    OpenFailure, OpenTargetKind, format_open_failure, open_external_target, open_with_xdg_open,
    run_open_command,
};
pub use graphics::{
    FONTCONFIG_FILE, FONTCONFIG_PATH, FREETYPE_PROPERTIES, GraphicsMode, GraphicsStartup,
    LINUX_DEFAULT_FREETYPE_PROPERTIES, WEBKIT_DISABLE_DMABUF_RENDERER,
    default_linux_freetype_properties, load_graphics_mode, missing_host_fontconfig_env,
    nvidia_drm_active, save_graphics_mode,
};
pub use ingress::{DEFAULT_IDLE_TIMEOUT_SECONDS, build_ingress_json};
pub use instance::{InstanceState, probe_instance_lock, stderr_indicates_instance_in_use};
pub use logging::{DesktopLogger, file_len_or_zero, read_tail_since};
pub use navigation::{
    DEFAULT_DOWNLOAD_NAME, DEFAULT_WINDOW_TITLE, NavigationDecision, download_allowed,
    is_app_asset_url, navigation_decision, origin_for, sanitize_window_title,
    suggested_download_filename,
};
pub use paths::{DesktopPaths, ensure_private_dir, read_config_data_dir, resolve_data_dir};
pub use port::reserve_loopback_port;
pub use restart::RestartBudget;
pub use runtime::{CORE_REL, MANIFEST_FILE, PreparedRuntime, WEBUI_REL, prepare_runtime};
pub use supervisor::{CoreProcess, CoreSpec, DESKTOP_CORE_ARGS, build_core_args};
pub use token::{SecretToken, TOKEN_BYTES};

/// Errors shared by the shell-core modules.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{0}")]
    Io(#[from] std::io::Error),
    #[error("{0}")]
    Json(#[from] serde_json::Error),
    #[error("{0}")]
    Url(#[from] url::ParseError),
    #[error("runtime manifest: {0}")]
    Manifest(String),
    #[error("process supervision: {0}")]
    Process(String),
    #[error("{0}")]
    Message(String),
}

impl Error {
    pub fn message(message: impl Into<String>) -> Self {
        Self::Message(message.into())
    }

    pub fn manifest(message: impl Into<String>) -> Self {
        Self::Manifest(message.into())
    }
}

pub type Result<T> = std::result::Result<T, Error>;
