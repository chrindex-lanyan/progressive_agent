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

/// Resolve the per-user state root fallback when `HOME`/`USERPROFILE` is absent.
pub fn default_state_root() -> Option<PathBuf> {
    default_state_root_with(|name| std::env::var_os(name))
}

fn default_state_root_with(env: impl Fn(&str) -> Option<std::ffi::OsString>) -> Option<PathBuf> {
    let absolute_env = |name: &str| {
        env(name)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
    };
    #[cfg(windows)]
    {
        absolute_env("LOCALAPPDATA").or_else(|| {
            absolute_env("USERPROFILE")
                .or_else(|| absolute_env("HOME"))
                .map(|home| home.join("AppData").join("Local"))
        })
    }
    #[cfg(not(windows))]
    {
        absolute_env("XDG_STATE_HOME")
            .or_else(|| absolute_env("HOME").map(|home| home.join(".local/state")))
    }
}

/// Resolve the default account-scoped local Progressive Agent directory
/// (`~/.progressive-agent` on Unix, `%USERPROFILE%\.progressive-agent` on Windows).
///
/// Falls back to `XDG_STATE_HOME/progressive-agent` (Unix) or
/// `%LOCALAPPDATA%\progressive-agent` (Windows) only when `HOME`/`USERPROFILE`
/// is absent or not an absolute path.
pub fn default_user_data_dir() -> Option<PathBuf> {
    resolve_default_user_data_dir(|name| std::env::var_os(name))
}

