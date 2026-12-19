//! Command-line option parsing for the desktop shell.
//!
//! Kept free of heavy argument-parser crates so `shell-core` stays small and
//! testable while supporting `-c/--config`, `-d/--data-dir`, `-h/--help`, and
//! `-V/--version`.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::path::{Component, Path, PathBuf};

use crate::paths::validate_config_toml;
use crate::{Error, Result, read_config_data_dir};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LaunchOptions {
    pub config_path: Option<PathBuf>,
    pub data_dir: Option<PathBuf>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CliAction {
    Run(LaunchOptions),
    Help,
    Version,
}

/// Format concise CLI usage text for `--help` and argument errors.
pub fn usage_text(program: &str) -> String {
    let program = if program.trim().is_empty() {
        "progressive-agent-desktop"
    } else {
        program
    };
    format!(
        concat!(
            "Usage: {program} [OPTIONS]\n",
            "\n",
            "Options:\n",
            "  -c, --config <PATH>      Load a Core TOML configuration file\n",
            "  -d, --data-dir <DIR>     Override the Core state/data directory (e.g. ./.progressive-agent)\n",
            "  -h, --help               Print this help message and exit\n",
            "  -V, --version            Print version information and exit\n",
            "\n",
            "Data directory precedence:\n",
            "  --data-dir > PA_DATA_DIR > data_dir in --config > ~/.progressive-agent > XDG state dir",
        ),
        program = program,
    )
}

/// Parse desktop CLI arguments, resolving relative paths against `cwd`.
pub fn parse_args<I, S>(args: I, cwd: &Path) -> Result<CliAction>
where
    I: IntoIterator<Item = S>,
    S: Into<OsString>,
{
    let mut iter = args.into_iter().map(Into::into);
    // Skip argv[0].
    let _ = iter.next();

    let mut options = LaunchOptions::default();
    let mut after_double_dash = false;

    while let Some(arg) = iter.next() {
        if after_double_dash {
            return Err(Error::message(format!(
                "unexpected positional argument: {}",
                arg.to_string_lossy()
            )));
        }

        if let Some(text) = arg.to_str() {
            match text {
                "-h" | "--help" => return Ok(CliAction::Help),
                "-V" | "--version" => return Ok(CliAction::Version),
                "--" => {
                    after_double_dash = true;
                    continue;
                }
                "-c" | "--config" => {
                    let value = iter.next().ok_or_else(|| {
                        Error::message(format!("option {text} requires a file path"))
                    })?;
                    options.config_path = Some(resolve_cli_path("--config", &value, cwd)?);
                    continue;
                }
                "-d" | "--data-dir" => {
                    let value = iter.next().ok_or_else(|| {
                        Error::message(format!("option {text} requires a directory path"))
                    })?;
                    options.data_dir = Some(resolve_cli_path("--data-dir", &value, cwd)?);
                    continue;
                }
                _ => {}
            }
        }

        if let Some(value) = strip_flag_prefix(&arg, "--config=") {
            options.config_path = Some(resolve_cli_path("--config", value, cwd)?);
            continue;
        }
        if let Some(value) = strip_flag_prefix(&arg, "--data-dir=") {
            options.data_dir = Some(resolve_cli_path("--data-dir", value, cwd)?);
            continue;
        }

        let display = arg.to_string_lossy();
        if display.starts_with('-') && display != "-" {
            return Err(Error::message(format!("unknown option: {display}")));
        }
        return Err(Error::message(format!(
            "unexpected positional argument: {display}"
        )));
    }

    Ok(CliAction::Run(options))
}

/// Validate parsed CLI paths before opening the GUI window.
pub fn validate_launch_options(options: &LaunchOptions) -> Result<()> {
    validate_launch_options_with_env(options, |name| std::env::var_os(name))
}

/// Testable form of [`validate_launch_options`] with an injected environment lookup.
pub fn validate_launch_options_with_env(
    options: &LaunchOptions,
    env: impl Fn(&str) -> Option<OsString>,
) -> Result<()> {
    if let Some(config_path) = &options.config_path {
        let metadata = fs::metadata(config_path).map_err(|error| {
            Error::message(format!(
                "--config file is not accessible ({}): {error}",
                config_path.display()
            ))
        })?;
        if !metadata.is_file() {
            return Err(Error::message(format!(
                "--config path must be a regular file: {}",
                config_path.display()
            )));
        }
        // Always validate readability and TOML syntax upfront so broken configs
        // fail fast, but only enforce config-derived data_dir rules when neither
        // --data-dir nor PA_DATA_DIR overrides them.
        validate_config_toml(config_path)?;
        if options.data_dir.is_none() && env("PA_DATA_DIR").is_none() {
            let _ = read_config_data_dir(config_path)?;
        }
    }

    if let Some(data_dir) = &options.data_dir {
        if !data_dir.is_absolute() || data_dir.parent().is_none() {
            return Err(Error::message(format!(
                "--data-dir must be a directory below the filesystem root: {}",
                data_dir.display()
            )));
        }
        if let Ok(metadata) = fs::metadata(data_dir)
            && !metadata.is_dir()
        {
            return Err(Error::message(format!(
                "--data-dir exists and is not a directory: {}",
                data_dir.display()
            )));
        }
    }

    Ok(())
}

/// Return a user-facing notice if a second launch requested `--config` or
/// `--data-dir` values that differ from the already running single instance.
pub fn single_instance_conflict_notice(
    running: &LaunchOptions,
    running_data_dir: Option<&Path>,
    second: &LaunchOptions,
) -> Option<String> {
    if second.config_path.is_none() && second.data_dir.is_none() {
        return None;
    }
    let config_differs = second.config_path.is_some() && second.config_path != running.config_path;
    let data_dir_differs = second.data_dir.is_some()
        && second.data_dir.as_deref() != running_data_dir
        && second.data_dir != running.data_dir;
    if !config_differs && !data_dir_differs {
        return None;
    }
    let current_data = running_data_dir
        .or(running.data_dir.as_deref())
        .map(|path| path.display().to_string())
        .unwrap_or_else(|| "默认目录".to_owned());
    let current_cfg = running
        .config_path
        .as_deref()
        .map(|path| format!("，配置：{}", path.display()))
        .unwrap_or_default();
    Some(format!(
        "桌面端已在运行（当前数据目录：{current_data}{current_cfg}）。单实例模式下新传入的 --config / --data-dir 参数未生效，请先从托盘退出当前桌面端后再使用新参数启动。"
    ))
}

/// Normalize a path against `base` (anchoring relative paths and cleaning `.` / `..`).
pub(crate) fn normalize_against(path: &Path, base: &Path) -> PathBuf {
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        base.join(path)
    };
    let mut normalized = PathBuf::new();
    for component in joined.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    normalized
}

