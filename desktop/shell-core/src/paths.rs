//! Data directory resolution matching the Core's existing rules.
//!
//! The shell always passes an absolute `PA_DATA_DIR` to Core. That keeps the
//! current working directory (which we set to `$HOME`) from deciding where
//! state lands, and it keeps desktop and CLI/browser workbenches on one state
//! directory instead of creating a second session store.

use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::cli::{LaunchOptions, normalize_against};
use crate::{Error, Result};

#[derive(Deserialize)]
struct ConfigDataDirs {
    #[serde(default)]
    data_dir: Option<PathBuf>,
    #[serde(default)]
    workspaces: Option<ConfigWorkspacesDir>,
}

#[derive(Deserialize)]
struct ConfigWorkspacesDir {
    #[serde(default)]
    data_dir: Option<PathBuf>,
}

#[derive(Clone, Debug)]
pub struct DesktopPaths {
    pub data_dir: PathBuf,
    pub data_home: PathBuf,
    pub log_file: PathBuf,
}

impl DesktopPaths {
    pub fn resolve(
        options: &LaunchOptions,
        env: impl Fn(&str) -> Option<OsString>,
    ) -> Result<Self> {
        let abs_env = |name: &str| {
            env(name)
                .filter(|value| !value.is_empty())
                .map(PathBuf::from)
                .filter(|path| path.is_absolute())
        };
        #[cfg(windows)]
        let home = abs_env("USERPROFILE").or_else(|| abs_env("HOME"));
        #[cfg(not(windows))]
        let home = abs_env("HOME");

        #[cfg(windows)]
        let xdg_state = abs_env("LOCALAPPDATA").or_else(|| abs_env("XDG_STATE_HOME"));
        #[cfg(not(windows))]
        let xdg_state = abs_env("XDG_STATE_HOME");

        #[cfg(windows)]
        let xdg_data = abs_env("LOCALAPPDATA").or_else(|| abs_env("XDG_DATA_HOME"));
        #[cfg(not(windows))]
        let xdg_data = abs_env("XDG_DATA_HOME");

        let env_data_dir = env("PA_DATA_DIR").map(PathBuf::from);
        if options.data_dir.is_none()
            && env_data_dir
                .as_ref()
                .is_some_and(|path| !path.is_absolute())
        {
            return Err(Error::message("PA_DATA_DIR must be an absolute path"));
        }

        let config_data_dir = if options.data_dir.is_none() && env_data_dir.is_none() {
            match options.config_path.as_deref() {
                Some(config_path) => read_config_data_dir(config_path)?,
                None => None,
            }
        } else {
            None
        };

        let explicit = options
            .data_dir
            .as_deref()
            .or(env_data_dir.as_deref())
            .or(config_data_dir.as_deref());
        let legacy = home.as_ref().map(|home| home.join(".progressive-agent"));
        let data_dir = resolve_data_dir(
            explicit,
            home.as_deref(),
            xdg_state.as_deref(),
            legacy.as_deref(),
        )?;
        let data_home = resolve_data_home(home.as_deref(), xdg_data.as_deref())?;
        Ok(Self {
            log_file: data_dir.join("desktop.log"),
            data_dir,
            data_home,
        })
    }

    pub fn from_launch_options(options: &LaunchOptions) -> Result<Self> {
        Self::resolve(options, |name| std::env::var_os(name))
    }