fn resolve_default_user_data_dir(
    env: impl Fn(&str) -> Option<std::ffi::OsString>,
) -> Option<PathBuf> {
    let absolute_env = |name: &str| {
        env(name)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
    };
    #[cfg(windows)]
    let home = absolute_env("USERPROFILE").or_else(|| absolute_env("HOME"));
    #[cfg(not(windows))]
    let home = absolute_env("HOME");

    if let Some(home) = home {
        return Some(home.join(".progressive-agent"));
    }
    default_state_root_with(env).map(|state| state.join("progressive-agent"))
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

/// Preserve essential Windows OS and user-profile runtime variables after
/// `env_clear()` so Winsock, TLS/crypto, DLL loading, and user-level dev
/// toolchains (`cargo`, `rustup`, `python`, `node`, `uv`, `xmake`) stay functional.
#[cfg(windows)]
pub(crate) const WINDOWS_BASELINE_ENV_KEYS: [&str; 16] = [
    "SystemRoot",
    "WINDIR",
    "SystemDrive",
    "COMSPEC",
    "TEMP",
    "TMP",
    "PATHEXT",
    "USERPROFILE",
    "APPDATA",
    "LOCALAPPDATA",
    "HOME",
    "HOMEDRIVE",
    "HOMEPATH",
    "ProgramFiles",
    "ProgramFiles(x86)",
    "ProgramData",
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
pub fn file_hard_link_count(file: &fs::File) -> io::Result<u32> {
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

/// Open an existing file for reading without following a leaf symlink/reparse point.
pub fn open_no_follow_read(path: &Path) -> io::Result<fs::File> {
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    options.open(path)
}

/// True when `letter` (`b'A'..=b'Z'`) refers to an existing local fixed drive.
///
/// Uses `GetLogicalDrives` + `GetDriveTypeW` instead of touching the filesystem,
/// avoiding multi-second stalls on disconnected mapped network drives or empty
/// optical drives during startup.
#[cfg(windows)]
pub fn is_fixed_local_drive(letter: u8) -> bool {
    use windows_sys::Win32::Storage::FileSystem::{GetDriveTypeW, GetLogicalDrives};
    // Win32 `DRIVE_FIXED` constant (not re-exported by windows-sys 0.61).
    const DRIVE_FIXED: u32 = 3;

    if !letter.is_ascii_uppercase() {
        return false;
    }
    let bit = 1u32 << (letter - b'A');
    // SAFETY: `GetLogicalDrives` takes no pointers and returns a bitmask.
    let mask = unsafe { GetLogicalDrives() };
    if mask & bit == 0 {
        return false;
    }
    let root: [u16; 4] = [u16::from(letter), u16::from(b':'), u16::from(b'\\'), 0];
    // SAFETY: `root` is a NUL-terminated UTF-16 drive root string (`X:\`).
    unsafe { GetDriveTypeW(root.as_ptr()) == DRIVE_FIXED }
}

/// Windows private NTFS DACL and owner-SID helpers for Core-owned state and
/// credential files (`workspaces.sock`, `ingress-token`, `provider-keys/*`,
/// `storage.sqlite3`, settings files).
#[cfg(windows)]
mod windows_acl {
    use std::fs;
    use std::io;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use std::path::Path;
    use std::ptr;

    use windows_sys::Win32::Foundation::{CloseHandle, ERROR_SUCCESS, HANDLE, HLOCAL, LocalFree};
    use windows_sys::Win32::Security::Authorization::{
        ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
        GetSecurityInfo, SDDL_REVISION_1, SE_FILE_OBJECT, SetSecurityInfo,
    };
    use windows_sys::Win32::Security::{
        ACCESS_ALLOWED_ACE, ACL, ACL_SIZE_INFORMATION, AclSizeInformation, CreateWellKnownSid,
        DACL_SECURITY_INFORMATION, EqualSid, GetAce, GetAclInformation, GetSecurityDescriptorDacl,
        GetSidIdentifierAuthority, GetTokenInformation, OWNER_SECURITY_INFORMATION,
        PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, SECURITY_MAX_SID_SIZE,
        TOKEN_OWNER, TOKEN_QUERY, TOKEN_USER, TokenOwner, TokenUser, WinBuiltinAdministratorsSid,
        WinLocalSystemSid,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_DELETE,
        FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_TRAVERSE, READ_CONTROL, SYNCHRONIZE, WRITE_DAC,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    const ACCESS_ALLOWED_ACE_TYPE: u8 = 0;

    struct OwnedHandle(HANDLE);
    impl Drop for OwnedHandle {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` is an owned Win32 token handle.
                unsafe { CloseHandle(self.0) };
            }
        }
    }

    struct LocalMem(HLOCAL);
    impl Drop for LocalMem {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` was allocated by a Win32 security API via LocalAlloc.
                unsafe { LocalFree(self.0) };
            }
        }
    }

    struct CurrentProcessSids {
        _user_buf: Vec<u8>,
        user_sid: PSID,
        _owner_buf: Vec<u8>,
        owner_sid: PSID,
    }

    fn query_token_info(token: HANDLE, class: i32) -> io::Result<Vec<u8>> {
        let mut needed: u32 = 0;
        // SAFETY: First call queries required buffer size with null output pointer.
        unsafe {
            GetTokenInformation(token, class, ptr::null_mut(), 0, &mut needed);
        }
        if needed == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut buf = vec![0u8; needed as usize];
        // SAFETY: `buf` has length `needed` bytes and receives `TOKEN_*` struct + trailing SID.
        if unsafe {
            GetTokenInformation(token, class, buf.as_mut_ptr().cast(), needed, &mut needed)
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(buf)
    }

    fn current_process_sids() -> io::Result<CurrentProcessSids> {
        let mut raw_token: HANDLE = ptr::null_mut();
        // SAFETY: `GetCurrentProcess()` is a pseudohandle; `raw_token` receives a new handle.
        if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut raw_token) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let token = OwnedHandle(raw_token);
        let user_buf = query_token_info(token.0, TokenUser)?;
        let owner_buf = query_token_info(token.0, TokenOwner)?;
        // SAFETY: Buffers were populated by `GetTokenInformation(TokenUser / TokenOwner)` and
        // live inside `CurrentProcessSids` for as long as the returned SID pointers are used.
        let user_sid = unsafe { (*(user_buf.as_ptr() as *const TOKEN_USER)).User.Sid };
        let owner_sid = unsafe { (*(owner_buf.as_ptr() as *const TOKEN_OWNER)).Owner };
        if user_sid.is_null() || owner_sid.is_null() {
            return Err(io::Error::other("current process token returned null SID"));
        }
        Ok(CurrentProcessSids {
            _user_buf: user_buf,
            user_sid,
            _owner_buf: owner_buf,
            owner_sid,
        })
    }

    fn sid_to_string(sid: PSID) -> io::Result<String> {
        let mut wide: *mut u16 = ptr::null_mut();
        // SAFETY: `sid` is valid; `wide` receives a LocalAlloc'd NUL-terminated UTF-16 string.
        if unsafe { ConvertSidToStringSidW(sid, &mut wide) } == 0 || wide.is_null() {
            return Err(io::Error::last_os_error());
        }
        let _guard = LocalMem(wide.cast());
        let mut len = 0usize;
        // SAFETY: `wide` is NUL-terminated by `ConvertSidToStringSidW`.
        while unsafe { *wide.add(len) } != 0 {
            len += 1;
        }
        // SAFETY: `wide` has `len` valid UTF-16 code units.
        let slice = unsafe { std::slice::from_raw_parts(wide, len) };
        String::from_utf16(slice)
            .map_err(|_| io::Error::other("invalid UTF-16 in Windows SID string"))
    }

    fn well_known_sid(kind: i32) -> io::Result<Vec<u8>> {
        let mut size = SECURITY_MAX_SID_SIZE;
        let mut buf = vec![0u8; size as usize];
        // SAFETY: `buf` has capacity `SECURITY_MAX_SID_SIZE`.
        if unsafe { CreateWellKnownSid(kind, ptr::null_mut(), buf.as_mut_ptr().cast(), &mut size) }
            == 0
        {
            return Err(io::Error::last_os_error());
        }
        buf.truncate(size as usize);
        Ok(buf)
    }

    fn is_app_package_sid(sid: PSID) -> bool {
        // SECURITY_APP_PACKAGE_AUTHORITY = {0, 0, 0, 0, 0, 15} (S-1-15-...).
        // SAFETY: `sid` is a valid SID from an ACE inside a verified Windows ACL.
        let auth = unsafe { GetSidIdentifierAuthority(sid) };
        if auth.is_null() {
            return false;
        }
        // SAFETY: `auth` is non-null and points to `SID_IDENTIFIER_AUTHORITY`.
        unsafe { (*auth).Value == [0, 0, 0, 0, 0, 15] }
    }

    /// Apply a protected private NTFS DACL granting full control only to the
    /// current user, `SYSTEM`, and `BUILTIN\Administrators` (inheritance blocked).
    pub(crate) fn apply_private_dacl_to_handle(file: &fs::File, is_dir: bool) -> io::Result<()> {
        let sids = current_process_sids()?;
        let user_sid_str = sid_to_string(sids.user_sid)?;
        let flags = if is_dir { "OICI" } else { "" };
        let sddl =
            format!("D:P(A;{flags};FA;;;{user_sid_str})(A;{flags};FA;;;SY)(A;{flags};FA;;;BA)");
        let wide_sddl: Vec<u16> = std::ffi::OsStr::new(&sddl)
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
            return Err(io::Error::last_os_error());
        }
        let _sd_guard = LocalMem(sd.cast());
        let mut dacl_present = 0i32;
        let mut dacl: *mut ACL = ptr::null_mut();
        let mut dacl_defaulted = 0i32;
        // SAFETY: `sd` is a valid self-relative security descriptor from SDDL conversion.
        if unsafe {
            GetSecurityDescriptorDacl(sd, &mut dacl_present, &mut dacl, &mut dacl_defaulted)
        } == 0
            || dacl_present == 0
            || dacl.is_null()
        {
            return Err(io::Error::other("SDDL security descriptor lacked DACL"));
        }
        // SAFETY: `file` owns a valid Win32 handle with `WRITE_DAC` (or creator access);
        // `dacl` points inside `_sd_guard` which outlives the call.
        let status = unsafe {
            SetSecurityInfo(
                file.as_raw_handle(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                ptr::null_mut(),
                ptr::null_mut(),
                dacl,
                ptr::null_mut(),
            )
        };
        if status != ERROR_SUCCESS {
            return Err(io::Error::from_raw_os_error(status as i32));
        }
        Ok(())
    }

    pub fn apply_private_dacl(path: &Path, is_dir: bool) -> io::Result<()> {
        let mut flags = FILE_FLAG_OPEN_REPARSE_POINT;
        if is_dir {
            flags |= FILE_FLAG_BACKUP_SEMANTICS;
        }
        let file = fs::OpenOptions::new()
            .access_mode(WRITE_DAC | READ_CONTROL)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
            .custom_flags(flags)
            .open(path)?;
        let meta = file.metadata()?;
        if super::is_reparse_point(&meta)
            || (is_dir && !meta.is_dir())
            || (!is_dir && !meta.is_file())
        {
            return Err(io::Error::other(
                "refusing to modify ACL on reparse point or unexpected type",
            ));
        }
        apply_private_dacl_to_handle(&file, is_dir)
    }

    /// Verify that an opened handle is owned by the current user (or current
    /// token owner) and has a non-NULL DACL that grants access only to the
    /// owner, `SYSTEM`, and `BUILTIN\Administrators` (plus traverse-only
    /// Windows AppContainer capability ACEs on directories).
    pub fn verify_private_handle_security(file: &fs::File, is_dir: bool) -> io::Result<()> {
        let sids = current_process_sids()?;
        let system_sid = well_known_sid(WinLocalSystemSid)?;
        let admins_sid = well_known_sid(WinBuiltinAdministratorsSid)?;

        let mut owner_sid: PSID = ptr::null_mut();
        let mut dacl: *mut ACL = ptr::null_mut();
        let mut sd: PSECURITY_DESCRIPTOR = ptr::null_mut();
        // SAFETY: `file` owns a live Win32 handle; `sd` receives a LocalAlloc'd descriptor
        // that owns `owner_sid` and `dacl`.
        let status = unsafe {
            GetSecurityInfo(
                file.as_raw_handle(),
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
                &mut owner_sid,
                ptr::null_mut(),
                &mut dacl,
                ptr::null_mut(),
                &mut sd,
            )
        };
        if status != ERROR_SUCCESS {
            return Err(io::Error::from_raw_os_error(status as i32));
        }
        let _sd_guard = LocalMem(sd.cast());
        if owner_sid.is_null() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "private Windows object has no owner SID",
            ));
        }
        // SAFETY: All SIDs are valid Win32 SIDs owned by live buffers.
        let owner_ok = unsafe {
            EqualSid(owner_sid, sids.user_sid) != 0 || EqualSid(owner_sid, sids.owner_sid) != 0
        };
        if !owner_ok {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "private Windows object is not owned by the current user",
            ));
        }
        // A NULL DACL grants Everyone full control.
        if dacl.is_null() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "private Windows object has an unrestricted NULL DACL",
            ));
        }
        let mut acl_info: ACL_SIZE_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: `dacl` is a valid ACL inside `_sd_guard`.
        if unsafe {
            GetAclInformation(
                dacl,
                (&mut acl_info as *mut ACL_SIZE_INFORMATION).cast(),
                std::mem::size_of::<ACL_SIZE_INFORMATION>() as u32,
                AclSizeInformation,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        for idx in 0..acl_info.AceCount {
            let mut ace_ptr: *mut std::ffi::c_void = ptr::null_mut();
            // SAFETY: `idx < acl_info.AceCount` for valid `dacl`.
            if unsafe { GetAce(dacl, idx, &mut ace_ptr) } == 0 || ace_ptr.is_null() {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: Every ACE starts with `ACE_HEADER`; `AceType == 0` is `ACCESS_ALLOWED_ACE`.
            let ace_type = unsafe { *(ace_ptr as *const u8) };
            if ace_type != ACCESS_ALLOWED_ACE_TYPE {
                continue;
            }
            // SAFETY: `ace_type == ACCESS_ALLOWED_ACE_TYPE`.
            let ace = unsafe { &*(ace_ptr as *const ACCESS_ALLOWED_ACE) };
            let ace_sid = ptr::addr_of!(ace.SidStart) as PSID;
            // SAFETY: `ace_sid` points to a valid SID inside the ACL.
            let allowed_principal = unsafe {
                EqualSid(ace_sid, sids.user_sid) != 0
                    || EqualSid(ace_sid, sids.owner_sid) != 0
                    || EqualSid(ace_sid, system_sid.as_ptr() as PSID) != 0
                    || EqualSid(ace_sid, admins_sid.as_ptr() as PSID) != 0
            };
            if allowed_principal {
                continue;
            }
            // Windows 11 inherits a traverse-only `(S,X)` capability ACE (`S-1-15-3-...`)
            // on `%LOCALAPPDATA%` and `%TEMP%` directories; it grants no read/list/write access.
            if is_dir
                && is_app_package_sid(ace_sid)
                && (ace.Mask & !(SYNCHRONIZE | FILE_TRAVERSE)) == 0
            {
                continue;
            }
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "private Windows object grants access to non-owner principals",
            ));
        }
        Ok(())
    }

    pub fn verify_private_path_security(path: &Path, is_dir: bool) -> io::Result<()> {
        let mut flags = FILE_FLAG_OPEN_REPARSE_POINT;
        if is_dir {
            flags |= FILE_FLAG_BACKUP_SEMANTICS;
        }
        let file = fs::OpenOptions::new()
            .access_mode(READ_CONTROL)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
            .custom_flags(flags)
            .open(path)?;
        let meta = file.metadata()?;
        if super::is_reparse_point(&meta)
            || (is_dir && !meta.is_dir())
            || (!is_dir && !meta.is_file())
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "private Windows object is a reparse point or unexpected file type",
            ));
        }
        verify_private_handle_security(&file, is_dir)
    }

    /// Create a brand-new regular file on Windows and immediately apply a
    /// protected private NTFS DACL before any bytes are written.
    pub fn create_private_file(path: &Path, read: bool) -> io::Result<fs::File> {
        use windows_sys::Win32::Storage::FileSystem::{FILE_GENERIC_READ, FILE_GENERIC_WRITE};

        let mut mode = FILE_GENERIC_WRITE | WRITE_DAC | READ_CONTROL;
        if read {
            mode |= FILE_GENERIC_READ;
        }
        let file = fs::OpenOptions::new()
            .write(true)
            .read(read)
            .create_new(true)
            .access_mode(mode)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)?;
        if let Err(err) = apply_private_dacl_to_handle(&file, false) {
            drop(file);
            let _ = fs::remove_file(path);
            return Err(err);
        }
        Ok(file)
    }
}

