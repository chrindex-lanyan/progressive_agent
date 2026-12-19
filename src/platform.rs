//! Minimal cross-platform OS primitives shared by Core, storage, plugins, and tools.
//!
//! Keeps Windows-specific Win32 calls (Job Objects, reparse-point checks,
//! `CREATE_NO_WINDOW`, and verbatim-prefix stripping) in one small, auditable
//! module instead of scattering `#[cfg(windows)]` FFI blocks.

use std::borrow::Cow;
use std::fs::{self, Metadata};
use std::io;
use std::path::{Path, PathBuf};

/// Atomically replace `dst` with `src` on the same volume.
///
/// On Unix this delegates to `fs::rename` (POSIX atomic replace). On Windows
/// `fs::rename` replaces an existing `dst` too: the standard library converts
/// paths to verbatim form, rejects interior NULs, passes
/// `MOVEFILE_REPLACE_EXISTING`, and falls back to `FileRenameInfoEx` when a
/// read-only target makes `MoveFileExW` fail with `ACCESS_DENIED`.
pub(crate) fn replace_file(src: &Path, dst: &Path) -> io::Result<()> {
    fs::rename(src, dst)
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
/// by external tools and consistent in UI/API payloads. Other verbatim forms
/// such as `\\?\Volume{...}\...` and `\\?\GLOBALROOT\...` are kept intact
/// because stripping their prefix would turn them into relative paths.
pub(crate) fn normalize_canonical_path(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        if let Some(raw) = path.to_str() {
            if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
                return PathBuf::from(format!(r"\\{unc}"));
            }
            if let Some(local) = raw.strip_prefix(r"\\?\")
                && is_drive_rooted_path(local)
            {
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

/// Returns `true` for a drive-letter path such as `C:\...`.
#[cfg(windows)]
fn is_drive_rooted_path(path: &str) -> bool {
    let bytes = path.as_bytes();
    bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && bytes[2] == b'\\'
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

    pub(crate) fn attach_tokio_child(child: &tokio::process::Child, label: &str) -> Option<Self> {
        let handle = child.raw_handle()?;
        let job = match Self::new() {
            Ok(job) => job,
            Err(error) => {
                log::warn!("{label}: failed to create Windows job object: {error}");
                return None;
            }
        };
        if let Err(error) = job.assign_raw_handle(handle as _) {
            log::warn!("{label}: failed to assign process to Windows job object: {error}");
            return None;
        }
        Some(job)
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

/// Number of hard links to an already-opened file (`Win32 nNumberOfLinks`).
#[cfg(windows)]
pub(crate) fn file_hard_link_count(file: &fs::File) -> io::Result<u32> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
    };

    // SAFETY: `BY_HANDLE_FILE_INFORMATION` is a plain Win32 output struct.
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: `file` owns a valid handle and `info` is a valid output buffer.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(info.nNumberOfLinks)
}

/// Number of hard links to the file at `path` (Win32 `nNumberOfLinks`).
///
/// `MetadataExt::number_of_links` is still unstable on the pinned toolchain,
/// so the link count is read through `GetFileInformationByHandle`. Callers
/// treat anything other than `1` as a hard-link alias.
#[cfg(windows)]
pub(crate) fn hard_link_count(path: &Path) -> io::Result<u32> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ,
        FILE_SHARE_WRITE,
    };

    let file = fs::OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    file_hard_link_count(&file)
}

/// Best-effort directory metadata flush on Windows via `FILE_FLAG_BACKUP_SEMANTICS`.
///
/// Allowlists expected filesystem/ACL rejections (`PermissionDenied`, `Unsupported`,
/// and `ERROR_INVALID_FUNCTION`), while propagating unexpected I/O failures.
#[cfg(windows)]
pub(crate) fn sync_dir_windows(path: &Path) -> io::Result<()> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Foundation::ERROR_INVALID_FUNCTION;
    use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_BACKUP_SEMANTICS;

    fn is_expected_dir_sync_error(err: &io::Error) -> bool {
        matches!(
            err.kind(),
            io::ErrorKind::PermissionDenied | io::ErrorKind::Unsupported
        ) || err.raw_os_error() == Some(ERROR_INVALID_FUNCTION as i32)
    }

    if !fs::metadata(path)?.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("path {} is not a directory", path.display()),
        ));
    }
    match fs::OpenOptions::new()
        .write(true)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
    {
        Ok(directory) => match directory.sync_all() {
            Ok(()) => Ok(()),
            Err(err) if is_expected_dir_sync_error(&err) => Ok(()),
            Err(err) => {
                log::warn!(
                    "sync_dir_windows flush failed for {}: {err}",
                    path.display()
                );
                Err(err)
            }
        },
        Err(err) if is_expected_dir_sync_error(&err) => Ok(()),
        Err(err) => {
            log::warn!("sync_dir_windows open failed for {}: {err}", path.display());
            Err(err)
        }
    }
}

