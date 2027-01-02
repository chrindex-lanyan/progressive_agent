//! Linux Bubblewrap adapter for prepared command scopes.
use super::*;
use nix::fcntl::OFlag;
use nix::sys::memfd::{MFdFlags, memfd_create};
use nix::unistd::pipe2;
use pa_linux_sandbox::toolchains::{
    ResolvedRoot, SENSITIVE_HOME_DIRS, SENSITIVE_HOME_FILES, build_sandbox_path, toolchain_roots,
    usable_host_home,
};
use pa_linux_sandbox::workspace::{
    Mounts, SCAN_LIMIT, Workspace, configure_view_probe, exclude_child,
};
use std::ffi::OsStr;
use std::io::{Seek, Write};

const BWRAP: &str = "/usr/bin/bwrap";
/// Environment keys owned by the sandbox itself; operator-allowlisted script env
/// never overrides these inside Bubblewrap.
fn is_sandbox_reserved_env(key: &str) -> bool {
    matches!(
        key,
        "PATH" | "HOME" | "TMPDIR" | "BASH_ENV" | "GIT_CONFIG_NOSYSTEM" | "GIT_OPTIONAL_LOCKS"
    )
}

/// True when a canonicalized executable lives inside one of the read-only
/// runtime trees mounted into Bubblewrap (`/usr`, `/bin`, `/opt`, or unmasked
/// host `$HOME`), and not inside the writable workspace or masked sensitive paths.
fn program_in_ro_runtime(program: &Path, workspace_root: Option<&Path>) -> bool {
    if !program.is_absolute() {
        return false;
    }
    if workspace_root.is_some_and(|root| program.starts_with(root)) {
        return false;
    }
    if pa_linux_sandbox::in_system_runtime(program) {
        return true;
    }
    let host_home = std::env::var_os("HOME").map(PathBuf::from);
    if let Some(home) = usable_host_home(host_home.as_deref())
        && home.contains(program)
    {
        let blocked = SENSITIVE_HOME_DIRS
            .iter()
            .chain(SENSITIVE_HOME_FILES.iter())
            .any(|rel| {
                let raw = home.canon.join(rel);
                program.starts_with(&raw)
                    || std::fs::canonicalize(&raw).is_ok_and(|c| program.starts_with(&c))
            });
        return !blocked;
    }
    toolchain_roots(&[])
        .iter()
        .any(|root| root.contains(program))
}

pub(in crate::tools::backend) fn bash_view_candidate(
    program: &Path,
    args: &[String],
    env: &BTreeMap<String, String>,
) -> bool {
    matches!(program.to_str(), Some("/usr/bin/bash" | "/bin/bash"))
        && matches!(args, [flag, _] if matches!(flag.as_str(), "-c" | "-lc"))
        && env
            .keys()
            .all(|key| key == "PATH" || !is_sandbox_reserved_env(key))
}

/// General `WorkspaceWrite` sandbox eligibility: any registered executable living
/// in a mounted read-only runtime tree (`/usr`, `/bin`, `/opt`, or unmasked host
/// `$HOME`) can run inside Bubblewrap without per-tool argv whitelisting.
pub(in crate::tools::backend) fn workspace_write_candidate(
    program: &Path,
    env: &BTreeMap<String, String>,
    workspace_root: &Path,
) -> bool {
    program_in_ro_runtime(program, Some(workspace_root))
        && env
            .keys()
            .all(|key| key == "PATH" || !is_sandbox_reserved_env(key))
}

pub(in crate::tools::backend) fn scope(
    program: &Path,
    args: &[String],
    env: &BTreeMap<String, String>,
) -> Option<Scope> {
    if env
        .keys()
        .any(|key| key != "PATH" && is_sandbox_reserved_env(key))
    {
        return None;
    }
    let args: Vec<_> = args.iter().map(String::as_str).collect();
    let base = program.file_name().and_then(|name| name.to_str());
    let invocation = (program.to_str(), args.as_slice());
    // These exact invocations do not consume project files or depend on cwd.
    // Never reuse this profile for a workspace-reading variant of any utility.
    if matches!(
        invocation,
        (Some("/usr/bin/uname"), [] | ["-s" | "-m"]) | (Some("/usr/bin/nproc"), [])
    ) || (matches!(args.as_slice(), ["--version"])
        && matches!(base, Some("git" | "make" | "ninja" | "cargo"))
        && program_in_ro_runtime(program, None))
    {
        return Some(Scope::RuntimeOnly);
    }
    if program_in_ro_runtime(program, None)
        && matches!(
            (base, args.as_slice()),
            (Some("cargo"), [sub, ..])
                if matches!(
                    *sub,
                    "test" | "build" | "check" | "clippy" | "fmt" | "doc" | "run" | "metadata" | "tree"
                )
        )
        || matches!(
            invocation,
            (
                Some("/usr/bin/make" | "/usr/bin/ninja"),
                [] | ["all" | "build" | "test" | "check"]
            )
        )
    {
        return Some(Scope::Workspace);
    }
    match invocation {
        (Some("/usr/bin/git"), ["status", rest @ ..]) => rest.iter().all(|arg| {
            matches!(
                *arg,
                "--short" | "-s" | "--porcelain" | "--porcelain=v1" | "--branch" | "-b"
            )
        }),
        (
            Some(
                "/usr/bin/printf" | "/usr/bin/echo" | "/usr/bin/pwd" | "/usr/bin/true"
                | "/usr/bin/false",
            ),
            _,
        ) => true,
        (Some("/usr/bin/bash" | "/bin/bash" | "/usr/bin/dash" | "/bin/dash"), ["-c", code]) => {
            const BUILTINS: &[&str] = &["printf", "echo", "pwd", "true", "false"];
            code.split_ascii_whitespace()
                .next()
                .is_some_and(|word| BUILTINS.contains(&word))
                && code
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b" _-.%".contains(&b))
        }
        _ => false,
    }
    .then_some(Scope::ReadOnlyWorkspace)
}

fn base() -> Result<std::process::Command, ToolError> {
    let host_home = std::env::var_os("HOME").map(PathBuf::from);
    let host_path = std::env::var_os("PATH");
    base_with_host_env(host_home.as_deref(), host_path.as_deref(), &[], false)
}

fn host_true_path() -> &'static str {
    if Path::new("/usr/bin/true").exists() {
        "/usr/bin/true"
    } else {
        "/bin/true"
    }
}

fn host_bash_path() -> &'static str {
    if Path::new("/usr/bin/bash").exists() {
        "/usr/bin/bash"
    } else {
        "/bin/bash"
    }
}

fn verify_bwrap_binary() -> Result<(), ToolError> {
    let m = std::fs::symlink_metadata(BWRAP).map_err(|_| err("workspace_sandbox_unavailable"))?;
    if !m.is_file() || m.uid() != 0 || m.mode() & 0o6022 != 0 || m.mode() & 0o111 == 0 {
        return Err(err("workspace_sandbox_unavailable"));
    }
    Ok(())
}

