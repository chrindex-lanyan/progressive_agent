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
    let mut command = Command::new(program);
    #[cfg(target_os = "linux")]
    crate::supervisor::use_host_tool_paths(&mut command, |name| std::env::var_os(name));
    let mut child = command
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

/// Open an external HTTP(S) URL or local directory with the OS default handler.
pub fn open_external_target(target: &OsStr) -> std::result::Result<(), OpenFailure> {
    #[cfg(windows)]
    {
        open_with_shell_execute(target)
    }
    #[cfg(not(windows))]
    {
        open_with_xdg_open(target)
    }
}

#[cfg(windows)]
fn strip_windows_verbatim_prefix(target: &OsStr) -> std::ffi::OsString {
    if let Some(raw) = target.to_str() {
        if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
            return std::ffi::OsString::from(format!(r"\\{unc}"));
        }
        if let Some(local) = raw.strip_prefix(r"\\?\") {
            let bytes = local.as_bytes();
            if bytes.len() >= 3
                && bytes[0].is_ascii_alphabetic()
                && bytes[1] == b':'
                && bytes[2] == b'\\'
            {
                return std::ffi::OsString::from(local);
            }
        }
    }
    target.to_os_string()
}

#[cfg(windows)]
fn open_with_shell_execute(target: &OsStr) -> std::result::Result<(), OpenFailure> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::{S_FALSE, S_OK};
    use windows_sys::Win32::System::Com::{
        COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx, CoUninitialize,
    };
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    struct ComGuard(bool);
    impl Drop for ComGuard {
        fn drop(&mut self) {
            if self.0 {
                // SAFETY: Paired with a successful `CoInitializeEx` on this thread.
                unsafe { CoUninitialize() };
            }
        }
    }

    let normalized = strip_windows_verbatim_prefix(target);
    let verb: Vec<u16> = "open\0".encode_utf16().collect();
    let mut wide_target: Vec<u16> = normalized.encode_wide().collect();
    if wide_target.contains(&0) {
        return Err(OpenFailure::SpawnFailed(
            "target path contains an interior NUL".to_owned(),
        ));
    }
    wide_target.push(0);

    // SAFETY: Initialize STA COM on the caller thread per Microsoft's ShellExecuteW
    // contract (browser URI handlers and Explorer shell extensions activate via COM).
    let hr = unsafe {
        CoInitializeEx(
            std::ptr::null(),
            (COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) as u32,
        )
    };
    let _com_guard = ComGuard(hr == S_OK || hr == S_FALSE);

    // SAFETY: `verb` and `wide_target` are NUL-terminated UTF-16 strings that stay
    // alive for the synchronous `ShellExecuteW` call; null HWND/params/dir are valid.
    let result = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            verb.as_ptr(),
            wide_target.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            SW_SHOWNORMAL,
        )
    };
    // Win32 ShellExecuteW returns an HINSTANCE > 32 on success.
    let code = result as isize;
    if code > 32 {
        Ok(())
    } else {
        Err(OpenFailure::NonZeroExit(Some(code as i32)))
    }
}

pub fn format_open_failure(kind: OpenTargetKind, target: &str, failure: &OpenFailure) -> String {
    #[cfg(windows)]
    let opener = "ShellExecute";
    #[cfg(not(windows))]
    let opener = "xdg-open";
    let reason = match failure {
        OpenFailure::SpawnFailed(detail) => format!("无法启动系统打开命令（{opener}）：{detail}"),
        OpenFailure::NonZeroExit(Some(code)) => {
            format!("系统打开命令（{opener}）返回退出码 {code}")
        }
        OpenFailure::NonZeroExit(None) => format!("系统打开命令（{opener}）异常终止"),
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
        #[cfg(unix)]
        {
            assert_eq!(
                run_open_command(OsStr::new("/bin/true"), OsStr::new("https://example.com")),
                Ok(())
            );
            assert_eq!(
                run_open_command(OsStr::new("/bin/false"), OsStr::new("https://example.com")),
                Err(OpenFailure::NonZeroExit(Some(1)))
            );
        }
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
