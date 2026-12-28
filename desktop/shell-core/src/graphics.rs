//! Linux WebView graphics preferences, resolved before GTK starts.

use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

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

const GRAPHICS_FILE: &str = "desktop-graphics.json";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum GraphicsMode {
    #[default]
    Auto,
    Shm,
    Software,
}

impl GraphicsMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Shm => "shm",
            Self::Software => "software",
        }
    }
}

#[derive(Deserialize, Serialize)]
struct GraphicsConfig {
    mode: GraphicsMode,
}

pub fn load_graphics_mode(data_dir: &Path) -> io::Result<GraphicsMode> {
    match fs::read(data_dir.join(GRAPHICS_FILE)) {
        Ok(bytes) => Ok(serde_json::from_slice::<GraphicsConfig>(&bytes)?.mode),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(GraphicsMode::Auto),
        Err(error) => Err(error),
    }
}

pub fn save_graphics_mode(data_dir: &Path, mode: GraphicsMode) -> io::Result<()> {
    crate::ensure_private_dir(data_dir).map_err(io::Error::other)?;
    let bytes = serde_json::to_vec(&GraphicsConfig { mode })?;
    crate::desktop_entry::write_file_atomic_if_changed(&data_dir.join(GRAPHICS_FILE), &bytes)?;
    Ok(())
}

// Debian's NVIDIA check can disable the backing store before WebKit tests
// FORCE_SHM. Opt in to the renderer, then limit its transport to shared memory.
const SHM_ENV: &[&str] = &[
    "WEBKIT_FORCE_DMABUF_RENDERER",
    "WEBKIT_DMABUF_RENDERER_FORCE_SHM",
];
const SOFTWARE_ENV: &[&str] = &[
    "WEBKIT_DISABLE_COMPOSITING_MODE",
    "WEBKIT_SKIA_ENABLE_CPU_RENDERING",
];

#[derive(Clone, Copy, Debug)]
pub struct GraphicsStartup {
    pub mode: GraphicsMode,
    pub nvidia: bool,
    pub overridden: bool,
}

impl GraphicsStartup {
    pub fn resolve(
        mode: GraphicsMode,
        nvidia: bool,
        env: impl Fn(&str) -> Option<OsString>,
    ) -> Self {
        // Explicit zeroes are meaningful. Do not mix a caller-selected path
        // with half of a desktop profile.
        let overridden = SHM_ENV
            .iter()
            .chain(SOFTWARE_ENV)
            .chain(&[
                WEBKIT_DISABLE_DMABUF_RENDERER,
                "WEBKIT_FORCE_COMPOSITING_MODE",
                "WEBKIT_DMABUF_RENDERER_DISABLE_GBM",
            ])
            .any(|key| env(key).is_some());
        Self {
            mode,
            nvidia,
            overridden,
        }
    }

    fn resolved_mode(&self) -> GraphicsMode {
        match self.mode {
            GraphicsMode::Auto if self.nvidia => GraphicsMode::Shm,
            mode => mode,
        }
    }

    /// The selected startup policy. Actual compositing is reported by WebKit.
    pub fn profile(&self) -> &'static str {
        if self.overridden {
            return "external";
        }
        match self.resolved_mode() {
            GraphicsMode::Auto => "default",
            mode => mode.as_str(),
        }
    }

    pub fn enabled_variables(&self) -> &'static [&'static str] {
        if self.overridden {
            return &[];
        }
        match self.resolved_mode() {
            GraphicsMode::Auto => &[],
            GraphicsMode::Shm => SHM_ENV,
            GraphicsMode::Software => SOFTWARE_ENV,
        }
    }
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

    use super::*;

    fn env<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<OsString> + 'a {
        move |name| {
            pairs
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| OsString::from(value))
        }
    }

    #[test]
    fn explicit_renderer_variables_override_the_whole_profile() {
        for (key, value) in [
            ("WEBKIT_DISABLE_DMABUF_RENDERER", "0"),
            ("WEBKIT_FORCE_DMABUF_RENDERER", "1"),
            ("WEBKIT_DMABUF_RENDERER_FORCE_SHM", "0"),
            ("WEBKIT_DISABLE_COMPOSITING_MODE", "1"),
            ("WEBKIT_SKIA_ENABLE_CPU_RENDERING", "0"),
            ("WEBKIT_FORCE_COMPOSITING_MODE", "0"),
            ("WEBKIT_DMABUF_RENDERER_DISABLE_GBM", "1"),
        ] {
            for mode in [
                GraphicsMode::Auto,
                GraphicsMode::Shm,
                GraphicsMode::Software,
            ] {
                let startup = GraphicsStartup::resolve(mode, true, env(&[(key, value)]));
                assert_eq!(startup.profile(), "external");
                assert!(startup.enabled_variables().is_empty());
            }
        }
    }

    #[test]
    fn automatic_graphics_only_selects_shm_on_nvidia() {
        for display in ["", "wayland-0"] {
            let vars = [("WAYLAND_DISPLAY", display)];
            let system = GraphicsStartup::resolve(GraphicsMode::Auto, false, env(&vars));
            assert_eq!(system.profile(), "default");
            assert!(system.enabled_variables().is_empty());
            let nvidia = GraphicsStartup::resolve(GraphicsMode::Auto, true, env(&vars));
            assert_eq!(nvidia.profile(), "shm");
            assert_eq!(
                nvidia.enabled_variables(),
                &[
                    "WEBKIT_FORCE_DMABUF_RENDERER",
                    "WEBKIT_DMABUF_RENDERER_FORCE_SHM"
                ]
            );
        }
    }

    #[test]
    fn saved_mode_applies_to_the_next_launch_only_in_its_pa_data_directory() {
        let root = tempfile::tempdir().unwrap();
        let pa = root.path().join("pa");
        assert_eq!(load_graphics_mode(&pa).unwrap(), GraphicsMode::Auto);
        assert!(!pa.exists());
        let start =
            |nvidia| GraphicsStartup::resolve(load_graphics_mode(&pa).unwrap(), nvidia, env(&[]));
        save_graphics_mode(&pa, GraphicsMode::Shm).unwrap();
        let running = start(false);
        assert_eq!(running.enabled_variables(), SHM_ENV);
        save_graphics_mode(&pa, GraphicsMode::Software).unwrap();
        assert_eq!(running.profile(), "shm");
        assert_eq!(start(true).profile(), "software");
        assert_eq!(
            start(true).enabled_variables(),
            &[
                "WEBKIT_DISABLE_COMPOSITING_MODE",
                "WEBKIT_SKIA_ENABLE_CPU_RENDERING"
            ]
        );
        assert_eq!(load_graphics_mode(root.path()).unwrap(), GraphicsMode::Auto);
        save_graphics_mode(&pa, GraphicsMode::Auto).unwrap();
        assert_eq!(start(false).profile(), "default");
    }

    #[test]
    fn unreadable_graphics_setting_can_be_replaced_from_the_tray() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(GRAPHICS_FILE);
        fs::write(&path, b"not json").unwrap();
        assert!(load_graphics_mode(dir.path()).is_err());
        save_graphics_mode(dir.path(), GraphicsMode::Software).unwrap();
        assert_eq!(fs::read_to_string(path).unwrap(), r#"{"mode":"software"}"#);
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