fn bwrap_supports_disable_userns() -> bool {
    static BWRAP_DISABLE_USERNS: OnceLock<bool> = OnceLock::new();
    *BWRAP_DISABLE_USERNS.get_or_init(|| {
        let Ok(mut probe) =
            pa_linux_sandbox::workspace_command(Path::new(BWRAP), None, None, &[], false, true)
        else {
            return false;
        };
        probe
            .args(["--", host_true_path()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    })
}

fn masked_host_unmaskable_path(path: &Path) -> bool {
    path == Path::new("/") || path.starts_with("/proc") || path.starts_with("/dev")
}

fn host_home_env() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

fn passwd_home_dir() -> Option<PathBuf> {
    nix::unistd::User::from_uid(nix::unistd::Uid::current())
        .ok()
        .flatten()
        .map(|user| user.dir)
        .filter(|path| !path.as_os_str().is_empty())
}

/// Resolve the user's host home for `MaskedHost` fail-closed.
/// Unlike workspace RO sandboxes, `--bind / /` exposes the full filesystem
/// read-write, so failing to resolve a maskable home MUST fail closed instead
/// of silently dropping `SENSITIVE_HOME_*` masks.
fn resolve_masked_host_home(raw: Option<&Path>) -> Result<ResolvedRoot, ToolError> {
    let candidate = match raw.filter(|p| !p.as_os_str().is_empty()) {
        Some(path) => path.to_path_buf(),
        None => passwd_home_dir().ok_or_else(|| err("workspace_sandbox_unavailable"))?,
    };
    if !candidate.is_absolute() || masked_host_unmaskable_path(&candidate) {
        return Err(err("workspace_sandbox_unavailable"));
    }
    let canon =
        std::fs::canonicalize(&candidate).map_err(|_| err("workspace_sandbox_unavailable"))?;
    if !canon.is_dir() || masked_host_unmaskable_path(&canon) {
        return Err(err("workspace_sandbox_unavailable"));
    }
    Ok(ResolvedRoot {
        raw: candidate,
        canon,
    })
}

fn path_covered_by_masked_dir(path: &Path, masked_dirs: &[PathBuf]) -> bool {
    if !path.is_absolute()
        || path
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return false;
    }
    match std::fs::symlink_metadata(path) {
        Ok(lmeta) if lmeta.file_type().is_symlink() => {
            // A symlink is covered only if its parent is canonically inside a
            // masked directory AND (if reachable) its canonical target is also
            // inside a masked directory.
            let parent_covered = path
                .parent()
                .and_then(|parent| std::fs::canonicalize(parent).ok())
                .is_some_and(|canon_parent| {
                    masked_dirs.iter().any(|dir| canon_parent.starts_with(dir))
                });
            if !parent_covered {
                return false;
            }
            match std::fs::canonicalize(path) {
                Ok(canon_target) => masked_dirs.iter().any(|dir| canon_target.starts_with(dir)),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => true,
                Err(_) => false,
            }
        }
        Ok(_) => std::fs::canonicalize(path)
            .ok()
            .is_some_and(|canon| masked_dirs.iter().any(|dir| canon.starts_with(dir))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            // Walk up across missing leaves (e.g. reserved credential paths
            // under a masked data_dir or symlinked /home -> /var/home) to the
            // deepest existing ancestor.
            let mut cursor = path;
            while let Some(parent) = cursor.parent() {
                match std::fs::symlink_metadata(parent) {
                    Ok(_) => {
                        return std::fs::canonicalize(parent).ok().is_some_and(|canon| {
                            masked_dirs.iter().any(|dir| canon.starts_with(dir))
                        });
                    }
                    Err(pe) if pe.kind() == std::io::ErrorKind::NotFound => {
                        cursor = parent;
                    }
                    Err(_) => return false,
                }
            }
            false
        }
        Err(_) => false,
    }
}

fn plan_masked_host_overlays(
    masked_home: &ResolvedRoot,
    protected_masks: &[PathBuf],
) -> Result<(Vec<PathBuf>, Vec<PathBuf>), ToolError> {
    let mut dir_masks: Vec<PathBuf> = Vec::new();
    let mut file_masks: Vec<PathBuf> = Vec::new();

    // 1. Best-effort sensitive home directories/files (covering both active
    // `$HOME` and the current UID's `/etc/passwd` home when overridden) and /run/WSL.
    let mut sensitive_homes: Vec<PathBuf> = vec![masked_home.canon.clone()];
    if let Some(pw_dir) = passwd_home_dir()
        && pw_dir.is_absolute()
        && !masked_host_unmaskable_path(&pw_dir)
        && let Ok(pw_canon) = std::fs::canonicalize(&pw_dir)
        && pw_canon.is_dir()
        && !masked_host_unmaskable_path(&pw_canon)
        && !sensitive_homes.contains(&pw_canon)
    {
        sensitive_homes.push(pw_canon);
    }
    let mut sensitive_candidates: Vec<PathBuf> = Vec::new();
    for home_root in &sensitive_homes {
        for rel in SENSITIVE_HOME_DIRS {
            sensitive_candidates.push(home_root.join(rel));
        }
        for rel in SENSITIVE_HOME_FILES {
            sensitive_candidates.push(home_root.join(rel));
        }
    }
    if Path::new("/run/WSL").exists() {
        sensitive_candidates.push(PathBuf::from("/run/WSL"));
    }
    for candidate in sensitive_candidates {
        let Ok(canon) = std::fs::canonicalize(&candidate) else {
            continue;
        };
        if masked_host_unmaskable_path(&canon) {
            continue;
        }
        let Ok(meta) = std::fs::metadata(&canon) else {
            continue;
        };
        if meta.is_dir() {
            dir_masks.push(canon);
        } else if meta.is_file() {
            file_masks.push(canon);
        }
    }

    // 2. Mandatory PA Protection directories (non-symlink existing dirs).
    for raw in protected_masks {
        if masked_host_unmaskable_path(raw) {
            return Err(err("workspace_sandbox_protected_path_unavailable"));
        }
        if let Ok(lmeta) = std::fs::symlink_metadata(raw)
            && !lmeta.file_type().is_symlink()
            && lmeta.is_dir()
        {
            let canon = std::fs::canonicalize(raw)
                .map_err(|_| err("workspace_sandbox_protected_path_unavailable"))?;
            if masked_host_unmaskable_path(&canon) {
                return Err(err("workspace_sandbox_protected_path_unavailable"));
            }
            dir_masks.push(canon);
        }
    }

    dir_masks.sort_by(|a, b| {
        a.components()
            .count()
            .cmp(&b.components().count())
            .then(a.cmp(b))
    });
    dir_masks.dedup();
    let mut applied_dirs: Vec<PathBuf> = Vec::new();
    for dir in dir_masks {
        if applied_dirs.iter().any(|parent| dir.starts_with(parent)) {
            continue;
        }
        applied_dirs.push(dir);
    }

    // 3. Mandatory verification for every PA Protection entry: missing leaves,
    // symlinks inside unmasked writable parents, or special files fail closed
    // because `--bind / /` is writable.
    let mut extra_dirs: Vec<PathBuf> = Vec::new();
    for raw in protected_masks {
        if path_covered_by_masked_dir(raw, &applied_dirs) {
            continue;
        }
        let lmeta = std::fs::symlink_metadata(raw)
            .map_err(|_| err("workspace_sandbox_protected_path_unavailable"))?;
        if lmeta.file_type().is_symlink() {
            return Err(err("workspace_sandbox_protected_path_unavailable"));
        }
        let canon = std::fs::canonicalize(raw)
            .map_err(|_| err("workspace_sandbox_protected_path_unavailable"))?;
        if masked_host_unmaskable_path(&canon) {
            return Err(err("workspace_sandbox_protected_path_unavailable"));
        }
        let meta = std::fs::metadata(&canon)
            .map_err(|_| err("workspace_sandbox_protected_path_unavailable"))?;
        if meta.is_dir() {
            if !applied_dirs.iter().any(|p| canon.starts_with(p)) {
                extra_dirs.push(canon);
            }
        } else if meta.is_file() {
            file_masks.push(canon);
        } else {
            return Err(err("workspace_sandbox_protected_path_unavailable"));
        }
    }

    if !extra_dirs.is_empty() {
        applied_dirs.extend(extra_dirs);
        applied_dirs.sort_by(|a, b| {
            a.components()
                .count()
                .cmp(&b.components().count())
                .then(a.cmp(b))
        });
        applied_dirs.dedup();
        let mut compacted: Vec<PathBuf> = Vec::new();
        for dir in applied_dirs {
            if compacted.iter().any(|parent| dir.starts_with(parent)) {
                continue;
            }
            compacted.push(dir);
        }
        applied_dirs = compacted;
    }

    file_masks.sort();
    file_masks.dedup();
    file_masks.retain(|file| !applied_dirs.iter().any(|parent| file.starts_with(parent)));

    Ok((applied_dirs, file_masks))
}

struct MaskedHostPlan {
    masked_home: ResolvedRoot,
    applied_dirs: Vec<PathBuf>,
    file_masks: Vec<PathBuf>,
    host_path: Option<OsString>,
}

fn build_masked_host_command_from_plan(
    plan: &MaskedHostPlan,
) -> Result<std::process::Command, ToolError> {
    verify_bwrap_binary()?;
    let toolchain_home = usable_host_home(Some(&plan.masked_home.raw))
        .filter(|home| !plan.applied_dirs.iter().any(|m| home.canon.starts_with(m)));
    let sandbox_path = build_sandbox_path(
        toolchain_home.as_ref(),
        plan.host_path.as_deref(),
        &plan.applied_dirs,
        &toolchain_roots(&plan.applied_dirs),
    );
    let mut cmd = std::process::Command::new(BWRAP);
    cmd.env_clear().current_dir("/").arg("--unshare-user");
    if bwrap_supports_disable_userns() {
        cmd.arg("--disable-userns");
    }
    cmd.args([
        "--unshare-pid",
        "--unshare-ipc",
        "--unshare-uts",
        "--cap-drop",
        "ALL",
        "--die-with-parent",
        "--new-session",
        "--clearenv",
        "--bind",
        "/",
        "/",
        "--dev",
        "/dev",
        "--proc",
        "/proc",
    ]);
    for dir in &plan.applied_dirs {
        cmd.arg("--tmpfs").arg(dir).arg("--remount-ro").arg(dir);
    }
    for file in &plan.file_masks {
        cmd.arg("--ro-bind").arg("/dev/null").arg(file);
    }
    let home_env = toolchain_home
        .as_ref()
        .map(|home| home.raw.as_os_str())
        .unwrap_or_else(|| OsStr::new("/tmp"));
    cmd.arg("--setenv")
        .arg("PATH")
        .arg(&sandbox_path)
        .arg("--setenv")
        .arg("HOME")
        .arg(home_env)
        .args(["--setenv", "TMPDIR", "/tmp", "--setenv", "LANG", "C"]);
    if let Some(home) = toolchain_home.as_ref() {
        for (env_name, rel_dir) in [
            ("RUSTUP_HOME", ".rustup"),
            ("CARGO_HOME", ".cargo"),
            ("GOPATH", "go"),
            ("PYENV_ROOT", ".pyenv"),
        ] {
            let dir = home.canon.join(rel_dir);
            if let Ok(canon_dir) = std::fs::canonicalize(&dir)
                && canon_dir.is_dir()
                && canon_dir.starts_with(&home.canon)
                && !plan.applied_dirs.iter().any(|m| canon_dir.starts_with(m))
            {
                cmd.arg("--setenv").arg(env_name).arg(&canon_dir);
            }
        }
    }
    Ok(cmd)
}

fn build_masked_host_command(
    raw_home: Option<&Path>,
    host_path: Option<&OsStr>,
    protected_masks: &[PathBuf],
) -> Result<std::process::Command, ToolError> {
    let masked_home = resolve_masked_host_home(raw_home)?;
    let (applied_dirs, file_masks) = plan_masked_host_overlays(&masked_home, protected_masks)?;
    build_masked_host_command_from_plan(&MaskedHostPlan {
        masked_home,
        applied_dirs,
        file_masks,
        host_path: host_path.map(OsStr::to_os_string),
    })
}

fn base_with_host_env(
    raw_home: Option<&Path>,
    host_path: Option<&OsStr>,
    extra_masks: &[PathBuf],
    allow_network: bool,
) -> Result<std::process::Command, ToolError> {
    verify_bwrap_binary()?;
    pa_linux_sandbox::workspace_command(
        Path::new(BWRAP),
        raw_home,
        host_path,
        extra_masks,
        allow_network,
        bwrap_supports_disable_userns(),
    )
    .map_err(|_| err("workspace_sandbox_unavailable"))
}

static SCANS: OnceLock<Arc<tokio::sync::Semaphore>> = OnceLock::new();

fn scan_permit() -> Result<tokio::sync::OwnedSemaphorePermit, ToolError> {
    SCANS
        .get_or_init(|| Arc::new(tokio::sync::Semaphore::new(16)))
        .clone()
        .try_acquire_owned()
        .map_err(|_| err("workspace_sandbox_scan_busy"))
}

fn probe(scope: Scope, check: &impl Fn() -> Result<(), ToolError>) -> Result<(), ToolError> {
    static BASE_READY: OnceLock<()> = OnceLock::new();
    static BASH_READY: OnceLock<()> = OnceLock::new();
    static VIEW_READY: OnceLock<()> = OnceLock::new();
    static MASKED_HOST_READY: OnceLock<()> = OnceLock::new();
    static BASH_MASKED_HOST_READY: OnceLock<()> = OnceLock::new();
    if scope.is_masked_host() {
        let ready = if scope == Scope::BashMaskedHost {
            &BASH_MASKED_HOST_READY
        } else {
            &MASKED_HOST_READY
        };
        return probe_cached(ready, check, || {
            let host_home = host_home_env();
            let host_path = std::env::var_os("PATH");
            let mut command =
                build_masked_host_command(host_home.as_deref(), host_path.as_deref(), &[])?;
            let receipt = prepare_bash_receipt(&mut command, scope)?;
            command.arg("--");
            if receipt.is_some() {
                command.args([host_bash_path(), "-c"]);
            }
            command.arg(host_true_path());
            Ok((command, receipt))
        });
    }
    let ready = if scope == Scope::ReadOnlyView {
        &VIEW_READY
    } else if scope.bash() {
        &BASH_READY
    } else {
        &BASE_READY
    };
    probe_cached(ready, check, || {
        let mut command = base()?;
        let receipt = configure_probe(&mut command, scope)?;
        Ok((command, receipt))
    })
}

fn configure_probe(
    command: &mut std::process::Command,
    scope: Scope,
) -> Result<Option<BashReceipt>, ToolError> {
    let receipt = prepare_bash_receipt(command, scope)?;
    let true_bin = host_true_path();
    let target = if scope == Scope::ReadOnlyView {
        configure_view_probe(command, Path::new(true_bin)).map_err(err)?
    } else {
        true_bin
    };
    command.arg("--");
    if receipt.is_some() {
        command.args([host_bash_path(), "-c"]);
    }
    command.arg(target);
    Ok(receipt)
}

fn probe_cached(
    ready: &OnceLock<()>,
    check: &impl Fn() -> Result<(), ToolError>,
    build: impl FnOnce() -> Result<(std::process::Command, Option<BashReceipt>), ToolError>,
) -> Result<(), ToolError> {
    static PROBE: Mutex<()> = Mutex::new(());
    let unavailable = || err("workspace_sandbox_unavailable");
    let _probe = loop {
        check()?;
        if ready.get().is_some() {
            return Ok(());
        }
        match PROBE.try_lock() {
            Ok(lock) => break lock,
            Err(std::sync::TryLockError::WouldBlock) => {
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(std::sync::TryLockError::Poisoned(_)) => return Err(unavailable()),
        }
    };
    if ready.get().is_some() {
        return Ok(());
    }
    let (mut command, receipt) = build()?;
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| unavailable())?;
    drop(command);
    loop {
        let outcome = match check() {
            Err(error) => Err(error),
            Ok(()) => match child.try_wait() {
                Ok(Some(status)) => {
                    if !status.success() || receipt.is_some_and(|receipt| !receipt.confirmed()) {
                        return Err(unavailable());
                    }
                    // A failed probe may reflect transient host resources.
                    let _ = ready.set(());
                    return Ok(());
                }
                Ok(None) => {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                }
                Err(_) => Err(unavailable()),
            },
        };
        let _ = child.kill();
        let _ = child.wait();
        return outcome;
    }
}

pub(in crate::tools::backend) fn available() -> bool {
    let end = std::time::Instant::now() + SCAN_LIMIT;
    probe(Scope::RuntimeOnly, &|| check_scan_budget(end)).is_ok()
}

fn check_scan_budget(end: std::time::Instant) -> Result<(), ToolError> {
    if std::time::Instant::now() >= end {
        return Err(err("workspace_sandbox_scan_timeout"));
    }
    Ok(())
}

#[cfg(test)]
mod probe_tests {
    use super::*;

    #[test]
    fn workspace_sandbox_probe_uses_only_scope_required_flags() {
        for (scope, bash, view) in [
            (Scope::RuntimeOnly, false, false),
            (Scope::ReadOnlyWorkspace, false, false),
            (Scope::ReadOnlyView, true, true),
            (Scope::BashWorkspace, true, false),
            (Scope::BashWorkingDirectory, true, false),
        ] {
            let mut command = std::process::Command::new("fixture-bwrap");
            let receipt = configure_probe(&mut command, scope).unwrap();
            assert_eq!(receipt.is_some(), bash, "{scope:?}");
            let has_arg = |flag: &str| command.get_args().any(|arg| arg == flag);
            assert_eq!(has_arg("--ro-bind-data"), bash, "{scope:?}");
            assert_eq!(has_arg("BASH_ENV"), bash, "{scope:?}");
            assert_eq!(has_arg("--ro-bind-fd"), view, "{scope:?}");
        }
    }

    #[test]
    fn workspace_sandbox_mounts_procfs_for_argv0_resolution() {
        if !available() {
            eprintln!("Bubblewrap unavailable: skipping private procfs test");
            return;
        }
        let mut command = base().unwrap();
        command.args(["--", "/usr/bin/bash", "-c", "test -e /proc/self/exe"]);
        let output = command.output().unwrap();
        assert!(
            output.status.success(),
            "private procfs missing: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn workspace_sandbox_probe_failures_allow_a_later_success() {
        let ready = OnceLock::new();
        let end = std::time::Instant::now() + Duration::from_secs(5);
        let check = || check_scan_budget(end);
        let empty_dir = tempfile::tempdir().unwrap();
        let (reader, writer) = pipe2(OFlag::O_CLOEXEC | OFlag::O_NONBLOCK).unwrap();
        drop(writer);
        for (program, receipt) in [
            (empty_dir.path().join("missing-launcher"), None),
            (PathBuf::from("/usr/bin/false"), None),
            (
                PathBuf::from("/usr/bin/true"),
                Some(BashReceipt(reader.into())),
            ),
        ] {
            let failure = probe_cached(&ready, &check, || {
                Ok((std::process::Command::new(program), receipt))
            })
            .unwrap_err();
            assert_eq!(failure.code, "workspace_sandbox_unavailable");
            assert!(ready.get().is_none());
        }

        let (reader, writer) = pipe2(OFlag::O_CLOEXEC | OFlag::O_NONBLOCK).unwrap();
        std::fs::File::from(writer)
            .write_all(&[BashReceipt::MARKER])
            .unwrap();
        probe_cached(&ready, &check, || {
            Ok((
                std::process::Command::new("/usr/bin/true"),
                Some(BashReceipt(reader.into())),
            ))
        })
        .unwrap();
        assert!(ready.get().is_some());
        probe_cached(&ready, &check, || panic!("successful probe must be reused")).unwrap();
    }
}

pub(super) fn prepare_scope(
    inner: &Inner,
    scope: Scope,
    cwd: &DirectoryTarget,
    allow_network: bool,
    cancel: &CancellationToken,
    deadline: std::time::Instant,
) -> Result<Scope, ToolError> {
    let _permit = scan_permit()?;
    let end = std::time::Instant::now() + SCAN_LIMIT;
    let check = || {
        check_start(cancel, Some(deadline))?;
        check_scan_budget(end)
    };
    // Discover both kinds of access in one traversal. Only the returned scope
    // is sealed in the plan and rechecked at launch.
    let plan = inner.verify_sandbox_scope(
        scope.discovery(allow_network),
        &cwd.resolved,
        cwd.id,
        allow_network,
        &check,
    )?;
    let scope = scope.with_grants(&plan.workspace);
    // Permit planning tests to cover both launcher outcomes without changing
    // the production launcher or bypassing the actual path-scope checks.
    #[cfg(test)]
    if let Some(ready) = inner.sandbox_probe_ready {
        return if ready {
            Ok(scope)
        } else {
            Err(err("workspace_sandbox_unavailable"))
        };
    }
    probe(scope, &check)?;
    Ok(scope)
}

pub(in crate::tools::backend) async fn prepare_launch(
    inner: &Arc<Inner>,
    script: &Script,
    scope: Scope,
    cancel: &CancellationToken,
    deadline: Instant,
    revoked: Option<Arc<AtomicBool>>,
) -> Result<Launch, ToolError> {
    let permit = scan_permit()?;
    let end = (Instant::now() + SCAN_LIMIT).min(deadline);
    let scan_cancel = cancel.child_token();
    let _cancel_worker = scan_cancel.clone().drop_guard();
    let worker_inner = inner.clone();
    let cwd = script.cwd.resolved.clone();
    let cwd_id = script.cwd.id;
    let allow_network = script.allow_network;
    let worker = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        worker_inner.verify_sandbox_scope(scope, &cwd, cwd_id, allow_network, &|| {
            check_command_start(&scan_cancel, deadline, revoked.as_deref())?;
            check_scan_budget(end.into_std())
        })
    });
    let mut mounts = tokio::select! { biased;
        _ = cancel.cancelled() => Err(err("cancelled")),
        _ = tokio::time::sleep_until(end) => Err(err(if end == deadline {
            "timeout"
        } else {
            "workspace_sandbox_scan_timeout"
        })),
        result = worker => result.map_err(|_| err("workspace_sandbox_scan_failed"))?,
    }?;
    let mut cmd = if let Some(cmd) = mounts.masked_host.take() {
        cmd
    } else {
        let host_home = host_home_env();
        let host_path = std::env::var_os("PATH");
        // Mask the workspace root and any PA protected paths inside host `$HOME`
        // (or `/usr`, `/opt`) so workspace scopes (`ReadOnlyView`,
        // `WorkingDirectory`, `RuntimeOnly`) cannot be bypassed via the RO host
        // toolchain bind.
        let mut extra_masks = vec![inner.root_path.clone()];
        // Drop the protection lock before performing host filesystem lookups in `live()`.
        let registered = inner
            .protection()
            .map(|guard| guard.snapshot())
            .unwrap_or_default();
        for entry in &registered {
            for path in entry.paths() {
                extra_masks.push(path.to_path_buf());
            }
            if let Ok(Some(live)) = entry.live() {
                extra_masks.push(live);
            }
        }
        // This command owns the very handles that passed the final scan.
        base_with_host_env(
            host_home.as_deref(),
            host_path.as_deref(),
            &extra_masks,
            script.allow_network,
        )?
    };
    let bash_receipt = prepare_bash_receipt(&mut cmd, scope)?;
    inner.configure_sandbox_command(&mut cmd, script, scope, mounts)?;
    Ok(Launch {
        command: Command::from(cmd),
        bash_receipt,
    })
}

