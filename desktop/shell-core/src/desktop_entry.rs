//! Linux AppImage desktop entry & icon synchronization.
//!
//! Under Wayland (GNOME Shell, Ubuntu Dock, KDE Plasma), compositors ignore
//! X11 `_NET_WM_ICON` and resolve taskbar/dock/Alt-Tab icons solely by
//! matching the window's Wayland `app_id` against a `.desktop` file in
//! `$XDG_DATA_HOME/applications` (default `~/.local/share/applications`).
//! Running a standalone `.AppImage` never installs a `.desktop` file on its
//! own, leaving a generic gear icon unless one is present.
//!
//! This module writes a minimal, `NoDisplay=true` user `.desktop` file plus
//! a stable PNG icon only when running from an AppImage (`APPDIR`/`APPIMAGE`),
//! while strictly deferring to any user- or integrator-managed `.desktop`
//! file (e.g., Gear Lever or AppImageLauncher).

use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

/// Wayland `app_id` / X11 `WM_CLASS` emitted by the Linux desktop shell.
pub const APP_DESKTOP_ID: &str = "progressive-agent-desktop";
/// First-line marker identifying `.desktop` entries managed by this helper.
pub const MANAGED_DESKTOP_MARKER: &str = "# Managed by Progressive Agent AppImage";
/// Environment variable opt-out (`!= ""` and `!= "0"` disables auto-sync).
pub const NO_DESKTOP_ENTRY_ENV: &str = "PA_DESKTOP_NO_DESKTOP_ENTRY";

const MAX_SCAN_DESKTOP_FILES: usize = 512;
const MAX_READ_DESKTOP_BYTES: u64 = 16 * 1024;

/// Outcome of syncing the Linux AppImage `.desktop` entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DesktopEntrySync {
    /// Disabled by env opt-out, not running inside an AppImage, or missing env.
    Skipped,
    /// An external user/integrator `.desktop` entry already handles this app.
    PreservedExternal,
    /// Managed `.desktop` entry and icon are already up to date.
    Unchanged {
        desktop_path: PathBuf,
        icon_path: PathBuf,
    },
    /// Managed `.desktop` entry and/or icon were created or updated.
    Updated {
        desktop_path: PathBuf,
        icon_path: PathBuf,
    },
}

/// Resolves the user XDG data directory (`$XDG_DATA_HOME` or `$HOME/.local/share`).
pub fn resolve_xdg_data_home<F>(env_var: F) -> Option<PathBuf>
where
    F: Fn(&str) -> Option<OsString>,
{
    if let Some(raw) = env_var("XDG_DATA_HOME").filter(|v| !v.is_empty()) {
        let path = PathBuf::from(raw);
        if path.is_absolute() {
            return Some(path);
        }
    }
    let home = env_var("HOME").filter(|v| !v.is_empty())?;
    let home_path = PathBuf::from(home);
    if !home_path.is_absolute() {
        return None;
    }
    Some(home_path.join(".local").join("share"))
}

/// Escapes an executable path for a freedesktop `.desktop` `Exec=` double-quoted argument.
pub fn escape_desktop_exec_arg(path: &str) -> Option<String> {
    if path.is_empty() || path.chars().any(|c| matches!(c, '\n' | '\r' | '\0')) {
        return None;
    }
    let mut out = String::with_capacity(path.len() + 2);
    out.push('"');
    for ch in path.chars() {
        match ch {
            '\\' | '"' | '`' | '$' => {
                out.push('\\');
                out.push(ch);
            }
            '%' => out.push_str("%%"),
            _ => out.push(ch),
        }
    }
    out.push('"');
    Some(out)
}

/// Renders our managed `NoDisplay=true` `.desktop` entry content.
pub fn render_managed_desktop_entry(exec_path: &Path, icon_path: &Path) -> Option<String> {
    let exec_str = exec_path.to_str()?;
    let icon_str = icon_path.to_str()?;
    if icon_str.is_empty() || icon_str.chars().any(|c| matches!(c, '\n' | '\r' | '\0')) {
        return None;
    }
    let quoted_exec = escape_desktop_exec_arg(exec_str)?;
    Some(format!(
        "{MANAGED_DESKTOP_MARKER}\n\
         [Desktop Entry]\n\
         Type=Application\n\
         Name=Progressive Agent\n\
         Comment=Local-first coding workbench powered by Progressive Agent\n\
         Exec={quoted_exec}\n\
         Icon={icon_str}\n\
         Terminal=false\n\
         Categories=Development;\n\
         StartupWMClass={APP_DESKTOP_ID}\n\
         NoDisplay=true\n"
    ))
}

