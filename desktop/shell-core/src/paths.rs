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
    pub runtime_dir: PathBuf,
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
        let fallback_state = abs_env("LOCALAPPDATA");
        #[cfg(not(windows))]
        let fallback_state = abs_env("XDG_STATE_HOME");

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
        let data_dir = resolve_data_dir(explicit, home.as_deref(), fallback_state.as_deref())?;
        Ok(Self {
            runtime_dir: data_dir.join("desktop-runtime"),
            log_file: data_dir.join("desktop.log"),
            data_dir,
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

/// Resolve the local Progressive Agent user directory without creating it.
///
/// Precedence mirrors Core:
/// 1. Explicit absolute override (`--data-dir`, `PA_DATA_DIR`, or `data_dir` in `--config`)
/// 2. Account home directory (`~/.progressive-agent` on Unix, `%USERPROFILE%\.progressive-agent` on Windows)
/// 3. Fallback state home (`$XDG_STATE_HOME/progressive-agent` or `%LOCALAPPDATA%\progressive-agent`)
///    when `HOME`/`USERPROFILE` is absent.
pub fn resolve_data_dir(
    explicit: Option<&Path>,
    home: Option<&Path>,
    fallback_state: Option<&Path>,
) -> Result<PathBuf> {
    if let Some(explicit) = explicit {
        if !explicit.is_absolute() {
            return Err(Error::message("PA_DATA_DIR must be an absolute path"));
        }
        return Ok(explicit.to_path_buf());
    }
    if let Some(home) = home.filter(|path| path.is_absolute()) {
        return Ok(home.join(".progressive-agent"));
    }
    if let Some(state) = fallback_state.filter(|path| path.is_absolute()) {
        return Ok(state.join("progressive-agent"));
    }
    Err(Error::message(
        "cannot resolve the Core data directory: set --data-dir, PA_DATA_DIR, HOME/USERPROFILE, XDG_STATE_HOME or LOCALAPPDATA",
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
fn apply_windows_private_dir_dacl(path: &Path) -> std::io::Result<()> {
    use std::ffi::{OsStr, c_void};
    use std::os::windows::{ffi::OsStrExt, fs::OpenOptionsExt, io::AsRawHandle};
    use std::ptr;
    use windows_sys::Win32::{
        Foundation::{CloseHandle, ERROR_SUCCESS, HANDLE, LocalFree},
        Security::{
            ACL,
            Authorization::{
                ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
                SDDL_REVISION_1, SE_FILE_OBJECT, SetSecurityInfo,
            },
            DACL_SECURITY_INFORMATION, GetSecurityDescriptorDacl, GetTokenInformation,
            PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, TOKEN_QUERY, TOKEN_USER,
            TokenUser,
        },
        Storage::FileSystem::{
            FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_DELETE,
            FILE_SHARE_READ, FILE_SHARE_WRITE, READ_CONTROL, WRITE_DAC,
        },
        System::Threading::{GetCurrentProcess, OpenProcessToken},
    };

    struct OwnedHandle(HANDLE);
    impl Drop for OwnedHandle {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: Handle came from `OpenProcessToken` and is closed once.
                unsafe {
                    let _ = CloseHandle(self.0);
                }
            }
        }
    }
    struct LocalMem(*mut c_void);
    impl Drop for LocalMem {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: Pointer came from a Win32 LocalAlloc-backed API.
                unsafe {
                    let _ = LocalFree(self.0);
                }
            }
        }
    }

    let mut raw_token: HANDLE = ptr::null_mut();
    // SAFETY: `GetCurrentProcess` returns a pseudo-handle; `raw_token` receives the token.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut raw_token) } == 0
        || raw_token.is_null()
    {
        return Err(std::io::Error::last_os_error());
    }
    let token = OwnedHandle(raw_token);
    let mut needed = 0u32;
    // SAFETY: Probing buffer length for `TokenUser`.
    let _ = unsafe { GetTokenInformation(token.0, TokenUser, ptr::null_mut(), 0, &mut needed) };
    if needed == 0 {
        return Err(std::io::Error::last_os_error());
    }
    let mut buf = vec![0u8; needed as usize];
    // SAFETY: `buf` has at least `needed` bytes for `TOKEN_USER`.
    if unsafe {
        GetTokenInformation(
            token.0,
            TokenUser,
            buf.as_mut_ptr().cast(),
            needed,
            &mut needed,
        )
    } == 0
    {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `buf` holds a valid `TOKEN_USER` structure.
    let user_sid = unsafe { (*(buf.as_ptr() as *const TOKEN_USER)).User.Sid };
    if user_sid.is_null() {
        return Err(std::io::Error::other(
            "current token returned null user SID",
        ));
    }

    let mut wide_sid: *mut u16 = ptr::null_mut();
    // SAFETY: `user_sid` is live inside `buf`; `wide_sid` receives a LocalAlloc'd UTF-16 string.
    if unsafe { ConvertSidToStringSidW(user_sid, &mut wide_sid) } == 0 || wide_sid.is_null() {
        return Err(std::io::Error::last_os_error());
    }
    let _sid_guard = LocalMem(wide_sid.cast());
    let mut len = 0usize;
    // SAFETY: `wide_sid` is NUL-terminated by `ConvertSidToStringSidW`.
    while unsafe { *wide_sid.add(len) } != 0 {
        len += 1;
    }
    // SAFETY: `wide_sid` contains `len` valid UTF-16 code units.
    let user_sid_str = String::from_utf16(unsafe { std::slice::from_raw_parts(wide_sid, len) })
        .map_err(|_| std::io::Error::other("invalid UTF-16 SID string"))?;

    let sddl = format!("D:P(A;OICI;FA;;;{user_sid_str})(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)");
    let wide_sddl: Vec<u16> = OsStr::new(&sddl)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let mut sd: PSECURITY_DESCRIPTOR = ptr::null_mut();
    // SAFETY: `wide_sddl` is NUL-terminated; `sd` receives a LocalAlloc'd security descriptor.
    if unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            wide_sddl.as_ptr(),
            SDDL_REVISION_1,
            &mut sd,
            ptr::null_mut(),
        )
    } == 0
        || sd.is_null()
    {
        return Err(std::io::Error::last_os_error());
    }
    let _sd_guard = LocalMem(sd.cast());
    let mut dacl_present = 0i32;
    let mut dacl: *mut ACL = ptr::null_mut();
    let mut dacl_defaulted = 0i32;
    // SAFETY: `sd` is a valid security descriptor owned by `_sd_guard`.
    if unsafe { GetSecurityDescriptorDacl(sd, &mut dacl_present, &mut dacl, &mut dacl_defaulted) }
        == 0
        || dacl_present == 0
        || dacl.is_null()
    {
        return Err(std::io::Error::other(
            "SDDL security descriptor lacked DACL",
        ));
    }

    let dir_handle = fs::OpenOptions::new()
        .access_mode(WRITE_DAC | READ_CONTROL)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    // SAFETY: `dir_handle` is a valid directory handle with `WRITE_DAC`; `dacl` lives in `_sd_guard`.
    let status = unsafe {
        SetSecurityInfo(
            dir_handle.as_raw_handle(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            ptr::null_mut(),
            ptr::null_mut(),
            dacl,
            ptr::null_mut(),
        )
    };
    if status != ERROR_SUCCESS {
        return Err(std::io::Error::from_raw_os_error(status as i32));
    }
    Ok(())
}

#[cfg(windows)]
pub fn ensure_private_dir(path: &Path) -> Result<()> {
    use std::os::windows::fs::MetadataExt;
    use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;

    let existed = match fs::symlink_metadata(path) {
        Ok(existing) => {
            if (existing.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
                || !existing.is_dir()
            {
                return Err(Error::message(format!(
                    "{} exists but is not a real directory",
                    path.display()
                )));
            }
            true
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => false,
        Err(err) => return Err(err.into()),
    };
    fs::create_dir_all(path)?;
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_dir() || (metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
        return Err(Error::message(format!(
            "{} exists but is not a real directory",
            path.display()
        )));
    }
    if !existed {
        apply_windows_private_dir_dacl(path)?;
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
        )
        .unwrap();
        assert_eq!(resolved, dir.path().join("state"));
    }

    #[test]
    fn relative_explicit_data_dir_is_rejected() {
        assert!(resolve_data_dir(Some(Path::new("relative")), None, None).is_err());
    }

    #[test]
    fn home_dot_directory_is_preferred_over_state_fallback() {
        let home = tempfile::tempdir().unwrap();
        let state = home.path().join("state");
        let resolved = resolve_data_dir(None, Some(home.path()), Some(&state)).unwrap();
        assert_eq!(resolved, home.path().join(".progressive-agent"));
    }

    #[test]
    fn state_fallback_is_used_when_home_is_absent() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        let resolved = resolve_data_dir(None, None, Some(&state)).unwrap();
        assert_eq!(resolved, state.join("progressive-agent"));
    }

    #[test]
    fn environment_resolution_keeps_log_and_runtime_inside_user_directory() {
        let home = tempfile::tempdir().unwrap();
        let home_value = home.path().as_os_str().to_owned();
        let paths = DesktopPaths::from_environment(|name| match name {
            "HOME" => Some(home_value.clone()),
            "XDG_STATE_HOME" => Some(home.path().join("state").into_os_string()),
            "XDG_DATA_HOME" => Some(home.path().join("data").into_os_string()),
            _ => None,
        })
        .unwrap();
        assert_eq!(paths.data_dir, home.path().join(".progressive-agent"));
        assert_eq!(paths.runtime_dir, paths.data_dir.join("desktop-runtime"));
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
        assert_eq!(paths.data_dir, dir.path().join(".progressive-agent"));
    }

    #[cfg(windows)]
    #[test]
    fn windows_ensure_private_dir_applies_protected_dacl_to_new_directory() {
        let dir = tempfile::tempdir().unwrap();
        let fresh = dir.path().join("custom-data-dir");
        ensure_private_dir(&fresh).unwrap();
        assert!(fresh.is_dir());
        // Verify BUILTIN\Users (S-1-5-32-545) has no ACE in the protected DACL.
        let out = std::process::Command::new("icacls")
            .arg(&fresh)
            .output()
            .unwrap();
        assert!(out.status.success());
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(
            !text.contains("BUILTIN\\Users") && !text.contains("Everyone"),
            "fresh private dir should block broad principals, got:\n{text}"
        );
    }
}