fn prepare_bash_receipt(
    cmd: &mut std::process::Command,
    scope: Scope,
) -> Result<Option<BashReceipt>, ToolError> {
    if !scope.bash() {
        return Ok(None);
    }
    let (reader, writer) = pipe2(OFlag::O_CLOEXEC | OFlag::O_NONBLOCK)
        .map_err(|_| err("workspace_sandbox_unavailable"))?;
    configure_bash_receipt(cmd, scope, writer.into())?;
    Ok(Some(BashReceipt(reader.into())))
}

fn configure_bash_receipt(
    cmd: &mut std::process::Command,
    scope: Scope,
    writer: std::fs::File,
) -> Result<(), ToolError> {
    // Under `--bind / /`, `/` may not be writable by an unprivileged user;
    // `/dev` is always a fresh user-owned tmpfs mounted by `--dev /dev`.
    let startup_path = if scope == Scope::BashMaskedHost {
        "/dev/.pa-bash-startup"
    } else {
        "/.pa-bash-startup"
    };
    let fd = writer.as_raw_fd();
    let mut startup = std::fs::File::from(
        memfd_create(c"pa-bash-startup", MFdFlags::MFD_CLOEXEC)
            .map_err(|_| err("workspace_sandbox_unavailable"))?,
    );
    // Noninteractive Bash reads BASH_ENV for both -c and -lc before executing
    // the unchanged command string. The file comes from us, not the view or
    // an ambient environment, and this namespace does not mount host profiles.
    // Drop the startup setting and the write descriptor before user code. A
    // missing write end cannot manufacture a receipt or pollute script stderr.
    write!(
        startup,
        "builtin unset -v BASH_ENV\nbuiltin printf '%s' '{}' 2>/dev/null >&{fd}\nexec {fd}>&-\n",
        char::from(BashReceipt::MARKER),
    )
    .and_then(|()| startup.rewind())
    .map_err(|_| err("workspace_sandbox_unavailable"))?;
    cmd.arg("--ro-bind-data")
        .arg(startup.as_raw_fd().to_string())
        .args([startup_path, "--setenv", "BASH_ENV", startup_path]);
    crate::sandbox_launch_fds::pass_to_bwrap(cmd, vec![startup, writer]);
    Ok(())
}