/// Owned duplicate of a process handle that can be polled for exit without
/// consuming the wait state of the original handle.
#[cfg(windows)]
pub(crate) struct ProcessReference(std::os::windows::io::OwnedHandle);

#[cfg(windows)]
impl ProcessReference {
    /// Duplicate `child`'s live process handle into an owned handle with
    /// `SYNCHRONIZE` and `PROCESS_QUERY_LIMITED_INFORMATION` access.
    pub(crate) fn duplicate_child(child: &tokio::process::Child) -> io::Result<Self> {
        use std::os::windows::io::FromRawHandle;
        use windows_sys::Win32::Foundation::{DuplicateHandle, HANDLE, INVALID_HANDLE_VALUE};
        use windows_sys::Win32::Storage::FileSystem::SYNCHRONIZE;
        use windows_sys::Win32::System::Threading::{
            GetCurrentProcess, PROCESS_QUERY_LIMITED_INFORMATION,
        };

        let Some(source) = child.raw_handle() else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "child process handle unavailable",
            ));
        };
        let source = source as HANDLE;
        if source.is_null() || source == INVALID_HANDLE_VALUE {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid child process handle",
            ));
        }
        // SAFETY: `GetCurrentProcess` returns the process pseudohandle and never fails.
        let current = unsafe { GetCurrentProcess() };
        let mut target: HANDLE = std::ptr::null_mut();
        // SAFETY: `source` is a live, non-null, non-sentinel process handle owned by
        // `child`, `current` is the current process pseudohandle, and `target` is a
        // valid output pointer.
        let ok = unsafe {
            DuplicateHandle(
                current,
                source,
                current,
                &mut target,
                SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION,
                0,
                0,
            )
        };
        if ok == 0 || target.is_null() || target == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `DuplicateHandle` returned a new unique handle that we own.
        Ok(Self(unsafe {
            std::os::windows::io::OwnedHandle::from_raw_handle(target)
        }))
    }

    /// `true` when the process has exited. The zero-millisecond wait only
    /// observes state; it does not consume the process object's signaled state.
    pub(crate) fn has_exited(&self) -> io::Result<bool> {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT};
        use windows_sys::Win32::System::Threading::WaitForSingleObject;

        // SAFETY: `self.0` owns a valid process handle with SYNCHRONIZE access.
        match unsafe { WaitForSingleObject(self.0.as_raw_handle(), 0) } {
            WAIT_OBJECT_0 => Ok(true),
            WAIT_TIMEOUT => Ok(false),
            _ => Err(io::Error::last_os_error()),
        }
    }
}

