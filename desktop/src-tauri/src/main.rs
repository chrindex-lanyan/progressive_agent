#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::process::ExitCode;

use progressive_agent_desktop_core as shell;

fn main() -> ExitCode {
    let args: Vec<std::ffi::OsString> = std::env::args_os().collect();
    let program = args
        .first()
        .map(|arg| arg.to_string_lossy().into_owned())
        .unwrap_or_else(|| "progressive-agent-desktop".to_owned());
    let cwd = std::env::current_dir().unwrap_or_default();

    let options = match shell::parse_args(args, &cwd) {
        Ok(shell::CliAction::Help) => {
            println!("{}", shell::usage_text(&program));
            return ExitCode::SUCCESS;
        }
        Ok(shell::CliAction::Version) => {
            println!("progressive-agent-desktop {}", env!("PA_APP_VERSION"));
            return ExitCode::SUCCESS;
        }
        Ok(shell::CliAction::Run(options)) => options,
        Err(error) => {
            eprintln!(
                "progressive-agent-desktop: {error}\n\n{}",
                shell::usage_text(&program)
            );
            return ExitCode::from(2);
        }
    };

    if let Err(error) = shell::validate_launch_options(&options) {
        eprintln!("progressive-agent-desktop: {error}");
        return ExitCode::from(2);
    }

    #[cfg(target_os = "linux")]
    let graphics = {
        if std::env::var_os("APPDIR").is_some_and(|v| !v.is_empty()) {
            for (key, value) in shell::missing_host_fontconfig_env(
                |name| std::env::var_os(name),
                std::path::Path::new("/etc/fonts"),
            ) {
                // SAFETY: Called at process entry before any threads or GTK/fontconfig
                // subsystems are initialized so AppImage inherits host FreeType hinting.
                unsafe {
                    match value {
                        Some(path) => std::env::set_var(key, path),
                        None => std::env::remove_var(key),
                    }
                }
            }
        }
        if let Some(props) = shell::default_linux_freetype_properties(|name| std::env::var_os(name))
        {
            // SAFETY: Called at process entry before any threads or GTK/FreeType
            // subsystems are initialized so WebKitGTK 2.46+ Skia renders CFF CJK
            // fonts (e.g. Noto Sans CJK SC) with crisp stem darkening.
            unsafe {
                std::env::set_var(shell::FREETYPE_PROPERTIES, props);
            }
        }
        if let Err(error) = shell::sync_appimage_desktop_entry(
            |name| std::env::var_os(name),
            std::env::current_exe().ok().as_deref(),
            include_bytes!("../icons/128x128.png"),
        ) {
            eprintln!("progressive-agent-desktop: skipped AppImage desktop entry sync: {error}");
        }
        let mode = shell::DesktopPaths::from_launch_options(&options)
            .and_then(|paths| shell::load_graphics_mode(&paths.data_dir).map_err(Into::into))
            .unwrap_or_else(|error| {
                eprintln!("progressive-agent-desktop: using automatic graphics after settings read failed: {error}");
                shell::GraphicsMode::Auto
            });
        let startup = shell::GraphicsStartup::resolve(mode, shell::nvidia_drm_active(), |name| {
            std::env::var_os(name)
        });
        for key in startup.enabled_variables() {
            // SAFETY: Still at process entry, before any threads or GTK/WebKitGTK initialization.
            unsafe {
                std::env::set_var(key, "1");
            }
        }
        startup
    };

    #[cfg(target_os = "linux")]
    progressive_agent_desktop::run(options, graphics);
    #[cfg(not(target_os = "linux"))]
    progressive_agent_desktop::run(options);
    ExitCode::SUCCESS
}