#[derive(Default)]
pub(super) struct MountPlan {
    workspace: Mounts,
    masked_host: Option<std::process::Command>,
}

impl Inner {
    pub(in crate::tools::backend) fn verify_sandbox_protected_paths(
        &self,
    ) -> Result<(), ToolError> {
        let end = std::time::Instant::now() + SCAN_LIMIT;
        self.verify_sandbox_protected_paths_for(Some(&self.root_path), None, false, &|| {
            check_scan_budget(end)
        })
    }

    fn verify_sandbox_protected_paths_for(
        &self,
        mounted: Option<&Path>,
        mut excluded: Option<&mut BTreeSet<OsString>>,
        allow_network: bool,
        check: &impl Fn() -> Result<(), ToolError>,
    ) -> Result<(), ToolError> {
        let resolv_canon = if allow_network {
            std::fs::canonicalize("/etc/resolv.conf").ok()
        } else {
            None
        };
        // Snapshot only registrations. Do not hold the write/admission lock
        // across path lookup on the host filesystem.
        let registered = self.protection()?.snapshot();
        for entry in &registered {
            check()?;
            let live = entry.live()?;
            for path in entry.paths().chain(live.as_deref()) {
                if let Some(root) = mounted
                    && overlaps(path, root)
                    && !excluded
                        .as_deref_mut()
                        .is_some_and(|names| exclude_child(path, root, names))
                {
                    return Err(err("workspace_sandbox_protected_workspace_overlap"));
                }
                // The readonly runtime tree must not expose protected files either.
                if overlaps(path, Path::new("/usr")) || overlaps(path, Path::new("/opt")) {
                    return Err(err("workspace_sandbox_protected_runtime_overlap"));
                }
                if allow_network
                    && (overlaps(path, Path::new("/etc/ssl"))
                        || overlaps(path, Path::new("/etc/ca-certificates"))
                        || overlaps(path, Path::new("/etc/pki"))
                        || resolv_canon
                            .as_deref()
                            .is_some_and(|resolv| overlaps(path, resolv)))
                {
                    return Err(err("workspace_sandbox_protected_runtime_overlap"));
                }
            }
        }
        Ok(())
    }