/// Decode raw command/job stdout or stderr bytes into readable UTF-8 text and
/// an encoding label without altering the underlying byte stream or its digest.
///
/// Order: strict UTF-8 -> UTF-16LE/BE with BOM -> Windows OEM/ANSI code page
/// (when no NUL bytes are present, e.g. CP936/GBK on Chinese Windows) ->
/// lossy UTF-8 fallback.
pub(crate) fn decode_command_output(bytes: &[u8]) -> (Cow<'_, str>, &'static str) {
    if let Ok(text) = std::str::from_utf8(bytes) {
        return (Cow::Borrowed(text), "utf-8");
    }
    if bytes.len() >= 2 && bytes.len().is_multiple_of(2) {
        if let Some(rest) = bytes.strip_prefix(&[0xFF, 0xFE]) {
            let units: Vec<u16> = rest
                .chunks_exact(2)
                .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
                .collect();
            if let Ok(text) = String::from_utf16(&units) {
                return (Cow::Owned(text), "utf-16le");
            }
        } else if let Some(rest) = bytes.strip_prefix(&[0xFE, 0xFF]) {
            let units: Vec<u16> = rest
                .chunks_exact(2)
                .map(|pair| u16::from_be_bytes([pair[0], pair[1]]))
                .collect();
            if let Ok(text) = String::from_utf16(&units) {
                return (Cow::Owned(text), "utf-16be");
            }
        }
    }
    #[cfg(windows)]
    if !bytes.contains(&0) {
        use windows_sys::Win32::Globalization::{GetACP, GetOEMCP};
        // SAFETY: `GetOEMCP` and `GetACP` are thread-safe Win32 queries with no pointers.
        let oem_cp = unsafe { GetOEMCP() };
        if let Some(text) = decode_windows_codepage(bytes, oem_cp) {
            return (Cow::Owned(text), "windows-oem");
        }
        // SAFETY: `GetACP` is a thread-safe Win32 query with no pointers.
        let acp = unsafe { GetACP() };
        if acp != oem_cp
            && let Some(text) = decode_windows_codepage(bytes, acp)
        {
            return (Cow::Owned(text), "windows-acp");
        }
    }
    (String::from_utf8_lossy(bytes), "lossy-utf-8")
}