#[cfg(windows)]
pub use windows_acl::{
    apply_private_dacl, create_private_file, verify_private_handle_security,
    verify_private_path_security,
};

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
    if bytes.len() >= 2 {
        if let Some(rest) = bytes.strip_prefix(&[0xFF, 0xFE]) {
            let even = rest.len() & !1;
            let units: Vec<u16> = rest[..even]
                .chunks_exact(2)
                .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
                .collect();
            if even == rest.len() {
                if let Ok(text) = String::from_utf16(&units) {
                    return (Cow::Owned(text), "utf-16le");
                }
            } else {
                let mut text = String::from_utf16_lossy(&units);
                text.push('\u{FFFD}');
                return (Cow::Owned(text), "utf-16le");
            }
        } else if let Some(rest) = bytes.strip_prefix(&[0xFE, 0xFF]) {
            let even = rest.len() & !1;
            let units: Vec<u16> = rest[..even]
                .chunks_exact(2)
                .map(|pair| u16::from_be_bytes([pair[0], pair[1]]))
                .collect();
            if even == rest.len() {
                if let Ok(text) = String::from_utf16(&units) {
                    return (Cow::Owned(text), "utf-16be");
                }
            } else {
                let mut text = String::from_utf16_lossy(&units);
                text.push('\u{FFFD}');
                return (Cow::Owned(text), "utf-16be");
            }
        }
    }
    #[cfg(windows)]
    if !bytes.contains(&0) {
        use windows_sys::Win32::Globalization::{GetACP, GetOEMCP};
        // Avoid misdecoding chunk- or limit-split UTF-8 streams through single-byte
        // Western OEM codepages (CP437/CP850) where every byte sequence succeeds.
        if looks_like_boundary_split_utf8(bytes, true) {
            return (String::from_utf8_lossy(bytes), "lossy-utf-8");
        }
        // SAFETY: `GetOEMCP` and `GetACP` are thread-safe Win32 queries with no pointers.
        let oem_cp = unsafe { GetOEMCP() };
        let oem_single_byte = codepage_max_char_size(oem_cp) == Some(1);
        if oem_single_byte && looks_like_boundary_split_utf8(bytes, false) {
            return (String::from_utf8_lossy(bytes), "lossy-utf-8");
        }
        if let Some(text) = decode_windows_codepage_boundary_aware(bytes, oem_cp) {
            return (Cow::Owned(text), "windows-oem");
        }
        // SAFETY: `GetACP` is a thread-safe Win32 query with no pointers.
        let acp = unsafe { GetACP() };
        if acp != oem_cp {
            let acp_single_byte = codepage_max_char_size(acp) == Some(1);
            if acp_single_byte && looks_like_boundary_split_utf8(bytes, false) {
                return (String::from_utf8_lossy(bytes), "lossy-utf-8");
            }
            if let Some(text) = decode_windows_codepage_boundary_aware(bytes, acp) {
                return (Cow::Owned(text), "windows-acp");
            }
        }
    }
    (String::from_utf8_lossy(bytes), "lossy-utf-8")
}

