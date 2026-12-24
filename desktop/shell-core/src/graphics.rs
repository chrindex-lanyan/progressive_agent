//! Linux graphics-environment detection for the WebView runtime.
//!
//! WebKitGTK 4.1's DMA-BUF renderer fails to allocate GBM buffers on the
//! NVIDIA proprietary driver (`nv_common_gbm_create_device failed`, then the
//! DRM dumb-buffer fallback is rejected with EACCES), leaving the WebView
//! blank. It also causes compositing glitches on Wayland. When either
//! condition is detected and the user has not set an explicit value, the
//! shell exports `WEBKIT_DISABLE_DMABUF_RENDERER=1`; other systems keep the
//! default accelerated path.

use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};

pub const WEBKIT_DISABLE_DMABUF_RENDERER: &str = "WEBKIT_DISABLE_DMABUF_RENDERER";
pub const FONTCONFIG_PATH: &str = "FONTCONFIG_PATH";
pub const FONTCONFIG_FILE: &str = "FONTCONFIG_FILE";
pub const FREETYPE_PROPERTIES: &str = "FREETYPE_PROPERTIES";

/// Enable FreeType stem darkening for OpenType CFF (`Noto Sans CJK SC`,
/// `Source Han Sans`) and autofitted glyphs on Linux so WebKitGTK 2.46+ Skia
/// does not render CJK body prose overly thin or washed-out on light themes.
pub const LINUX_DEFAULT_FREETYPE_PROPERTIES: &str =
    "cff:no-stem-darkening=0 autofitter:no-stem-darkening=0";

fn path_within_appdir(value: &OsString, appdir: Option<&Path>) -> bool {
    let Some(appdir) = appdir.filter(|dir| !dir.as_os_str().is_empty()) else {
        return false;
    };
    Path::new(value).starts_with(appdir)
}

fn fontconfig_path_all_within_appdir(value: &OsString, appdir: Option<&Path>) -> bool {
    let Some(appdir) = appdir.filter(|dir| !dir.as_os_str().is_empty()) else {
        return false;
    };
    let Some(text) = value.to_str() else {
        return Path::new(value).starts_with(appdir);
    };
    let mut saw_entry = false;
    for entry in text.split(':').filter(|entry| !entry.is_empty()) {
        saw_entry = true;
        if !Path::new(entry).starts_with(appdir) {
            return false;
        }
    }
    saw_entry
}

/// Decide which host fontconfig variables should be updated on Linux so
/// bundled AppImage libraries read the host's FreeType hinting and CJK
/// fontconfig rules instead of falling back to unhinted defaults.
///
/// Explicit caller overrides outside `$APPDIR` always win; paths pointing
/// exclusively inside `$APPDIR` (injected by AppRun/linuxdeploy hooks) are
/// replaced with host `/etc/fonts`, or unset (`None`) when paired with an
/// external `FONTCONFIG_PATH` so an AppDir `FONTCONFIG_FILE` cannot mask it.
pub fn missing_host_fontconfig_env(
    env: impl Fn(&str) -> Option<OsString>,
    etc_fonts_dir: &Path,
) -> Vec<(&'static str, Option<PathBuf>)> {
    let appdir = env("APPDIR").filter(|v| !v.is_empty()).map(PathBuf::from);
    let raw_path = env(FONTCONFIG_PATH).filter(|v| !v.is_empty());
    let raw_file = env(FONTCONFIG_FILE).filter(|v| !v.is_empty());
    let has_external_path = raw_path
        .as_ref()
        .is_some_and(|v| !fontconfig_path_all_within_appdir(v, appdir.as_deref()));
    let has_external_file = raw_file
        .as_ref()
        .is_some_and(|v| !path_within_appdir(v, appdir.as_deref()));
    if has_external_file {
        return Vec::new();
    }
    if has_external_path {
        if raw_file
            .as_ref()
            .is_some_and(|v| path_within_appdir(v, appdir.as_deref()))
        {
            return vec![(FONTCONFIG_FILE, None)];
        }
        return Vec::new();
    }
    let mut exports = Vec::new();
    if etc_fonts_dir.is_dir() {
        exports.push((FONTCONFIG_PATH, Some(etc_fonts_dir.to_path_buf())));
    }
    let conf = etc_fonts_dir.join("fonts.conf");
    if conf.is_file() {
        exports.push((FONTCONFIG_FILE, Some(conf)));
    }
    exports
}

/// Return the default Linux `FREETYPE_PROPERTIES` value when unset by the user.
pub fn default_linux_freetype_properties(
    env: impl Fn(&str) -> Option<OsString>,
) -> Option<&'static str> {
    if env(FREETYPE_PROPERTIES).is_some() {
        return None;
    }
    Some(LINUX_DEFAULT_FREETYPE_PROPERTIES)
}

