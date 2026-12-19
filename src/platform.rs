//! Minimal cross-platform OS primitives shared by Core, storage, plugins, and tools.
//!
//! Keeps Windows-specific Win32 calls (Job Objects, `MoveFileExW` atomic replace,
//! reparse-point checks, `CREATE_NO_WINDOW`, and verbatim-prefix stripping) in one
//! small, auditable module instead of scattering `#[cfg(windows)]` FFI blocks.

use std::fs::{self, Metadata};
use std::io;
use std::path::{Path, PathBuf};

/// Atomically replace `dst` with `src` on the same volume.
///
/// On Unix this delegates to `fs::rename` (POSIX atomic replace). On Windows
/// `fs::rename` fails with `AlreadyExists` when `dst` already exists, so we use
/// `MoveFileExW` with `MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH`.
pub(crate) fn replace_file(src: &Path, dst: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        fs::rename(src, dst)
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::{
            MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
        };
        let mut src_w: Vec<u16> = src.as_os_str().encode_wide().collect();
        src_w.push(0);
        let mut dst_w: Vec<u16> = dst.as_os_str().encode_wide().collect();
        dst_w.push(0);
        // SAFETY: `src_w` and `dst_w` are valid null-terminated UTF-16 buffers
        // that remain alive for the entire duration of the Win32 call.
        let ok = unsafe {
            MoveFileExW(
                src_w.as_ptr(),
                dst_w.as_ptr(),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            )
        };
        if ok != 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        fs::rename(src, dst)
    }
}

/// Returns `true` if `metadata` (from `fs::symlink_metadata`) represents a symlink
/// or, on Windows, any NTFS reparse point (including directory junctions).
pub fn is_reparse_point(metadata: &Metadata) -> bool {
    if metadata.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        (metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// Strip Windows extended-length verbatim prefixes (`\\?\C:\...` -> `C:\...`,
/// `\\?\UNC\server\share` -> `\\server\share`) so canonical paths remain usable
/// by external tools and consistent in UI/API payloads.
pub(crate) fn normalize_canonical_path(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        if let Some(raw) = path.to_str() {
            if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
                return PathBuf::from(format!(r"\\{unc}"));
            }
            if let Some(local) = raw.strip_prefix(r"\\?\") {
                return PathBuf::from(local);
            }
        }
        path
    }
    #[cfg(not(windows))]
    {
        path
    }
}

/// Canonicalize `path` and normalize away Windows `\\?\` verbatim prefixes.
pub fn canonicalize_normalized(path: &Path) -> io::Result<PathBuf> {
    fs::canonicalize(path).map(normalize_canonical_path)
}

/// Returns `true` if `candidate` is equal to or inside `root`.
///
/// Uses case-insensitive ASCII/Unicode path comparison on Windows where NTFS/FAT
/// drive letters and path components are case-insensitive.
pub fn path_within_root(candidate: &Path, root: &Path) -> bool {
    #[cfg(windows)]
    {
        let c = normalize_canonical_path(candidate.to_path_buf());
        let r = normalize_canonical_path(root.to_path_buf());
        let c_comps: Vec<String> = c
            .components()
            .map(|part| part.as_os_str().to_string_lossy().to_lowercase())
            .collect();
        let r_comps: Vec<String> = r
            .components()
            .map(|part| part.as_os_str().to_string_lossy().to_lowercase())
            .collect();
        c_comps.len() >= r_comps.len() && c_comps[..r_comps.len()] == r_comps[..]
    }
    #[cfg(not(windows))]
    {
        candidate.starts_with(root)
    }
}

/// Returns `true` if `left` and `right` denote the same normalized path.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn paths_equal(left: &Path, right: &Path) -> bool {
    #[cfg(windows)]
    {
        let l = normalize_canonical_path(left.to_path_buf());
        let r = normalize_canonical_path(right.to_path_buf());
        let l_comps: Vec<String> = l
            .components()
            .map(|part| part.as_os_str().to_string_lossy().to_lowercase())
            .collect();
        let r_comps: Vec<String> = r
            .components()
            .map(|part| part.as_os_str().to_string_lossy().to_lowercase())
            .collect();
        l_comps == r_comps
    }
    #[cfg(not(windows))]
    {
        left == right
    }
}