/// True when `bytes` is valid UTF-8 except for at most one split multi-byte
/// sequence at the start and/or end of the buffer (e.g. an 8 KiB pipe chunk
/// boundary or `max_output_bytes` truncation).
#[cfg(any(windows, test))]
fn looks_like_boundary_split_utf8(bytes: &[u8], require_multibyte_evidence: bool) -> bool {
    if bytes.is_empty() || bytes.contains(&0) {
        return false;
    }
    let lead = bytes
        .iter()
        .take(3)
        .take_while(|b| (*b & 0xC0) == 0x80)
        .count();
    let tail = &bytes[lead..];
    match std::str::from_utf8(tail) {
        Ok(valid) => {
            if lead == 0 {
                return false;
            }
            !require_multibyte_evidence || valid.bytes().any(|b| b >= 0x80)
        }
        Err(err) => {
            // `error_len() == None` means the only error is an incomplete
            // multi-byte UTF-8 sequence truncated at the very end of `tail`.
            if err.error_len().is_some() {
                return false;
            }
            let valid_prefix = &tail[..err.valid_up_to()];
            if require_multibyte_evidence {
                valid_prefix.iter().any(|&b| b >= 0x80)
            } else {
                true
            }
        }
    }
}

#[cfg(windows)]
fn codepage_max_char_size(codepage: u32) -> Option<u32> {
    use windows_sys::Win32::Globalization::{CPINFO, GetCPInfo};
    // SAFETY: `CPINFO` is a plain Win32 output struct.
    let mut info: CPINFO = unsafe { std::mem::zeroed() };
    // SAFETY: `info` is a valid mutable `CPINFO` pointer.
    if unsafe { GetCPInfo(codepage, &mut info) } == 0 {
        return None;
    }
    Some(info.MaxCharSize)
}