    fn verify_sandbox_scope(
        &self,
        scope: Scope,
        cwd: &Path,
        cwd_id: Identity,
        allow_network: bool,
        check: &impl Fn() -> Result<(), ToolError>,
    ) -> Result<MountPlan, ToolError> {
        check()?;
        let mut plan = MountPlan::default();
        if scope.is_masked_host() {
            let host_home = host_home_env();
            let host_path = std::env::var_os("PATH");
            let masked_home = resolve_masked_host_home(host_home.as_deref())?;
            let registered = self.protection()?.snapshot();
            let mut protected_masks = Vec::new();
            for entry in &registered {
                check()?;
                for path in entry.paths() {
                    protected_masks.push(path.to_path_buf());
                }
                if let Some(live) = entry.live()? {
                    protected_masks.push(live);
                }
            }
            let (applied_dirs, file_masks) =
                plan_masked_host_overlays(&masked_home, &protected_masks)?;
            let cmd = build_masked_host_command_from_plan(&MaskedHostPlan {
                masked_home,
                applied_dirs,
                file_masks,
                host_path,
            })?;
            self.check_handle_location(self.root.as_raw_fd(), Path::new("."))?;
            check()?;
            plan.masked_host = Some(cmd);
            return Ok(plan);
        }
        let view = scope == Scope::ReadOnlyView;
        let mounted_relative = scope.mounted_relative(cwd).map_err(err)?;
        let mounted = mounted_relative.map(|root| self.root_path.join(root));
        let root = mounted.as_deref();
        let mut excluded = BTreeSet::new();
        self.verify_sandbox_protected_paths_for(
            root,
            view.then_some(&mut excluded),
            allow_network,
            check,
        )?;
        plan.workspace = Workspace {
            root: &self.root,
            root_path: &self.root_path,
            verify: &|fd, expected, scan| {
                self.check_scanned_handle_location(fd, expected, scan)
                    .map_err(|e| e.code)
            },
        }
        .inspect(scope, cwd, cwd_id, excluded, &|| {
            check().map_err(|e| e.code)
        })
        .map_err(err)?;
        Ok(plan)
    }