/// Compute a deterministic 128-bit identity pair `(device, inode)` from a
/// normalized canonical path on Windows (where POSIX `(dev, ino)` metadata is
/// unavailable in `std::fs::Metadata`).
#[cfg(windows)]
pub(crate) fn path_identity_hash(canonical_path: &Path) -> (u64, u64) {
    use sha2::{Digest, Sha256};
    let normalized = normalize_canonical_path(canonical_path.to_path_buf())
        .to_string_lossy()
        .to_lowercase();
    let digest = Sha256::digest(normalized.as_bytes());
    let mut hi = [0u8; 8];
    let mut lo = [0u8; 8];
    hi.copy_from_slice(&digest[..8]);
    lo.copy_from_slice(&digest[8..16]);
    (u64::from_be_bytes(hi), u64::from_be_bytes(lo))
}

/// Resolve the current user's home directory across platforms.
pub fn user_home_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        std::env::var_os("USERPROFILE")
            .filter(|v| !v.is_empty())
            .or_else(|| std::env::var_os("HOME").filter(|v| !v.is_empty()))
            .map(PathBuf::from)
    }
    #[cfg(not(windows))]
    {
        std::env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    }
}

/// Resolve the per-user state root for default multi-workspace data storage.
pub fn default_state_root() -> Option<PathBuf> {
    let absolute_env = |name: &str| {
        std::env::var_os(name)
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
    };
    #[cfg(windows)]
    {
        absolute_env("LOCALAPPDATA").or_else(|| {
            user_home_dir()
                .filter(|p| p.is_absolute())
                .map(|home| home.join("AppData").join("Local"))
        })
    }
    #[cfg(not(windows))]
    {
        absolute_env("XDG_STATE_HOME")
            .or_else(|| absolute_env("HOME").map(|home| home.join(".local/state")))
    }
}

/// Hide console windows when spawning background tools/plugins/helpers on Windows.
#[cfg(all(test, windows))]
pub(crate) fn configure_no_window_std(cmd: &mut std::process::Command) {
    use std::os::windows::process::CommandExt;
    use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;
    cmd.creation_flags(CREATE_NO_WINDOW);
}

/// Hide console windows when spawning background tokio child processes on Windows.
pub(crate) fn configure_no_window_tokio(cmd: &mut tokio::process::Command) {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(windows))]
    {
        let _ = cmd;
    }
}

/// Preserve essential Windows OS runtime variables (`SystemRoot`, `WINDIR`,
/// `SystemDrive`, `COMSPEC`, `TEMP`, `TMP`, `PATHEXT`) after `env_clear()` so
/// Winsock, TLS/crypto, DLL loading, and Python/Node subprocesses stay functional.
#[cfg(windows)]
pub(crate) const WINDOWS_BASELINE_ENV_KEYS: [&str; 7] = [
    "SystemRoot",
    "WINDIR",
    "SystemDrive",
    "COMSPEC",
    "TEMP",
    "TMP",
    "PATHEXT",
];

pub(crate) fn inherit_windows_baseline_env_tokio(cmd: &mut tokio::process::Command) {
    #[cfg(windows)]
    {
        for key in WINDOWS_BASELINE_ENV_KEYS {
            if let Some(val) = std::env::var_os(key) {
                cmd.env(key, val);
            }
        }
    }
    #[cfg(not(windows))]
    {
        let _ = cmd;
    }
}

/// RAII wrapper around a Win32 Job Object configured with
/// `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`.
///
/// Assigning a spawned child process ensures that explicit termination or handle
/// drop reaps the entire process tree (children and grandchildren), matching
/// POSIX process-group (`killpg`) semantics.
#[cfg(windows)]
pub(crate) struct WindowsJob {
    handle: windows_sys::Win32::Foundation::HANDLE,
}

// SAFETY: A Win32 Job Object HANDLE is a process-wide kernel object handle that
// may safely be transferred or dropped from any thread; Win32 Job Object APIs
// serialize access internally.
#[cfg(windows)]
unsafe impl Send for WindowsJob {}
#[cfg(windows)]
unsafe impl Sync for WindowsJob {}