/// Ensures a managed user `.desktop` entry and icon exist when running as a
/// Linux AppImage so Wayland compositors (GNOME Shell, KDE Plasma) show the
/// Progressive Agent icon in the dock, taskbar, and Alt-Tab switcher.
pub fn sync_appimage_desktop_entry<F>(
    env_var: F,
    current_exe: Option<&Path>,
    icon_png_bytes: &[u8],
) -> io::Result<DesktopEntrySync>
where
    F: Fn(&str) -> Option<OsString>,
{
    if env_var(NO_DESKTOP_ENTRY_ENV).is_some_and(|v| !v.is_empty() && v != "0") {
        return Ok(DesktopEntrySync::Skipped);
    }
    let appdir_set = env_var("APPDIR").is_some_and(|v| !v.is_empty());
    let appimage = env_var("APPIMAGE")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .filter(|p| p.is_absolute());
    if !appdir_set && appimage.is_none() {
        return Ok(DesktopEntrySync::Skipped);
    }
    let Some(exec_path) = appimage.or_else(|| {
        current_exe
            .filter(|p| p.is_absolute())
            .map(Path::to_path_buf)
    }) else {
        return Ok(DesktopEntrySync::Skipped);
    };
    let Some(xdg_data_home) = resolve_xdg_data_home(&env_var) else {
        return Ok(DesktopEntrySync::Skipped);
    };
    if icon_png_bytes.is_empty() {
        return Ok(DesktopEntrySync::Skipped);
    }
    sync_desktop_entry_at(&xdg_data_home, &exec_path, icon_png_bytes)
}

fn sync_desktop_entry_at(
    xdg_data_home: &Path,
    exec_path: &Path,
    icon_png_bytes: &[u8],
) -> io::Result<DesktopEntrySync> {
    let applications_dir = xdg_data_home.join("applications");
    let desktop_file_name = format!("{APP_DESKTOP_ID}.desktop");
    let desktop_path = applications_dir.join(&desktop_file_name);
    let icon_dir = xdg_data_home
        .join("icons")
        .join("hicolor")
        .join("128x128")
        .join("apps");
    let icon_path = icon_dir.join(format!("{APP_DESKTOP_ID}.png"));

    let existing_managed = match fs::symlink_metadata(&desktop_path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_file() {
                return Ok(DesktopEntrySync::PreservedExternal);
            }
            if !file_starts_with_marker(&desktop_path)? {
                return Ok(DesktopEntrySync::PreservedExternal);
            }
            true
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => false,
        Err(err) => return Err(err),
    };

    if has_external_wmclass_entry(&applications_dir, &desktop_file_name)? {
        if existing_managed {
            // Remove stale managed NoDisplay=true entry so the user's visible
            // shortcut (e.g., from Gear Lever or AppImageLauncher) owns the window.
            let _ = fs::remove_file(&desktop_path);
        }
        return Ok(DesktopEntrySync::PreservedExternal);
    }

    let Some(desktop_content) = render_managed_desktop_entry(exec_path, &icon_path) else {
        return Ok(DesktopEntrySync::Skipped);
    };

    fs::create_dir_all(&icon_dir)?;
    fs::create_dir_all(&applications_dir)?;

    let icon_changed = write_file_atomic_if_changed(&icon_path, icon_png_bytes)?;
    let desktop_changed = write_file_atomic_if_changed(&desktop_path, desktop_content.as_bytes())?;

    if icon_changed || desktop_changed {
        Ok(DesktopEntrySync::Updated {
            desktop_path,
            icon_path,
        })
    } else {
        Ok(DesktopEntrySync::Unchanged {
            desktop_path,
            icon_path,
        })
    }
}