    pub(super) fn configure_sandbox_command(
        &self,
        cmd: &mut std::process::Command,
        script: &Script,
        scope: Scope,
        mounts: MountPlan,
    ) -> Result<(), ToolError> {
        match scope {
            Scope::RuntimeOnly => {
                cmd.args(["--chdir", "/"]);
            }
            Scope::MaskedHost | Scope::BashMaskedHost => {
                let host_cwd = if script.cwd.resolved == Path::new(".") {
                    self.root_path.clone()
                } else {
                    self.root_path.join(&script.cwd.resolved)
                };
                cmd.arg("--chdir").arg(host_cwd);
            }
            _ => {
                if script.program_path == Path::new("/usr/bin/git") {
                    cmd.args(["--setenv", "GIT_OPTIONAL_LOCKS", "0"]);
                }
                mounts
                    .workspace
                    .bind(
                        cmd,
                        scope,
                        &self.root,
                        &script.cwd.dir,
                        &script.cwd.resolved,
                    )
                    .map_err(err)?;
            }
        }
        for (key, value) in &script.env {
            if !is_sandbox_reserved_env(key) {
                cmd.arg("--setenv").arg(key).arg(value);
            }
        }
        if let Some(scratch) = &script.scratch {
            pa_linux_sandbox::bind_scratch(cmd, scratch.path()?);
        }
        cmd.arg("--");
        #[cfg(test)]
        if scope.bash()
            && crate::sandbox_launch_fds::BASH_VIEW_MISSING_TARGET
                .try_with(|()| ())
                .is_ok()
        {
            cmd.arg(crate::sandbox_launch_fds::BASH_VIEW_MISSING_TARGET_PATH);
            return Ok(());
        }
        cmd.arg(&script.program_path).args(&script.args);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base_launch_uses_private_network_namespace() {
        if !available() {
            eprintln!("skipped: no verified local OS sandbox on this platform");
            return;
        }
        let host = std::fs::read_link("/proc/self/ns/net").unwrap();
        let output = base()
            .unwrap()
            // Mount proc only in the test to observe the namespace, with no network traffic.
            .args([
                "--proc",
                "/proc",
                "--",
                "/usr/bin/readlink",
                "/proc/self/ns/net",
            ])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let namespace = std::str::from_utf8(&output.stdout).unwrap().trim();
        assert!(namespace.starts_with("net:["), "{namespace}");
        assert_ne!(namespace, host.to_str().unwrap());
    }

    #[test]
    fn bash_03_receipt_requires_bash_and_closes_its_private_high_fd() {
        if !available() || !crate::sandbox_launch_fds::bwrap_advertises_read_only_fd_mounts() {
            eprintln!("Bubblewrap runtime or --ro-bind-fd unavailable: skipping receipt test");
            return;
        }
        // Parallel tests can free low descriptors between spawns. Hold each
        // low-numbered pipe until we actually own a double-digit writer.
        let mut reserved = Vec::new();
        for (program, flag) in [
            ("/usr/bin/true", ""),
            ("/usr/bin/false", ""),
            ("/usr/bin/bash", "-c"),
            ("/usr/bin/bash", "-lc"),
        ] {
            let (reader, writer) = loop {
                let pipe = pipe2(OFlag::O_CLOEXEC | OFlag::O_NONBLOCK).unwrap();
                if pipe.1.as_raw_fd() > 9 {
                    break pipe;
                }
                reserved.push(pipe);
            };
            let fd = writer.as_raw_fd();
            assert!(fd > 9);
            let mut runner = base().unwrap();
            configure_bash_receipt(&mut runner, Scope::BashWorkspace, writer.into()).unwrap();
            runner.args(["--", program]);
            if !flag.is_empty() {
                let login = if flag == "-lc" {
                    "shopt -q login_shell"
                } else {
                    "! shopt -q login_shell"
                };
                runner.arg(flag).arg(format!(
                    "[[ $? == 0 && $0 == /usr/bin/bash && $# == 0 && ! -v BASH_ENV ]] \
                     && ({login}) || exit 8; \
                     if (: >&{fd}) 2>/dev/null; then exit 9; fi; \
                     printf user-stdout; printf user-stderr >&2; exit 7"
                ));
            }
            let output = runner.stdin(Stdio::null()).output().unwrap();
            let confirmed = BashReceipt(reader.into()).confirmed();
            if flag.is_empty() {
                assert!(!confirmed, "{program} is only a launcher substitute");
                assert_eq!(
                    output.status.code(),
                    Some(i32::from(program.ends_with("false")))
                );
                assert!(output.stdout.is_empty());
                assert!(output.stderr.is_empty());
            } else {
                assert!(confirmed, "{flag}: {output:?}");
                assert_eq!(output.status.code(), Some(7), "{flag}: {output:?}");
                assert_eq!(output.stdout, b"user-stdout");
                assert_eq!(output.stderr, b"user-stderr");
            }
        }
    }

    #[test]
    fn runtime_candidates_match_the_mounted_system_and_opt_trees() {
        assert!(program_in_ro_runtime(Path::new("/usr/bin/true"), None));
        assert!(program_in_ro_runtime(
            Path::new("/usr/aarch64-linux-gnu/bin/ld"),
            None
        ));
        assert!(!program_in_ro_runtime(
            Path::new("/usr/project/bin/tool"),
            Some(Path::new("/usr/project"))
        ));
        if std::fs::canonicalize("/opt").as_deref().ok() == Some(Path::new("/opt")) {
            assert!(program_in_ro_runtime(Path::new("/opt/bin/tool"), None));
            assert!(!program_in_ro_runtime(
                Path::new("/opt/bin/tool"),
                Some(Path::new("/opt/bin"))
            ));
        }
    }

    #[test]
    fn host_home_exposes_user_toolchains_ro_and_blocks_sensitive_blacklist() {
        use std::os::unix::fs::PermissionsExt;
        if !available() {
            eprintln!("skipped: no verified local OS sandbox on this platform");
            return;
        }
        let fake_home = tempfile::tempdir().unwrap();
        let home = fake_home.path();
        std::fs::create_dir_all(home.join(".local/bin")).unwrap();
        let fake_xmake = home.join(".local/bin/demo-user-tool");
        std::fs::write(
            &fake_xmake,
            "#!/bin/sh
echo user-tool-ok
",
        )
        .unwrap();
        std::fs::set_permissions(&fake_xmake, std::fs::Permissions::from_mode(0o755)).unwrap();

        std::fs::create_dir_all(home.join(".ssh")).unwrap();
        std::fs::write(home.join(".ssh/id_rsa"), "PRIVATE-KEY").unwrap();
        std::fs::create_dir_all(home.join(".aws")).unwrap();
        std::fs::write(home.join(".aws/credentials"), "AWS-SECRET").unwrap();
        std::fs::create_dir_all(home.join(".cargo/bin")).unwrap();
        std::fs::write(home.join(".cargo/config.toml"), "CARGO-CFG").unwrap();
        std::fs::write(home.join(".cargo/credentials.toml"), "CARGO-TOKEN").unwrap();
        std::fs::write(home.join(".netrc"), "NETRC-PASS").unwrap();
        std::fs::create_dir_all(home.join(".docker")).unwrap();
        std::fs::write(home.join(".docker/config.json"), "DOCKER-AUTH").unwrap();
        let ws = home.join("workspace-inside-home");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("secret-in-ws.txt"), "WS-DATA").unwrap();
        let pa_data = home.join("custom-pa-data");
        std::fs::create_dir_all(&pa_data).unwrap();
        std::fs::write(pa_data.join("state.db"), "PA-STATE").unwrap();

        let script = format!(
            r#"
set -euo pipefail
[[ "$HOME" == /tmp/home ]]
touch "$HOME/writable-ok"
[[ "$(demo-user-tool)" == "user-tool-ok" ]]
if (touch "{home}/should-be-ro" 2>/dev/null); then exit 11; fi
[[ -z "$(ls -A "{home}/.ssh")" ]]
[[ -z "$(ls -A "{home}/.aws")" ]]
[[ -z "$(ls -A "{home}/.docker")" ]]
[[ ! -s "{home}/.netrc" ]]
[[ "$CARGO_HOME" == "{home}/.cargo" ]]
[[ "$(cat "{home}/.cargo/config.toml")" == "CARGO-CFG" ]]
[[ ! -s "{home}/.cargo/credentials.toml" ]]
[[ -z "$(ls -A "{ws}")" ]]
[[ -z "$(ls -A "{pa_data}")" ]]
echo ALL_OK
"#,
            home = home.display(),
            ws = ws.display(),
            pa_data = pa_data.display(),
        );
        let output = base_with_host_env(
            Some(home),
            Some(OsStr::new("/usr/bin:/bin")),
            &[ws.clone(), pa_data.clone()],
            false,
        )
        .unwrap()
        .args(["--", "/usr/bin/bash", "-c", &script])
        .stdin(Stdio::null())
        .output()
        .unwrap();
        assert!(
            output.status.success(),
            "stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains("ALL_OK"));
    }

    #[test]
    fn symlinked_home_and_symlinked_sensitive_entries_never_crash_or_bypass_masks() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        if !available() {
            eprintln!("skipped: no verified local OS sandbox on this platform");
            return;
        }
        let sandbox_tmp = tempfile::tempdir().unwrap();
        let real_home = sandbox_tmp.path().join("real-home");
        let link_home = sandbox_tmp.path().join("link-home");
        let outside = sandbox_tmp.path().join("outside-cargo");
        std::fs::create_dir_all(real_home.join(".local/bin")).unwrap();
        std::fs::create_dir_all(real_home.join("dotfiles/docker")).unwrap();
        std::fs::write(
            real_home.join("dotfiles/docker/config.json"),
            "DOCKER-SECRET",
        )
        .unwrap();
        std::fs::create_dir_all(real_home.join(".local/state/progressive-agent")).unwrap();
        std::fs::write(
            real_home.join(".local/state/progressive-agent/pa.db"),
            "PA-DB",
        )
        .unwrap();
        std::fs::create_dir_all(real_home.join(".progressive-agent")).unwrap();
        std::fs::write(real_home.join(".progressive-agent/pa.db"), "LOCAL-PA").unwrap();
        std::fs::create_dir_all(real_home.join(".progressive-agent-server/helper")).unwrap();
        std::fs::write(
            real_home.join(".progressive-agent-server/helper/token"),
            "REMOTE-PA",
        )
        .unwrap();
        let ws = real_home.join("repo");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("ws-secret.txt"), "WS-SECRET").unwrap();
        let tool = real_home.join(".local/bin/sym-tool");
        std::fs::write(&tool, "#!/bin/sh\necho sym-tool-ok\n").unwrap();
        std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();