#[cfg(windows)]
impl WindowsJob {
    pub(crate) fn new() -> io::Result<Self> {
        use std::ptr;
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::JobObjects::{
            CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
            SetInformationJobObject,
        };
        // SAFETY: Null security attributes and null name create a private
        // anonymous job object owned by this process.
        let handle = unsafe { CreateJobObjectW(ptr::null(), ptr::null()) };
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        // SAFETY: `handle` is a valid job object handle and `info` has exact
        // size matching `JobObjectExtendedLimitInformation`.
        let ok = unsafe {
            SetInformationJobObject(
                handle,
                JobObjectExtendedLimitInformation,
                (&raw const info).cast(),
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        };
        if ok == 0 {
            let err = io::Error::last_os_error();
            // SAFETY: `handle` was successfully created above and is not used again.
            unsafe {
                CloseHandle(handle);
            }
            return Err(err);
        }
        Ok(Self { handle })
    }

    pub(crate) fn assign_raw_handle(&self, process: *mut std::ffi::c_void) -> io::Result<()> {
        use windows_sys::Win32::System::JobObjects::AssignProcessToJobObject;
        if process.is_null() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "null process handle",
            ));
        }
        // SAFETY: `self.handle` is a valid job object handle and `process` is a
        // live process handle owned by the caller's `Child`.
        let ok = unsafe { AssignProcessToJobObject(self.handle, process) };
        if ok != 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }

    pub(crate) fn assign_pid(&self, pid: u32) -> io::Result<()> {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::Threading::{
            OpenProcess, PROCESS_SET_QUOTA, PROCESS_TERMINATE,
        };
        // SAFETY: `OpenProcess` with `PROCESS_SET_QUOTA | PROCESS_TERMINATE`
        // requests the exact rights required by `AssignProcessToJobObject`.
        let proc_handle = unsafe { OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, 0, pid) };
        if proc_handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        let res = self.assign_raw_handle(proc_handle);
        // SAFETY: `proc_handle` was opened above and is not stored.
        unsafe {
            CloseHandle(proc_handle);
        }
        res
    }

    pub(crate) fn terminate(&self, exit_code: u32) {
        use windows_sys::Win32::System::JobObjects::TerminateJobObject;
        // SAFETY: `self.handle` is a live Job Object handle owned by `self`.
        unsafe {
            let _ = TerminateJobObject(self.handle, exit_code);
        }
    }
}

#[cfg(windows)]
impl Drop for WindowsJob {
    fn drop(&mut self) {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::JobObjects::TerminateJobObject;
        // SAFETY: `self.handle` is uniquely owned by `self` and closed once on Drop.
        // Terminate with non-zero exit code before closing so killed children do not
        // appear as exit code 0 (Windows' default for `KILL_ON_JOB_CLOSE`).
        unsafe {
            let _ = TerminateJobObject(self.handle, 1);
            let _ = CloseHandle(self.handle);
        }
    }
}

#[cfg(windows)]
pub(crate) fn open_external_path(path: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    let normalized = normalize_canonical_path(path.to_path_buf());
    let mut wide_path: Vec<u16> = normalized.as_os_str().encode_wide().collect();
    if wide_path.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "path contains interior NUL",
        ));
    }
    wide_path.push(0);
    let verb: Vec<u16> = ['o', 'p', 'e', 'n', '\0']
        .iter()
        .map(|&c| c as u16)
        .collect();
    // SAFETY: `verb` and `wide_path` are NUL-terminated UTF-16 strings that
    // outlive the `ShellExecuteW` call; null hwnd/params/dir use defaults.
    let result = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            verb.as_ptr(),
            wide_path.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            SW_SHOWNORMAL,
        )
    };
    if (result as isize) > 32 {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "ShellExecuteW failed with code {}",
            result as isize
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replace_file_overwrites_existing_target() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src.tmp");
        let dst = dir.path().join("target.json");
        fs::write(&dst, b"old").unwrap();
        fs::write(&src, b"new-content").unwrap();
        replace_file(&src, &dst).unwrap();
        assert!(!src.exists());
        assert_eq!(fs::read(&dst).unwrap(), b"new-content");
    }

    #[cfg(windows)]
    #[test]
    fn windows_job_kills_assigned_process_on_drop() {
        use std::process::{Command, Stdio};
        let started = std::time::Instant::now();
        let job = WindowsJob::new().unwrap();
        let mut cmd = Command::new("cmd.exe");
        cmd.args(["/C", "ping -n 30 127.0.0.1 >nul"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        configure_no_window_std(&mut cmd);
        let mut child = cmd.spawn().unwrap();
        job.assign_pid(child.id()).unwrap();
        drop(job);
        let status = child.wait().unwrap();
        assert!(!status.success());
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
    }
}