#[cfg(windows)]
fn decode_windows_codepage_boundary_aware(bytes: &[u8], codepage: u32) -> Option<String> {
    if let Some(text) = decode_windows_codepage(bytes, codepage) {
        return Some(text);
    }
    // For DBCS OEM/ANSI codepages (e.g. CP936/GBK, CP932/Shift-JIS), a single
    // truncated lead byte at a chunk or `max_output_bytes` boundary causes
    // `MB_ERR_INVALID_CHARS` to fail for the whole buffer. Retry without that
    // single trailing lead byte so the rest of the text stays readable.
    if bytes.len() >= 2
        && bytes.last().is_some_and(|b| *b >= 0x80)
        && codepage_max_char_size(codepage).is_some_and(|n| n > 1)
        && let Some(mut text) = decode_windows_codepage(&bytes[..bytes.len() - 1], codepage)
    {
        text.push('\u{FFFD}');
        return Some(text);
    }
    None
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
        // Boundary-aware DBCS decoding preserves valid prefix + replacement char.
        let mut gbk_truncated = gbk.to_vec();
        gbk_truncated.push(0xD6);
        assert_eq!(
            decode_windows_codepage_boundary_aware(&gbk_truncated, 936).as_deref(),
            Some("中文测试\u{FFFD}")
        );
    }

    #[test]
    fn decode_command_output_preserves_split_utf8_and_odd_utf16() {
        // Odd-truncated UTF-16LE with BOM decodes valid prefix instead of NUL garbage.
        let mut utf16le_odd = vec![0xFF, 0xFE];
        for unit in "中文OK".encode_utf16() {
            utf16le_odd.extend_from_slice(&unit.to_le_bytes());
        }
        utf16le_odd.push(0x41);
        let (text, enc) = decode_command_output(&utf16le_odd);
        assert_eq!(text, "中文OK\u{FFFD}");
        assert_eq!(enc, "utf-16le");

        // Multi-byte UTF-8 split at end of chunk must not be turned into OEM mojibake.
        let raw = "hello 中文测试".as_bytes();
        let split_end = &raw[..raw.len() - 1];
        assert!(looks_like_boundary_split_utf8(split_end, true));
        let (text, enc) = decode_command_output(split_end);
        assert_eq!(enc, "lossy-utf-8");
        assert!(text.starts_with("hello 中文测"));

        // Orphan leading continuation bytes + valid UTF-8 multi-byte chars.
        let split_start = &raw["hello ".len() + 1..];
        assert!(looks_like_boundary_split_utf8(split_start, true));
    }

    #[cfg(windows)]
    #[test]
    fn private_dacl_blocks_broad_principals_and_accepts_private_objects() {
        use std::process::Command;

        let dir = tempfile::tempdir().unwrap();
        let subdir = dir.path().join("private-sub");
        fs::create_dir(&subdir).unwrap();
        apply_private_dacl(&subdir, true).unwrap();
        verify_private_path_security(&subdir, true).unwrap();

        let secret = subdir.join("secret.txt");
        let file = create_private_file(&secret, false).unwrap();
        verify_private_handle_security(&file, false).unwrap();
        drop(file);
        verify_private_path_security(&secret, false).unwrap();

        // Grant BUILTIN\Users Read via icacls and confirm verification rejects it.
        let status = Command::new("icacls")
            .arg(&secret)
            .args(["/grant", "*S-1-5-32-545:R"])
            .status()
            .unwrap();
        assert!(status.success());
        assert!(verify_private_path_security(&secret, false).is_err());

        // Re-applying protected private DACL strips the broad grant.
        apply_private_dacl(&secret, false).unwrap();
        verify_private_path_security(&secret, false).unwrap();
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

    #[test]
    fn default_user_data_dir_prefers_home_dot_dir_and_falls_back_when_home_absent() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("user");
        let state = dir.path().join("state");

        #[cfg(windows)]
        let resolved = resolve_default_user_data_dir(|name| match name {
            "USERPROFILE" => Some(home.as_os_str().to_owned()),
            "LOCALAPPDATA" => Some(state.as_os_str().to_owned()),
            _ => None,
        });
        #[cfg(not(windows))]
        let resolved = resolve_default_user_data_dir(|name| match name {
            "HOME" => Some(home.as_os_str().to_owned()),
            "XDG_STATE_HOME" => Some(state.as_os_str().to_owned()),
            _ => None,
        });
        assert_eq!(resolved, Some(home.join(".progressive-agent")));

        #[cfg(windows)]
        let fallback = resolve_default_user_data_dir(|name| match name {
            "LOCALAPPDATA" => Some(state.as_os_str().to_owned()),
            _ => None,
        });
        #[cfg(not(windows))]
        let fallback = resolve_default_user_data_dir(|name| match name {
            "XDG_STATE_HOME" => Some(state.as_os_str().to_owned()),
            _ => None,
        });
        assert_eq!(fallback, Some(state.join("progressive-agent")));
        // Empty and relative env vars are ignored instead of producing relative paths.
        assert_eq!(
            resolve_default_user_data_dir(|name| match name {
                "HOME" | "USERPROFILE" => Some(std::ffi::OsString::from("relative/home")),
                "LOCALAPPDATA" | "XDG_STATE_HOME" => Some(std::ffi::OsString::new()),
                _ => None,
            }),
            None
        );
        assert_eq!(resolve_default_user_data_dir(|_| None), None);
    }
}