/// Decide whether the shell should export `WEBKIT_DISABLE_DMABUF_RENDERER=1`.
///
/// An explicit value from the caller's environment always wins. Otherwise the
/// workaround applies on Wayland sessions and whenever NVIDIA's DRM driver is
/// active, including X11 sessions where the same GBM failure reproduces.
pub fn should_disable_dmabuf_renderer(
    env: impl Fn(&str) -> Option<OsString>,
    nvidia_drm: bool,
) -> bool {
    if env(WEBKIT_DISABLE_DMABUF_RENDERER).is_some() {
        return false;
    }
    let wayland = env("WAYLAND_DISPLAY").is_some_and(|display| !display.is_empty());
    wayland || nvidia_drm
}

/// Detect whether the NVIDIA proprietary kernel DRM driver is in use.
pub fn nvidia_drm_active() -> bool {
    nvidia_drm_active_in(Path::new("/sys"))
}

/// Testable sysfs probe used by [`nvidia_drm_active`].
///
/// Checks DRM nodes for the `nvidia-drm` driver first, then falls back to the
/// loaded kernel module entry for setups where nodes are not exposed yet.
pub fn nvidia_drm_active_in(sys_root: &Path) -> bool {
    let drm_class = sys_root.join("class/drm");
    let mut saw_drm_driver = false;
    if let Ok(entries) = fs::read_dir(drm_class) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if !(name.starts_with("card") || name.starts_with("renderD")) {
                continue;
            }
            if let Ok(driver) = fs::read_link(entry.path().join("device/driver")) {
                saw_drm_driver = true;
                if driver
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|driver| matches!(driver, "nvidia" | "nvidia-drm" | "nvidia_drm"))
                {
                    return true;
                }
            }
        }
    }
    // Hybrid systems (or remote sessions) can have the nvidia module loaded
    // while an iGPU/virtual DRM node is the active renderer; keep the
    // accelerated path there. Only fall back to module presence when sysfs
    // exposes no inspectable DRM device driver symlinks at all.
    if saw_drm_driver {
        return false;
    }
    ["nvidia_drm", "nvidia"]
        .iter()
        .any(|module| sys_root.join("module").join(module).is_dir())
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::fs;

    use super::{nvidia_drm_active_in, should_disable_dmabuf_renderer};

    fn env<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<OsString> + 'a {
        move |name| {
            pairs
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| OsString::from(value))
        }
    }

    #[test]
    fn explicit_user_setting_is_never_overridden() {
        let vars = env(&[
            ("WEBKIT_DISABLE_DMABUF_RENDERER", "0"),
            ("WAYLAND_DISPLAY", "wayland-0"),
        ]);
        assert!(!should_disable_dmabuf_renderer(vars, true));
    }

    #[test]
    fn wayland_session_disables_dmabuf_renderer() {
        assert!(should_disable_dmabuf_renderer(
            env(&[("WAYLAND_DISPLAY", "wayland-0")]),
            false
        ));
        assert!(!should_disable_dmabuf_renderer(
            env(&[("WAYLAND_DISPLAY", "")]),
            false
        ));
    }

    #[test]
    fn nvidia_drm_disables_dmabuf_renderer_on_x11() {
        assert!(should_disable_dmabuf_renderer(env(&[]), true));
        assert!(!should_disable_dmabuf_renderer(env(&[]), false));
    }

    #[cfg(unix)]
    #[test]
    fn detects_nvidia_drm_from_drm_node_symlink() {
        use std::os::unix::fs::symlink;

        let sys = tempfile::tempdir().unwrap();
        let render = sys.path().join("class/drm/renderD128/device");
        fs::create_dir_all(&render).unwrap();
        symlink(
            "../../../../bus/pci/drivers/nvidia-drm",
            render.join("driver"),
        )
        .unwrap();
        assert!(nvidia_drm_active_in(sys.path()));

        // Real NVIDIA Linux PCI drivers symlink device/driver to .../drivers/nvidia.
        let sys_pci = tempfile::tempdir().unwrap();
        let card0 = sys_pci.path().join("class/drm/card0/device");
        fs::create_dir_all(&card0).unwrap();
        symlink("../../../../bus/pci/drivers/nvidia", card0.join("driver")).unwrap();
        assert!(nvidia_drm_active_in(sys_pci.path()));

        // Connector entries like card0-HDMI-A-1 have no device/driver symlink
        // and must not suppress the /sys/module fallback.
        let sys_conn = tempfile::tempdir().unwrap();
        fs::create_dir_all(sys_conn.path().join("class/drm/card0-HDMI-A-1")).unwrap();
        fs::create_dir_all(sys_conn.path().join("module/nvidia_drm")).unwrap();
        assert!(nvidia_drm_active_in(sys_conn.path()));
    }

    #[cfg(unix)]
    #[test]
    fn ignores_non_nvidia_drm_drivers() {
        use std::os::unix::fs::symlink;

        let sys = tempfile::tempdir().unwrap();
        let card = sys.path().join("class/drm/card0/device");
        let render = sys.path().join("class/drm/renderD128/device");
        fs::create_dir_all(&card).unwrap();
        fs::create_dir_all(&render).unwrap();
        symlink("../../../../bus/pci/drivers/i915", card.join("driver")).unwrap();
        symlink("../../../../bus/pci/drivers/vmwgfx", render.join("driver")).unwrap();
        assert!(!nvidia_drm_active_in(sys.path()));
    }

    #[cfg(unix)]
    #[test]
    fn active_non_nvidia_drm_node_wins_over_loaded_nvidia_module() {
        use std::os::unix::fs::symlink;

        let sys = tempfile::tempdir().unwrap();
        let card = sys.path().join("class/drm/card0/device");
        fs::create_dir_all(&card).unwrap();
        symlink("../../../../bus/pci/drivers/i915", card.join("driver")).unwrap();
        fs::create_dir_all(sys.path().join("module/nvidia")).unwrap();
        assert!(!nvidia_drm_active_in(sys.path()));
    }

    #[test]
    fn falls_back_to_nvidia_kernel_module() {
        let sys = tempfile::tempdir().unwrap();
        fs::create_dir_all(sys.path().join("module/nvidia")).unwrap();
        assert!(nvidia_drm_active_in(sys.path()));

        let empty = tempfile::tempdir().unwrap();
        assert!(!nvidia_drm_active_in(empty.path()));
    }

    #[test]
    fn host_fontconfig_exports_only_missing_existing_paths() {
        let dir = tempfile::tempdir().unwrap();
        let fonts = dir.path().join("fonts");
        fs::create_dir_all(&fonts).unwrap();
        fs::write(fonts.join("fonts.conf"), "<fontconfig/>").unwrap();

        let all = super::missing_host_fontconfig_env(env(&[]), &fonts);
        assert_eq!(
            all,
            vec![
                (super::FONTCONFIG_PATH, Some(fonts.clone())),
                (super::FONTCONFIG_FILE, Some(fonts.join("fonts.conf"))),
            ]
        );

        let preserved_file = super::missing_host_fontconfig_env(
            env(&[("FONTCONFIG_FILE", "/custom/fonts.conf")]),
            &fonts,
        );
        assert!(preserved_file.is_empty());

        let preserved_path = super::missing_host_fontconfig_env(
            env(&[("FONTCONFIG_PATH", "/custom/fonts")]),
            &fonts,
        );
        assert!(preserved_path.is_empty());

        let colon_mixed_path = super::missing_host_fontconfig_env(
            env(&[
                ("APPDIR", "/tmp/.mount_pa123"),
                (
                    "FONTCONFIG_PATH",
                    "/tmp/.mount_pa123/etc/fonts:/home/user/.config/myfonts",
                ),
            ]),
            &fonts,
        );
        assert!(colon_mixed_path.is_empty());

        let external_path_with_appdir_file = super::missing_host_fontconfig_env(
            env(&[
                ("APPDIR", "/tmp/.mount_pa123"),
                ("FONTCONFIG_PATH", "/home/user/.config/myfonts"),
                ("FONTCONFIG_FILE", "/tmp/.mount_pa123/etc/fonts/fonts.conf"),
            ]),
            &fonts,
        );
        assert_eq!(
            external_path_with_appdir_file,
            vec![(super::FONTCONFIG_FILE, None)]
        );

        let appdir_internal = super::missing_host_fontconfig_env(
            env(&[
                ("APPDIR", "/tmp/.mount_pa123"),
                ("FONTCONFIG_PATH", "/tmp/.mount_pa123/etc/fonts"),
                ("FONTCONFIG_FILE", "/tmp/.mount_pa123/etc/fonts/fonts.conf"),
            ]),
            &fonts,
        );
        assert_eq!(appdir_internal, all);
    }

    #[test]
    fn default_freetype_properties_respects_user_override() {
        assert_eq!(
            super::default_linux_freetype_properties(env(&[])),
            Some(super::LINUX_DEFAULT_FREETYPE_PROPERTIES)
        );
        assert_eq!(
            super::default_linux_freetype_properties(env(&[("FREETYPE_PROPERTIES", "")])),
            None
        );
        assert_eq!(
            super::default_linux_freetype_properties(env(&[(
                "FREETYPE_PROPERTIES",
                "cff:no-stem-darkening=1",
            )])),
            None
        );
    }
}
