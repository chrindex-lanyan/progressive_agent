//! Data directory resolution matching the Core's existing rules.
//!
//! The shell always passes an absolute `PA_DATA_DIR` to Core. That keeps the
//! current working directory (which we set to `$HOME`) from deciding where
//! state lands, and it keeps desktop and CLI/browser workbenches on one state
//! directory instead of creating a second session store.

use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};

use crate::{Error, Result};

#[derive(Clone, Debug)]
pub struct DesktopPaths {
    pub data_dir: PathBuf,
    pub data_home: PathBuf,
    pub log_file: PathBuf,
}

impl DesktopPaths {
    pub fn from_environment(env: impl Fn(&str) -> Option<OsString>) -> Result<Self> {
        let home = env("HOME")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute());
        let xdg_state = env("XDG_STATE_HOME")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute());
        let xdg_data = env("XDG_DATA_HOME")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute());
        let requested = env("PA_DATA_DIR").map(PathBuf::from);
        if requested.as_ref().is_some_and(|path| !path.is_absolute()) {
            return Err(Error::message("PA_DATA_DIR must be an absolute path"));
        }
        let legacy = home.as_ref().map(|home| home.join(".progressive-agent"));
        let data_dir = resolve_data_dir(
            requested.as_deref(),
            home.as_deref(),
            xdg_state.as_deref(),
            legacy.as_deref(),
        )?;
        let data_home = xdg_data
            .or_else(|| home.map(|home| home.join(".local/share")))
            .ok_or_else(|| {
                Error::message("cannot resolve a data home: set XDG_DATA_HOME or HOME")
            })?;
        Ok(Self {
            log_file: data_dir.join("desktop.log"),
            data_dir,
            data_home,
        })
    }

    pub fn from_process_environment() -> Result<Self> {
        Self::from_environment(|name| std::env::var_os(name))
    }

    pub fn ensure(&self) -> Result<()> {
        ensure_private_dir(&self.data_dir)?;
        // XDG_DATA_HOME is shared with other applications; create it if needed
        // but never chmod the shared root. prepare_runtime creates its own
        // private `progressive-agent/desktop-runtime` subtree.
        fs::create_dir_all(&self.data_home)?;
        Ok(())
    }
}

/// Resolve the state directory without creating it.
///
/// Precedence mirrors Core: an explicit absolute `PA_DATA_DIR`, then an
/// existing legacy `.progressive-agent`, then the account's XDG state home.
pub fn resolve_data_dir(
    explicit: Option<&Path>,
    home: Option<&Path>,
    xdg_state: Option<&Path>,
    legacy: Option<&Path>,
) -> Result<PathBuf> {
    if let Some(explicit) = explicit {
        if !explicit.is_absolute() {
            return Err(Error::message("PA_DATA_DIR must be an absolute path"));
        }
        return Ok(explicit.to_path_buf());
    }
    if let Some(legacy) = legacy
        && fs::symlink_metadata(legacy).is_ok()
    {
        return Ok(legacy.to_path_buf());
    }
    if let Some(state) = xdg_state.filter(|path| path.is_absolute()) {
        return Ok(state.join("progressive-agent"));
    }
    if let Some(home) = home.filter(|path| path.is_absolute()) {
        return Ok(home.join(".local/state/progressive-agent"));
    }
    Err(Error::message(
        "cannot resolve the Core data directory: set PA_DATA_DIR, XDG_STATE_HOME or HOME",
    ))
}

pub fn resolve_data_home(home: Option<&Path>, xdg_data: Option<&Path>) -> Result<PathBuf> {
    if let Some(data) = xdg_data.filter(|path| path.is_absolute()) {
        return Ok(data.to_path_buf());
    }
    if let Some(home) = home.filter(|path| path.is_absolute()) {
        return Ok(home.join(".local/share"));
    }
    Err(Error::message(
        "cannot resolve a data home: set XDG_DATA_HOME or HOME",
    ))
}

#[cfg(unix)]
pub fn ensure_private_dir(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    fs::create_dir_all(path)?;
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_dir() {
        return Err(Error::message(format!(
            "{} exists but is not a directory",
            path.display()
        )));
    }
    let mut permissions = metadata.permissions();
    permissions.set_mode(0o700);
    fs::set_permissions(path, permissions)?;
    Ok(())
}

#[cfg(not(unix))]
pub fn ensure_private_dir(path: &Path) -> Result<()> {
    fs::create_dir_all(path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    #[test]
    fn explicit_absolute_data_dir_wins() {
        let dir = tempfile::tempdir().unwrap();
        let resolved = resolve_data_dir(
            Some(&dir.path().join("state")),
            Some(Path::new("/home/user")),
            Some(Path::new("/home/user/.local/state")),
            None,
        )
        .unwrap();
        assert_eq!(resolved, dir.path().join("state"));
    }

    #[test]
    fn relative_explicit_data_dir_is_rejected() {
        assert!(resolve_data_dir(Some(Path::new("relative")), None, None, None).is_err());
    }

    #[test]
    fn existing_legacy_directory_wins_over_xdg_state() {
        let home = tempfile::tempdir().unwrap();
        let legacy = home.path().join(".progressive-agent");
        fs::create_dir(&legacy).unwrap();
        let resolved = resolve_data_dir(
            None,
            Some(home.path()),
            Some(&home.path().join("state")),
            Some(&legacy),
        )
        .unwrap();
        assert_eq!(resolved, legacy);
    }

    #[test]
    fn xdg_state_is_used_when_no_legacy_state_exists() {
        let home = tempfile::tempdir().unwrap();
        let legacy = home.path().join(".progressive-agent");
        let state = home.path().join("state");
        let resolved =
            resolve_data_dir(None, Some(home.path()), Some(&state), Some(&legacy)).unwrap();
        assert_eq!(resolved, state.join("progressive-agent"));
    }

    #[test]
    fn home_fallback_is_used_without_xdg_state() {
        let home = tempfile::tempdir().unwrap();
        let resolved = resolve_data_dir(
            None,
            Some(home.path()),
            None,
            Some(&home.path().join("legacy")),
        )
        .unwrap();
        assert_eq!(resolved, home.path().join(".local/state/progressive-agent"));
    }

    #[test]
    fn environment_resolution_sets_log_file_next_to_core_state() {
        let home = tempfile::tempdir().unwrap();
        let home_value = home.path().as_os_str().to_owned();
        let paths = DesktopPaths::from_environment(|name| match name {
            "HOME" => Some(home_value.clone()),
            "XDG_STATE_HOME" => Some(home.path().join("state").into_os_string()),
            "XDG_DATA_HOME" => Some(home.path().join("data").into_os_string()),
            _ => None,
        })
        .unwrap();
        assert_eq!(paths.data_dir, home.path().join("state/progressive-agent"));
        assert_eq!(paths.data_home, home.path().join("data"));
        assert_eq!(paths.log_file, paths.data_dir.join("desktop.log"));
        paths.ensure().unwrap();
        assert!(paths.data_dir.is_dir());
    }

    #[test]
    fn relative_pa_data_dir_is_rejected() {
        let result = DesktopPaths::from_environment(|name| match name {
            "PA_DATA_DIR" => Some(OsString::from("relative")),
            "HOME" => Some(OsString::from("/home/user")),
            _ => None,
        });
        assert!(result.is_err());
    }
}