fn resolve_cli_path(flag: &str, value: &OsStr, cwd: &Path) -> Result<PathBuf> {
    if value.is_empty() {
        return Err(Error::message(format!("{flag} path must not be empty")));
    }
    if value.as_encoded_bytes().contains(&0) {
        return Err(Error::message(format!("{flag} path must not contain NUL")));
    }
    let path = Path::new(value);
    if !path.is_absolute() && !cwd.is_absolute() {
        return Err(Error::message(format!(
            "cannot resolve relative {flag} path without an absolute working directory"
        )));
    }
    Ok(normalize_against(path, cwd))
}

fn strip_flag_prefix<'a>(arg: &'a OsStr, prefix: &str) -> Option<&'a OsStr> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        arg.as_bytes()
            .strip_prefix(prefix.as_bytes())
            .map(OsStr::from_bytes)
    }
    #[cfg(not(unix))]
    {
        arg.to_str()
            .and_then(|text| text.strip_prefix(prefix))
            .map(OsStr::new)
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    #[test]
    fn empty_args_returns_default_launch_options() {
        let action = parse_args(["progressive-agent-desktop"], Path::new("/work")).unwrap();
        assert_eq!(action, CliAction::Run(LaunchOptions::default()));
    }

    #[test]
    fn parses_config_and_data_dir_in_short_long_and_equals_forms() {
        #[cfg(unix)]
        let (cwd, cfg_out, data_out, eq_cfg, eq_data, eq_cwd, proj_cwd, proj_data) = (
            Path::new("/home/user/repo"),
            PathBuf::from("/home/user/repo/config/local.toml"),
            PathBuf::from("/home/user/.progressive-agent"),
            "--config=/etc/pa/config.toml",
            "--data-dir=/var/lib/pa",
            Path::new("/tmp"),
            Path::new("/home/user/proj"),
            PathBuf::from("/home/user/proj/.progressive-agent"),
        );
        #[cfg(windows)]
        let (cwd, cfg_out, data_out, eq_cfg, eq_data, eq_cwd, proj_cwd, proj_data) = (
            Path::new(r"C:\Users\user\repo"),
            PathBuf::from(r"C:\Users\user\repo\config\local.toml"),
            PathBuf::from(r"C:\Users\user\.progressive-agent"),
            r"--config=C:\etc\pa\config.toml",
            r"--data-dir=C:\var\lib\pa",
            Path::new(r"C:\tmp"),
            Path::new(r"C:\Users\user\proj"),
            PathBuf::from(r"C:\Users\user\proj\.progressive-agent"),
        );
        let action = parse_args(
            [
                "pa-desktop",
                "-c",
                "./config/local.toml",
                "--data-dir",
                "../.progressive-agent",
            ],
            cwd,
        )
        .unwrap();
        assert_eq!(
            action,
            CliAction::Run(LaunchOptions {
                config_path: Some(cfg_out),
                data_dir: Some(data_out),
            })
        );

        let eq = parse_args(["pa-desktop", eq_cfg, eq_data], eq_cwd).unwrap();
        #[cfg(unix)]
        assert_eq!(
            eq,
            CliAction::Run(LaunchOptions {
                config_path: Some(PathBuf::from("/etc/pa/config.toml")),
                data_dir: Some(PathBuf::from("/var/lib/pa")),
            })
        );
        #[cfg(windows)]
        assert_eq!(
            eq,
            CliAction::Run(LaunchOptions {
                config_path: Some(PathBuf::from(r"C:\etc\pa\config.toml")),
                data_dir: Some(PathBuf::from(r"C:\var\lib\pa")),
            })
        );

        let short_d = parse_args(["pa-desktop", "-d", ".progressive-agent"], proj_cwd).unwrap();
        assert_eq!(
            short_d,
            CliAction::Run(LaunchOptions {
                config_path: None,
                data_dir: Some(proj_data),
            })
        );
    }

    #[test]
    fn help_and_version_short_circuit() {
        assert_eq!(
            parse_args(["pa-desktop", "--help"], Path::new("/tmp")).unwrap(),
            CliAction::Help
        );
        assert_eq!(
            parse_args(["pa-desktop", "-h"], Path::new("/tmp")).unwrap(),
            CliAction::Help
        );
        assert_eq!(
            parse_args(["pa-desktop", "--version"], Path::new("/tmp")).unwrap(),
            CliAction::Version
        );
        assert_eq!(
            parse_args(["pa-desktop", "-V"], Path::new("/tmp")).unwrap(),
            CliAction::Version
        );
    }

    #[test]
    fn rejects_missing_values_empty_values_unknown_flags_and_positionals() {
        let cwd = Path::new("/tmp");
        assert!(parse_args(["pa", "--config"], cwd).is_err());
        assert!(parse_args(["pa", "--data-dir"], cwd).is_err());
        assert!(parse_args(["pa", "--config="], cwd).is_err());
        assert!(parse_args(["pa", "--data-dir="], cwd).is_err());
        assert!(parse_args(["pa", "--unknown"], cwd).is_err());
        assert!(parse_args(["pa", "extra"], cwd).is_err());
        assert!(parse_args(["pa", "--", "extra"], cwd).is_err());
    }

    #[test]
    fn validate_checks_config_file_and_data_dir_constraints() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().join("local.toml");
        fs::write(&cfg, "data_dir = \".progressive-agent\"\n").unwrap();
        let ok = LaunchOptions {
            config_path: Some(cfg.clone()),
            data_dir: Some(dir.path().join("state")),
        };
        validate_launch_options(&ok).unwrap();

        let missing = LaunchOptions {
            config_path: Some(dir.path().join("missing.toml")),
            data_dir: None,
        };
        assert!(validate_launch_options(&missing).is_err());

        let dir_as_cfg = LaunchOptions {
            config_path: Some(dir.path().to_path_buf()),
            data_dir: None,
        };
        assert!(validate_launch_options(&dir_as_cfg).is_err());

        let broken_toml = dir.path().join("broken.toml");
        fs::write(&broken_toml, "data_dir = [unclosed\n").unwrap();
        assert!(
            validate_launch_options(&LaunchOptions {
                config_path: Some(broken_toml),
                data_dir: None,
            })
            .is_err()
        );

        let root_data = LaunchOptions {
            config_path: None,
            data_dir: Some(PathBuf::from("/")),
        };
        assert!(validate_launch_options(&root_data).is_err());

        let file_as_data = LaunchOptions {
            config_path: None,
            data_dir: Some(cfg),
        };
        assert!(validate_launch_options(&file_as_data).is_err());

        // Relative [workspaces].data_dir in --config fails when un-overridden,
        // but succeeds when overridden by --data-dir or PA_DATA_DIR.
        let rel_ws_cfg = dir.path().join("rel-ws.toml");
        fs::write(
            &rel_ws_cfg,
            format!(
                "[workspaces]\ndata_dir = \"./ws-state\"\nallowed_roots = ['{}']\n",
                dir.path().display()
            ),
        )
        .unwrap();
        assert!(
            validate_launch_options_with_env(
                &LaunchOptions {
                    config_path: Some(rel_ws_cfg.clone()),
                    data_dir: None,
                },
                |_| None,
            )
            .is_err()
        );
        validate_launch_options_with_env(
            &LaunchOptions {
                config_path: Some(rel_ws_cfg.clone()),
                data_dir: Some(dir.path().join("cli-override")),
            },
            |_| None,
        )
        .unwrap();
        let env_override = dir.path().join("env-override");
        validate_launch_options_with_env(
            &LaunchOptions {
                config_path: Some(rel_ws_cfg),
                data_dir: None,
            },
            |name| (name == "PA_DATA_DIR").then(|| env_override.as_os_str().to_owned()),
        )
        .unwrap();

        // Broken TOML syntax still fails even when --data-dir is supplied.
        let broken_with_override = dir.path().join("broken2.toml");
        fs::write(&broken_with_override, "[workspaces\n").unwrap();
        assert!(
            validate_launch_options_with_env(
                &LaunchOptions {
                    config_path: Some(broken_with_override),
                    data_dir: Some(dir.path().join("override")),
                },
                |_| None,
            )
            .is_err()
        );
    }

    #[test]
    fn single_instance_conflict_notice_flags_only_differing_overrides() {
        let running = LaunchOptions {
            config_path: Some(PathBuf::from("/repo/config/local.toml")),
            data_dir: None,
        };
        let running_data = Path::new("/repo/.progressive-agent");

        // Plain activation without flags stays silent.
        assert!(
            single_instance_conflict_notice(
                &running,
                Some(running_data),
                &LaunchOptions::default()
            )
            .is_none()
        );
        // Same config or same effective data_dir stays silent.
        assert!(single_instance_conflict_notice(&running, Some(running_data), &running).is_none());
        assert!(
            single_instance_conflict_notice(
                &running,
                Some(running_data),
                &LaunchOptions {
                    config_path: None,
                    data_dir: Some(running_data.to_path_buf()),
                }
            )
            .is_none()
        );
        // Different config or data_dir produces an actionable notice.
        let notice = single_instance_conflict_notice(
            &running,
            Some(running_data),
            &LaunchOptions {
                config_path: None,
                data_dir: Some(PathBuf::from("/tmp/other-data")),
            },
        )
        .unwrap();
        assert!(notice.contains("/repo/.progressive-agent"));
        assert!(notice.contains("/repo/config/local.toml"));
    }
}