    pub fn from_environment(env: impl Fn(&str) -> Option<OsString>) -> Result<Self> {
        Self::resolve(&LaunchOptions::default(), env)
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

/// Extract an optional `data_dir` (or `[workspaces].data_dir`) from a Core TOML
/// configuration file, anchoring relative paths to the configuration file's
/// parent directory just like Core's `Config::load`.
fn parse_config_data_dirs(config_path: &Path) -> Result<ConfigDataDirs> {
    let text = fs::read_to_string(config_path).map_err(|error| {
        Error::message(format!(
            "cannot read --config file {}: {error}",
            config_path.display()
        ))
    })?;
    toml::from_str(&text).map_err(|error| {
        Error::message(format!(
            "cannot parse --config TOML {}: {error}",
            config_path.display()
        ))
    })
}

/// Validate that a `--config` file is readable and parses as TOML.
pub fn validate_config_toml(config_path: &Path) -> Result<()> {
    let _ = parse_config_data_dirs(config_path)?;
    Ok(())
}

pub fn read_config_data_dir(config_path: &Path) -> Result<Option<PathBuf>> {
    let parsed = parse_config_data_dirs(config_path)?;
    let ws_raw = parsed
        .workspaces
        .and_then(|workspaces| workspaces.data_dir)
        .filter(|path| !path.as_os_str().is_empty());
    let (raw, from_workspaces) = match ws_raw {
        Some(path) => (path, true),
        None => match parsed.data_dir.filter(|path| !path.as_os_str().is_empty()) {
            Some(path) => (path, false),
            None => return Ok(None),
        },
    };
    if from_workspaces && !raw.is_absolute() {
        return Err(Error::message(format!(
            "[workspaces].data_dir in --config {} must be an absolute path",
            config_path.display()
        )));
    }
    let base = config_path.parent().filter(|p| !p.as_os_str().is_empty());
    let resolved = if raw.is_absolute() {
        normalize_against(&raw, Path::new("/"))
    } else if let Some(base) = base.filter(|p| p.is_absolute()) {
        normalize_against(&raw, base)
    } else {
        return Err(Error::message(format!(
            "cannot anchor relative data_dir in --config {}",
            config_path.display()
        )));
    };
    Ok(Some(resolved))
}

/// Resolve the state directory without creating it.
///
/// Precedence mirrors Core: an explicit absolute override (`--data-dir`,
/// `PA_DATA_DIR`, or `data_dir` in `--config`), then an existing legacy
/// `.progressive-agent`, then the account's XDG state home.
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
        #[cfg(windows)]
        return Ok(home.join("AppData").join("Local").join("progressive-agent"));
        #[cfg(not(windows))]
        return Ok(home.join(".local/state/progressive-agent"));
    }
    Err(Error::message(
        "cannot resolve the Core data directory: set --data-dir, PA_DATA_DIR, XDG_STATE_HOME, LOCALAPPDATA or HOME/USERPROFILE",
    ))
}