#[cfg(windows)]
fn decode_windows_codepage(bytes: &[u8], codepage: u32) -> Option<String> {
    use windows_sys::Win32::Globalization::{CP_UTF8, MB_ERR_INVALID_CHARS, MultiByteToWideChar};

    if bytes.is_empty() || codepage == 0 || codepage == CP_UTF8 {
        return None;
    }
    let len = i32::try_from(bytes.len()).ok()?;
    // SAFETY: `bytes` is valid for `len` bytes and passing a null output pointer
    // with `cchWideChar = 0` queries the required UTF-16 buffer length.
    let needed = unsafe {
        MultiByteToWideChar(
            codepage,
            MB_ERR_INVALID_CHARS,
            bytes.as_ptr(),
            len,
            std::ptr::null_mut(),
            0,
        )
    };
    if needed <= 0 {
        return None;
    }
    let mut wide = vec![0u16; needed as usize];
    // SAFETY: `wide` has capacity `needed` UTF-16 units and `bytes` is valid for `len` bytes.
    let written = unsafe {
        MultiByteToWideChar(
            codepage,
            MB_ERR_INVALID_CHARS,
            bytes.as_ptr(),
            len,
            wide.as_mut_ptr(),
            needed,
        )
    };
    if written <= 0 {
        return None;
    }
    wide.truncate(written as usize);
    String::from_utf16(&wide).ok()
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

    #[test]
    fn replace_file_over_read_only_target_is_all_or_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src.tmp");
        let dst = dir.path().join("target.json");
        fs::write(&dst, b"old").unwrap();
        fs::write(&src, b"new-content").unwrap();
        let mut permissions = fs::metadata(&dst).unwrap().permissions();
        permissions.set_readonly(true);
        fs::set_permissions(&dst, permissions).unwrap();

        let result = replace_file(&src, &dst);

        // Restore write access so the temporary directory can be cleaned up.
        if let Ok(metadata) = fs::metadata(&dst) {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = fs::set_permissions(&dst, fs::Permissions::from_mode(0o600));
                let _ = metadata;
            }
            #[cfg(not(unix))]
            {
                let mut permissions = metadata.permissions();
                #[allow(clippy::permissions_set_readonly_false)]
                permissions.set_readonly(false);
                let _ = fs::set_permissions(&dst, permissions);
            }
        }

        match result {
            // Unix rename, and Windows filesystems that honour the standard
            // library's POSIX-semantics fallback, replace the read-only target.
            Ok(()) => {
                assert!(!src.exists());
                assert_eq!(fs::read(&dst).unwrap(), b"new-content");
            }
            // Windows filesystems without POSIX rename semantics refuse to
            // replace a read-only target. The destination must stay intact and
            // the source must not be lost, so the caller can retry or report.
            Err(error) => {
                assert_eq!(
                    error.kind(),
                    std::io::ErrorKind::PermissionDenied,
                    "{error}"
                );
                assert_eq!(fs::read(&dst).unwrap(), b"old");
                assert!(src.exists());
            }
        }
    }

    #[cfg(windows)]
    #[test]
    fn normalize_canonical_path_only_strips_drive_and_unc_verbatim_prefixes() {
        assert_eq!(
            normalize_canonical_path(PathBuf::from(r"\\?\C:\work\data\file")),
            PathBuf::from(r"C:\work\data\file")
        );
        assert_eq!(
            normalize_canonical_path(PathBuf::from(r"\\?\UNC\server\share\file")),
            PathBuf::from(r"\\server\share\file")
        );
        let volume = PathBuf::from(r"\\?\Volume{01234567-89ab-cdef-0123-456789abcdef}\file");
        assert_eq!(normalize_canonical_path(volume.clone()), volume);
        let globalroot = PathBuf::from(r"\\?\GLOBALROOT\Device\HarddiskVolume1\file");
        assert_eq!(normalize_canonical_path(globalroot.clone()), globalroot);
    }

    #[cfg(windows)]
    #[test]
    fn verbatim_and_normalized_paths_compare_as_same_path() {
        let verbatim = Path::new(r"\\?\C:\work\data\provider-keys\key");
        let normalized = Path::new(r"c:\work\data\provider-keys\key");
        assert!(paths_equal(verbatim, normalized));
        assert!(path_within_root(verbatim, Path::new(r"C:\work\data")));
        assert!(path_within_root(normalized, Path::new(r"\\?\C:\work\data")));
        assert!(!paths_equal(verbatim, Path::new(r"\\?\C:\work\data")));
    }

    #[test]
    fn decode_command_output_handles_utf8_utf16_and_binary() {
        let (text, enc) = decode_command_output("hello 中文".as_bytes());
        assert_eq!(text, "hello 中文");
        assert_eq!(enc, "utf-8");

        let mut utf16le = vec![0xFF, 0xFE];
        for unit in "中文OK".encode_utf16() {
            utf16le.extend_from_slice(&unit.to_le_bytes());
        }
        let (text, enc) = decode_command_output(&utf16le);
        assert_eq!(text, "中文OK");
        assert_eq!(enc, "utf-16le");

        let mut utf16be = vec![0xFE, 0xFF];
        for unit in "中文OK".encode_utf16() {
            utf16be.extend_from_slice(&unit.to_be_bytes());
        }
        let (text, enc) = decode_command_output(&utf16be);
        assert_eq!(text, "中文OK");
        assert_eq!(enc, "utf-16be");

        // Binary streams with NUL bytes never get misclassified as OEM text.
        let (_text, enc) = decode_command_output(&[0x00, 0xD6, 0xD0, 0xFF]);
        assert_eq!(enc, "lossy-utf-8");
    }

    #[cfg(windows)]
    #[test]
    fn decode_windows_codepage_decodes_cp936_gbk_text() {
        // "中文测试" in GBK/CP936: D6 D0 CE C4 B2 E2 CA D4
        let gbk = [0xD6, 0xD0, 0xCE, 0xC4, 0xB2, 0xE2, 0xCA, 0xD4];
        assert_eq!(
            decode_windows_codepage(&gbk, 936).as_deref(),
            Some("中文测试")
        );
        // Invalid trailing lead byte fails strictly under MB_ERR_INVALID_CHARS.
        assert_eq!(decode_windows_codepage(&[0xD6], 936), None);
    }

    #[cfg(windows)]
    #[test]
    fn windows_job_kills_assigned_process_on_drop() {
        use std::os::windows::io::AsRawHandle;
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
        job.assign_raw_handle(child.as_raw_handle() as _).unwrap();
        drop(job);
        let status = child.wait().unwrap();
        assert!(!status.success());
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
    }
}