        // Symlinked sensitive dir containing blacklisted child file (~/.docker/config.json)
        symlink(real_home.join("dotfiles/docker"), real_home.join(".docker")).unwrap();
        // External-symlink parent (~/.cargo -> outside) containing blacklisted file
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("credentials.toml"), "OUTSIDE-CARGO").unwrap();
        symlink(&outside, real_home.join(".cargo")).unwrap();
        // Symlinked $HOME itself
        symlink(&real_home, &link_home).unwrap();

        let script = format!(
            r#"
set -euo pipefail
[[ "$(sym-tool)" == "sym-tool-ok" ]]
[[ -z "$(ls -A "{link}/.docker")" ]]
[[ -z "$(ls -A "{real}/.local/state/progressive-agent")" ]]
[[ -z "$(ls -A "{link}/.progressive-agent")" ]]
[[ -z "$(ls -A "{link}/.progressive-agent-server")" ]]
[[ -z "$(ls -A "{link}/repo")" ]]
[[ ! -e "{link}/.cargo/credentials.toml" ]]
echo SYM_OK
"#,
            link = link_home.display(),
            real = real_home.display(),
        );
        let output = base_with_host_env(
            Some(&link_home),
            Some(OsStr::new("/usr/bin:/bin")),
            &[std::fs::canonicalize(&ws).unwrap()],
            false,
        )
        .unwrap()
        .args(["--", "/usr/bin/bash", "-c", &script])
        .stdin(Stdio::null())
        .output()
        .unwrap();
        assert!(
            output.status.success(),
            "stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains("SYM_OK"));

        // When workspace equals $HOME, host $HOME must not be mounted at all.
        let home_ws_script = format!(
            "[[ ! -e \"{}\" ]] && echo HOME_SUPPRESSED",
            real_home.display()
        );
        let output2 = base_with_host_env(
            Some(&link_home),
            Some(OsStr::new("/usr/bin:/bin")),
            &[std::fs::canonicalize(&real_home).unwrap()],
            false,
        )
        .unwrap()
        .args(["--", "/usr/bin/bash", "-c", &home_ws_script])
        .stdin(Stdio::null())
        .output()
        .unwrap();
        assert!(
            output2.status.success(),
            "stderr={}",
            String::from_utf8_lossy(&output2.stderr)
        );
        assert!(String::from_utf8_lossy(&output2.stdout).contains("HOME_SUPPRESSED"));
    }

    #[test]
    fn network_and_masked_host_escalations_preserve_sensitive_and_protected_masks() {
        use std::os::unix::fs::symlink;
        if !available() {
            eprintln!("skipped: no verified local OS sandbox on this platform");
            return;
        }
        let host_netns = std::fs::read_link("/proc/self/ns/net").unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let outside_ws = tmp.path().join("outside-writable");
        let outside_protected = tmp.path().join("outside-protected");
        let ws = home.join("workspace");
        std::fs::create_dir_all(home.join(".ssh")).unwrap();
        std::fs::write(home.join(".ssh/id_ed25519"), "SSH-SECRET").unwrap();
        std::fs::create_dir_all(home.join("dotfiles/docker")).unwrap();
        std::fs::write(home.join("dotfiles/docker/config.json"), "DOCKER-SECRET").unwrap();
        symlink(home.join("dotfiles/docker"), home.join(".docker")).unwrap();
        std::fs::write(home.join(".netrc"), "NETRC-SECRET").unwrap();
        std::fs::create_dir_all(home.join(".progressive-agent")).unwrap();
        std::fs::write(home.join(".progressive-agent/pa.db"), "PA-SECRET").unwrap();
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&outside_ws).unwrap();
        std::fs::create_dir_all(&outside_protected).unwrap();
        std::fs::write(outside_protected.join("token.txt"), "PROTECTED-SECRET").unwrap();

        // 1. Network escalation shares host netns while still masking sensitive dirs/files.
        let net_script = format!(
            r#"
set -euo pipefail
[[ "$(readlink /proc/self/ns/net)" == "{netns}" ]]
[[ -z "$(ls -A "{home}/.ssh")" ]]
[[ -z "$(ls -A "{home}/.docker")" ]]
[[ ! -s "{home}/.netrc" ]]
[[ -z "$(ls -A "{home}/.progressive-agent")" ]]
echo NET_OK
"#,
            netns = host_netns.display(),
            home = home.display(),
        );
        let net_out = base_with_host_env(
            Some(&home),
            Some(OsStr::new("/usr/bin:/bin")),
            &[ws.clone(), outside_protected.clone()],
            true,
        )
        .unwrap()
        .args(["--", "/usr/bin/bash", "-c", &net_script])
        .stdin(Stdio::null())
        .output()
        .unwrap();
        assert!(
            net_out.status.success(),
            "net stdout={} stderr={}",
            String::from_utf8_lossy(&net_out.stdout),
            String::from_utf8_lossy(&net_out.stderr)
        );
        assert!(String::from_utf8_lossy(&net_out.stdout).contains("NET_OK"));

        // 2. MaskedHost shares host netns and allows outside-workspace writes,
        // while keeping sensitive home dirs/files, symlinked sensitive dirs,
        // global Protection paths anywhere on `/`, and parent `/proc` masked.
        let parent_pid = std::process::id();
        let host_script = format!(
            r#"
set -euo pipefail
[[ "$(readlink /proc/self/ns/net)" == "{netns}" ]]
echo ok > "{outside_ws}/probe.txt"
[[ "$(cat "{outside_ws}/probe.txt")" == "ok" ]]
[[ -z "$(ls -A "{home}/.ssh")" ]]
[[ -z "$(ls -A "{home}/.docker")" ]]
[[ ! -s "{home}/.netrc" ]]
[[ -z "$(ls -A "{home}/.progressive-agent")" ]]
[[ -z "$(ls -A "{outside_protected}")" ]]
[[ ! -e "/proc/{parent_pid}/environ" ]]
echo MASKED_HOST_OK
"#,
            netns = host_netns.display(),
            outside_ws = outside_ws.display(),
            home = home.display(),
            outside_protected = outside_protected.display(),
            parent_pid = parent_pid,
        );
        let host_out = build_masked_host_command(
            Some(&home),
            Some(OsStr::new("/usr/bin:/bin")),
            std::slice::from_ref(&outside_protected),
        )
        .unwrap()
        .args(["--", "/usr/bin/bash", "-c", &host_script])
        .stdin(Stdio::null())
        .output()
        .unwrap();
        assert!(
            host_out.status.success(),
            "masked_host stdout={} stderr={}",
            String::from_utf8_lossy(&host_out.stdout),
            String::from_utf8_lossy(&host_out.stderr)
        );
        assert!(String::from_utf8_lossy(&host_out.stdout).contains("MASKED_HOST_OK"));

        // 3. BashMaskedHost emits a startup receipt via /dev/.pa-bash-startup and
        // treats a non-zero script exit cleanly (business failure, not unconfirmed).
        let mut bash_cmd = build_masked_host_command(
            Some(&home),
            Some(OsStr::new("/usr/bin:/bin")),
            std::slice::from_ref(&outside_protected),
        )
        .unwrap();
        let receipt = prepare_bash_receipt(&mut bash_cmd, Scope::BashMaskedHost)
            .unwrap()
            .expect("BashMaskedHost must attach startup receipt");
        let exit_out = bash_cmd
            .args(["--", "/usr/bin/bash", "-c", "echo RAN_BASH; exit 7"])
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert_eq!(exit_out.status.code(), Some(7));
        assert!(String::from_utf8_lossy(&exit_out.stdout).contains("RAN_BASH"));
        assert!(
            receipt.confirmed(),
            "BashMaskedHost receipt must confirm startup"
        );

        // 4. Mandatory Protection entries in unmasked writable parents fail closed
        // when missing, symlinked, or unmaskable.
        let masked_home = resolve_masked_host_home(Some(&home)).unwrap();
        let missing_leaf = tmp.path().join("missing_cred.key");
        assert_eq!(
            plan_masked_host_overlays(&masked_home, std::slice::from_ref(&missing_leaf))
                .unwrap_err()
                .code,
            "workspace_sandbox_protected_path_unavailable"
        );
        let cred_link = tmp.path().join("cred_symlink");
        std::os::unix::fs::symlink(outside_protected.join("token.txt"), &cred_link).unwrap();
        assert_eq!(
            plan_masked_host_overlays(&masked_home, std::slice::from_ref(&cred_link))
                .unwrap_err()
                .code,
            "workspace_sandbox_protected_path_unavailable"
        );
        // Missing reservation behind a symlinked ancestor (e.g. /home -> /var/home)
        // whose real data dir is already masked must succeed.
        let home_alias = tmp.path().join("home-alias");
        std::os::unix::fs::symlink(&home, &home_alias).unwrap();
        let retired_under_alias = home_alias.join(".progressive-agent/provider-keys/old.key");
        assert!(
            plan_masked_host_overlays(&masked_home, std::slice::from_ref(&retired_under_alias))
                .is_ok(),
            "missing reservation under masked dir via symlinked ancestor must be covered"
        );
        assert_eq!(
            resolve_masked_host_home(Some(Path::new("/dev")))
                .unwrap_err()
                .code,
            "workspace_sandbox_unavailable"
        );
    }
}