pub fn resolve_data_home(home: Option<&Path>, xdg_data: Option<&Path>) -> Result<PathBuf> {
    if let Some(data) = xdg_data.filter(|path| path.is_absolute()) {
        return Ok(data.to_path_buf());
    }
    if let Some(home) = home.filter(|path| path.is_absolute()) {
        #[cfg(windows)]
        return Ok(home.join("AppData").join("Local"));
        #[cfg(not(windows))]
        return Ok(home.join(".local/share"));
    }
    Err(Error::message(
        "cannot resolve a data home: set XDG_DATA_HOME, LOCALAPPDATA or HOME/USERPROFILE",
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

#[cfg(windows)]
pub fn ensure_private_dir(path: &Path) -> Result<()> {
    use std::os::windows::fs::MetadataExt;
    use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;

    if let Ok(existing) = fs::symlink_metadata(path)
        && ((existing.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 || !existing.is_dir())
    {
        return Err(Error::message(format!(
            "{} exists but is not a real directory",
            path.display()
        )));
    }
    fs::create_dir_all(path)?;
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_dir() || (metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
        return Err(Error::message(format!(
            "{} exists but is not a real directory",
            path.display()
        )));
    }
    Ok(())
}

#[cfg(not(any(unix, windows)))]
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
        #[cfg(windows)]
        assert_eq!(
            resolved,
            home.path()
                .join("AppData")
                .join("Local")
                .join("progressive-agent")
        );
        #[cfg(not(windows))]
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

    #[test]
    fn cli_data_dir_overrides_pa_data_dir_and_config_data_dir() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().join("config/local.toml");
        fs::create_dir_all(cfg.parent().unwrap()).unwrap();
        fs::write(&cfg, "data_dir = \"../toml-data\"\n").unwrap();

        let cli_dir = dir.path().join("cli-data");
        let env_dir = dir.path().join("env-data");
        let options = LaunchOptions {
            config_path: Some(cfg.clone()),
            data_dir: Some(cli_dir.clone()),
        };
        let paths = DesktopPaths::resolve(&options, |name| match name {
            "HOME" => Some(dir.path().as_os_str().to_owned()),
            "PA_DATA_DIR" => Some(env_dir.as_os_str().to_owned()),
            _ => None,
        })
        .unwrap();
        assert_eq!(paths.data_dir, cli_dir);

        // Without CLI --data-dir, PA_DATA_DIR wins over TOML data_dir.
        let options_no_cli_dir = LaunchOptions {
            config_path: Some(cfg.clone()),
            data_dir: None,
        };
        let paths_env = DesktopPaths::resolve(&options_no_cli_dir, |name| match name {
            "HOME" => Some(dir.path().as_os_str().to_owned()),
            "PA_DATA_DIR" => Some(env_dir.as_os_str().to_owned()),
            _ => None,
        })
        .unwrap();
        assert_eq!(paths_env.data_dir, env_dir);

        // Without CLI --data-dir or PA_DATA_DIR, TOML data_dir is anchored to the config dir.
        let paths_toml = DesktopPaths::resolve(&options_no_cli_dir, |name| match name {
            "HOME" => Some(dir.path().as_os_str().to_owned()),
            _ => None,
        })
        .unwrap();
        assert_eq!(paths_toml.data_dir, dir.path().join("toml-data"));
    }

    #[test]
    fn config_workspaces_data_dir_takes_precedence_over_top_level_data_dir() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().join("local.toml");
        let ws_dir = dir.path().join("ws-state");
        fs::write(
            &cfg,
            format!(
                "data_dir = \"../.progressive-agent\"\n[workspaces]\ndata_dir = '{}'\nallowed_roots = ['{}']\n",
                ws_dir.display(),
                dir.path().display()
            ),
        )
        .unwrap();
        let options = LaunchOptions {
            config_path: Some(cfg),
            data_dir: None,
        };
        let paths = DesktopPaths::resolve(&options, |name| match name {
            "HOME" => Some(dir.path().as_os_str().to_owned()),
            _ => None,
        })
        .unwrap();
        assert_eq!(paths.data_dir, ws_dir);

        // Relative [workspaces].data_dir must be rejected up front to match Core validation.
        let rel_cfg = dir.path().join("rel-ws.toml");
        fs::write(
            &rel_cfg,
            format!(
                "[workspaces]\ndata_dir = \"./ws-state\"\nallowed_roots = ['{}']\n",
                dir.path().display()
            ),
        )
        .unwrap();
        let err = DesktopPaths::resolve(
            &LaunchOptions {
                config_path: Some(rel_cfg),
                data_dir: None,
            },
            |name| (name == "HOME").then(|| dir.path().as_os_str().to_owned()),
        )
        .unwrap_err();
        assert!(err.to_string().contains("[workspaces].data_dir"));
    }

    #[test]
    fn config_without_data_dir_falls_back_to_default_desktop_paths() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().join("provider-only.toml");
        fs::write(&cfg, "log_level = \"debug\"\n").unwrap();
        let options = LaunchOptions {
            config_path: Some(cfg),
            data_dir: None,
        };
        let paths = DesktopPaths::resolve(&options, |name| match name {
            "HOME" => Some(dir.path().as_os_str().to_owned()),
            _ => None,
        })
        .unwrap();
        #[cfg(windows)]
        assert_eq!(
            paths.data_dir,
            dir.path()
                .join("AppData")
                .join("Local")
                .join("progressive-agent")
        );
        #[cfg(not(windows))]
        assert_eq!(
            paths.data_dir,
            dir.path().join(".local/state/progressive-agent")
        );
    }
}
