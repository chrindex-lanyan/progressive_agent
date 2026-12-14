//! System launcher helpers for external HTTP(S) links and the log directory.
//!
//! `xdg-open` inherits null stdio so a launched browser never holds an open
//! pipe against the shell. Both spawn errors and non-zero exit codes are
//! surfaced to the caller so the UI can show a copyable URL or path.

use std::ffi::OsStr;
use std::process::{Command, Stdio};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpenTargetKind {
    ExternalUrl,
    LogDirectory,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OpenFailure {
    SpawnFailed(String),
    NonZeroExit(Option<i32>),
}

/// Run an external opener synchronously and return an explicit error when the
/// command cannot start or exits non-zero.
pub fn run_open_command(program: &OsStr, target: &OsStr) -> std::result::Result<(), OpenFailure> {
    let mut child = Command::new(program)
        .arg(target)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| OpenFailure::SpawnFailed(error.to_string()))?;
    let status = child
        .wait()
        .map_err(|error| OpenFailure::SpawnFailed(error.to_string()))?;
    if status.success() {
        Ok(())
    } else {
        Err(OpenFailure::NonZeroExit(status.code()))
    }
}

pub fn open_with_xdg_open(target: &OsStr) -> std::result::Result<(), OpenFailure> {
    run_open_command(OsStr::new("xdg-open"), target)
}

pub fn format_open_failure(kind: OpenTargetKind, target: &str, failure: &OpenFailure) -> String {
    let reason = match failure {
        OpenFailure::SpawnFailed(detail) => format!("无法启动系统打开命令（xdg-open）：{detail}"),
        OpenFailure::NonZeroExit(Some(code)) => {
            format!("系统打开命令（xdg-open）返回退出码 {code}")
        }
        OpenFailure::NonZeroExit(None) => "系统打开命令（xdg-open）异常终止".to_owned(),
    };
    match kind {
        OpenTargetKind::ExternalUrl => {
            format!(
                "无法在系统浏览器中打开外部链接。{reason}。\n\n请手动复制以下链接访问：\n{target}"
            )
        }
        OpenTargetKind::LogDirectory => {
            format!("无法在文件管理器中打开日志目录。{reason}。\n\n请手动访问以下路径：\n{target}")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_open_command_reports_success_and_failures() {
        assert_eq!(
            run_open_command(OsStr::new("/bin/true"), OsStr::new("https://example.com")),
            Ok(())
        );
        assert_eq!(
            run_open_command(OsStr::new("/bin/false"), OsStr::new("https://example.com")),
            Err(OpenFailure::NonZeroExit(Some(1)))
        );
        assert!(matches!(
            run_open_command(
                OsStr::new("/nonexistent/pa-missing-opener"),
                OsStr::new("https://example.com")
            ),
            Err(OpenFailure::SpawnFailed(_))
        ));
    }

    #[test]
    fn format_open_failure_preserves_copyable_target() {
        let url = "https://example.com/docs?a=1&b=2";
        let rendered = format_open_failure(
            OpenTargetKind::ExternalUrl,
            url,
            &OpenFailure::NonZeroExit(Some(3)),
        );
        assert!(rendered.contains(url));
        assert!(rendered.contains("退出码 3"));

        let path = "/home/user/.local/state/progressive-agent";
        let dir_rendered = format_open_failure(
            OpenTargetKind::LogDirectory,
            path,
            &OpenFailure::SpawnFailed("not found".into()),
        );
        assert!(dir_rendered.contains(path));
        assert!(dir_rendered.contains("not found"));
    }
}