fn read_bounded_text(path: &Path) -> io::Result<String> {
    let file = fs::File::open(path)?;
    let mut buf = Vec::new();
    file.take(MAX_READ_DESKTOP_BYTES).read_to_end(&mut buf)?;
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

fn file_starts_with_marker(path: &Path) -> io::Result<bool> {
    let text = read_bounded_text(path)?;
    Ok(text.lines().next() == Some(MANAGED_DESKTOP_MARKER))
}

fn has_external_wmclass_entry(applications_dir: &Path, skip_name: &str) -> io::Result<bool> {
    let entries = match fs::read_dir(applications_dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(err),
    };
    let needle = format!("StartupWMClass={APP_DESKTOP_ID}");
    for entry in entries.take(MAX_SCAN_DESKTOP_FILES).flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if name_str == skip_name || !name_str.ends_with(".desktop") {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_file() {
            continue;
        }
        let Ok(text) = read_bounded_text(&path) else {
            continue;
        };
        if text.lines().next() == Some(MANAGED_DESKTOP_MARKER) {
            continue;
        }
        if text.lines().any(|line| line.trim() == needle) {
            return Ok(true);
        }
    }
    Ok(false)
}

pub(crate) fn write_file_atomic_if_changed(target: &Path, desired: &[u8]) -> io::Result<bool> {
    match fs::symlink_metadata(target) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_file() {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!(
                        "refusing to overwrite non-regular file {}",
                        target.display()
                    ),
                ));
            }
            if meta.len() == desired.len() as u64
                && fs::read(target).ok().as_deref() == Some(desired)
            {
                return Ok(false);
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }

    let parent = target.parent().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "target path has no parent directory",
        )
    })?;
    let stem = target
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("desktop");
    let pid = std::process::id();
    let mut attempt = 0u32;
    let (mut file, tmp_path) = loop {
        let candidate = parent.join(format!(".{stem}.tmp.{pid}.{attempt}"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => break (file, candidate),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists && attempt < 64 => {
                attempt += 1;
            }
            Err(err) => return Err(err),
        }
    };

    if let Err(err) = file.write_all(desired).and_then(|()| file.sync_all()) {
        drop(file);
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    drop(file);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o644));
    }

    if let Err(err) = fs::rename(&tmp_path, target) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use tempfile::TempDir;

    fn env_from(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<OsString> {
        let map: HashMap<String, OsString> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), OsString::from(v)))
            .collect();
        move |name: &str| map.get(name).cloned()
    }

    #[test]
    fn skips_when_not_running_as_appimage_or_opted_out() {
        let tmp = TempDir::new().unwrap();
        let data = tmp.path().to_str().unwrap();
        let res = sync_appimage_desktop_entry(
            env_from(&[("XDG_DATA_HOME", data)]),
            Some(tmp.path().join("bin").as_path()),
            b"png",
        )
        .unwrap();
        assert_eq!(res, DesktopEntrySync::Skipped);

        let appimage_path = tmp.path().join("PA.AppImage");
        let opted_out = sync_appimage_desktop_entry(
            env_from(&[
                ("XDG_DATA_HOME", data),
                ("APPIMAGE", appimage_path.to_str().unwrap()),
                (NO_DESKTOP_ENTRY_ENV, "1"),
            ]),
            None,
            b"png",
        )
        .unwrap();
        assert_eq!(opted_out, DesktopEntrySync::Skipped);
    }

    #[test]
    fn creates_updates_and_is_idempotent_for_managed_appimage_entry() {
        let tmp = TempDir::new().unwrap();
        let data = tmp.path().join("xdg");
        let appimage_v1 = tmp.path().join("My Apps").join("PA 100% $v1.AppImage");
        let png = b"\x89PNG\r\n\x1a\nfake-icon";

        let first = sync_appimage_desktop_entry(
            env_from(&[
                ("XDG_DATA_HOME", data.to_str().unwrap()),
                ("APPIMAGE", appimage_v1.to_str().unwrap()),
            ]),
            None,
            png,
        )
        .unwrap();
        let (desktop_path, icon_path) = match first {
            DesktopEntrySync::Updated {
                desktop_path,
                icon_path,
            } => (desktop_path, icon_path),
            other => panic!("expected Updated, got {other:?}"),
        };
        assert_eq!(fs::read(&icon_path).unwrap(), png);
        let text = fs::read_to_string(&desktop_path).unwrap();
        assert!(text.starts_with(MANAGED_DESKTOP_MARKER));
        assert!(text.contains("StartupWMClass=progressive-agent-desktop\n"));
        assert!(text.contains("NoDisplay=true\n"));
        assert!(text.contains(&format!("Icon={}\n", icon_path.display())));
        assert!(text.contains("100%% \\$v1.AppImage\""));

        // Second identical run is a no-op.
        let second = sync_appimage_desktop_entry(
            env_from(&[
                ("XDG_DATA_HOME", data.to_str().unwrap()),
                ("APPIMAGE", appimage_v1.to_str().unwrap()),
            ]),
            None,
            png,
        )
        .unwrap();
        assert_eq!(
            second,
            DesktopEntrySync::Unchanged {
                desktop_path: desktop_path.clone(),
                icon_path: icon_path.clone(),
            }
        );

        // Moving the AppImage updates the managed Exec path cleanly.
        let appimage_v2 = tmp.path().join("PA-v2.AppImage");
        let third = sync_appimage_desktop_entry(
            env_from(&[
                ("XDG_DATA_HOME", data.to_str().unwrap()),
                ("APPIMAGE", appimage_v2.to_str().unwrap()),
            ]),
            None,
            png,
        )
        .unwrap();
        assert!(matches!(third, DesktopEntrySync::Updated { .. }));
        assert!(
            fs::read_to_string(&desktop_path)
                .unwrap()
                .contains("PA-v2.AppImage\"")
        );
    }

    #[test]
    fn preserves_external_desktop_entry_and_retires_competing_managed_entry() {
        let tmp = TempDir::new().unwrap();
        let data = tmp.path().join("xdg");
        let apps = data.join("applications");
        fs::create_dir_all(&apps).unwrap();
        let appimage = tmp.path().join("PA.AppImage");

        // Case 1: User-owned progressive-agent-desktop.desktop is never overwritten.
        let user_desktop = apps.join("progressive-agent-desktop.desktop");
        fs::write(
            &user_desktop,
            "[Desktop Entry]\nName=Custom PA\nStartupWMClass=progressive-agent-desktop\n",
        )
        .unwrap();
        let res = sync_appimage_desktop_entry(
            env_from(&[
                ("XDG_DATA_HOME", data.to_str().unwrap()),
                ("APPIMAGE", appimage.to_str().unwrap()),
            ]),
            None,
            b"png",
        )
        .unwrap();
        assert_eq!(res, DesktopEntrySync::PreservedExternal);
        assert!(
            fs::read_to_string(&user_desktop)
                .unwrap()
                .contains("Custom PA")
        );

        // Case 2: First create a managed entry, then simulate Gear Lever adding
        // its own visible .desktop with StartupWMClass=progressive-agent-desktop.
        fs::remove_file(&user_desktop).unwrap();
        assert!(matches!(
            sync_appimage_desktop_entry(
                env_from(&[
                    ("XDG_DATA_HOME", data.to_str().unwrap()),
                    ("APPIMAGE", appimage.to_str().unwrap()),
                ]),
                None,
                b"png",
            )
            .unwrap(),
            DesktopEntrySync::Updated { .. }
        ));
        assert!(user_desktop.exists());

        let gear_lever = apps.join("gearlever_progressive_agent.desktop");
        fs::write(
            &gear_lever,
            "[Desktop Entry]\nName=Progressive Agent\nStartupWMClass=progressive-agent-desktop\n",
        )
        .unwrap();
        let res2 = sync_appimage_desktop_entry(
            env_from(&[
                ("XDG_DATA_HOME", data.to_str().unwrap()),
                ("APPIMAGE", appimage.to_str().unwrap()),
            ]),
            None,
            b"png",
        )
        .unwrap();
        assert_eq!(res2, DesktopEntrySync::PreservedExternal);
        assert!(
            !user_desktop.exists(),
            "stale managed NoDisplay=true file must be removed when external desktop entry exists"
        );
    }

    #[test]
    fn escape_desktop_exec_arg_rejects_control_chars_and_escapes_metachars() {
        assert_eq!(escape_desktop_exec_arg(""), None);
        assert_eq!(escape_desktop_exec_arg("/tmp/a\nb"), None);
        assert_eq!(
            escape_desktop_exec_arg(r#"/opt/a "b" `c` $d %f\g.AppImage"#).as_deref(),
            Some(r#""/opt/a \"b\" \`c\` \$d %%f\\g.AppImage""#)
        );
    }
}
