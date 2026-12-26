#![forbid(unsafe_code)]
//! `bwrap`-sandboxed remote command execution and background job manager for `pa-helper`.
//!
//! Security boundary (ADR-094 #1):
//! - `bwrap` is a hard gate for all remote command and job execution.
//! - When `bwrap` is unavailable, every `proc.*` and `job.*` call fails closed
//!   with `code: "bwrap_required"` and never falls back to un-sandboxed exec.
//! - Every command runs with `canonical_root` bound ONLY to `/workspace`, cleared
//!   host environment, isolated namespaces, `--cap-drop ALL`, `--new-session`, and
//!   `--die-with-parent`.

use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    env, fs,
    io::Read,
    os::unix::{fs::PermissionsExt, process::ExitStatusExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use pa_plugin_protocol::{
    CONFLICT, NOT_FOUND, NOT_READY, RpcError,
    workspace::{
        DEFAULT_JOB_TIMEOUT_MS, JobCancelParams, JobCancelResult, JobReadParams, JobReadResult,
        JobStartParams, JobStartResult, MAX_JOB_TIMEOUT_MS, ProcCancelParams, ProcCancelResult,
        ProcExecParams, ProcExecResult, RemoteEffect,
    },
};
use uuid::Uuid;

use crate::fs_ops::{coded_error, normalize_rel_path, resolve_existing_confined};

const SANDBOX_WORKSPACE: &str = "/workspace";
const DEFAULT_EXEC_TIMEOUT_MS: u64 = 30_000;
const MIN_EXEC_TIMEOUT_MS: u64 = 100;
const MAX_EXEC_TIMEOUT_MS: u64 = 300_000;
const DEFAULT_MAX_OUTPUT_BYTES: usize = 128 * 1024;
const MIN_OUTPUT_BYTES: usize = 1024;
const MAX_OUTPUT_BYTES: usize = 256 * 1024;
const JOB_RING_CAPACITY: usize = 256 * 1024;
const DEFAULT_JOB_READ_BYTES: usize = 64 * 1024;
const MAX_JOBS: usize = 16;
const MAX_ARGS: usize = 256;
const MAX_ARG_BYTES: usize = 16 * 1024;
const MAX_ENV_VARS: usize = 64;
const MAX_ENV_VAL_BYTES: usize = 4096;
const POLL_INTERVAL: Duration = Duration::from_millis(15);

fn apply_usr_merge_mounts(cmd: &mut Command) {
    for (mount_path, usr_target) in [
        ("/bin", "usr/bin"),
        ("/lib", "usr/lib"),
        ("/lib64", "usr/lib64"),
        ("/lib32", "usr/lib32"),
        ("/sbin", "usr/sbin"),
    ] {
        let Ok(meta) = fs::symlink_metadata(mount_path) else {
            continue;
        };
        if meta.is_dir() {
            cmd.args(["--ro-bind", mount_path, mount_path]);
        } else if meta.file_type().is_symlink() {
            cmd.args(["--symlink", usr_target, mount_path]);
        }
    }
}

/// Locates an executable `bwrap` binary on `PATH` (falling back to `/usr/bin/bwrap`
/// for minimal non-login SSH environments) and probes whether it can create a
/// working namespace sandbox on this host. Returns the resolved binary path so
/// subsequent `Command::env_clear()` executions never rely on fallback PATH search.
pub fn probe_bwrap() -> Option<PathBuf> {
    let mut dirs: Vec<PathBuf> = env::var_os("PATH")
        .map(|raw| env::split_paths(&raw).collect())
        .unwrap_or_default();
    let usr_bin = PathBuf::from("/usr/bin");
    if !dirs.iter().any(|d| d == &usr_bin) {
        dirs.push(usr_bin);
    }
    for dir in dirs {
        let candidate = dir.join("bwrap");
        let Ok(meta) = fs::metadata(&candidate) else {
            continue;
        };
        if !meta.is_file() || (meta.permissions().mode() & 0o111) == 0 {
            continue;
        }
        match test_bwrap_binary(&candidate) {
            Ok(()) => return Some(candidate),
            Err(reason) => {
                eprintln!(
                    "pa-helper: bwrap sandbox self-check failed ({}): {}",
                    candidate.display(),
                    reason
                );
                // First executable `bwrap` failed: fail closed rather than silently searching further.
                return None;
            }
        }
    }
    None
}

fn test_bwrap_binary(bwrap_bin: &Path) -> Result<(), String> {
    let mut cmd = Command::new(bwrap_bin);
    cmd.args([
        "--unshare-user",
        "--unshare-pid",
        "--unshare-net",
        "--unshare-ipc",
        "--unshare-uts",
        "--cap-drop",
        "ALL",
        "--die-with-parent",
        "--new-session",
        "--clearenv",
        "--ro-bind",
        "/usr",
        "/usr",
    ]);
    apply_usr_merge_mounts(&mut cmd);
    cmd.args([
        "--dev", "/dev", "--proc", "/proc", "--tmpfs", "/tmp", "--", "/bin/sh", "-c", "true",
    ])
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::piped());
    match cmd.output() {
        Ok(out) if out.status.success() => Ok(()),
        Ok(out) => {
            let line = String::from_utf8_lossy(&out.stderr)
                .lines()
                .map(str::trim)
                .find(|l| !l.is_empty())
                .unwrap_or("non-zero exit")
                .chars()
                .take(200)
                .collect::<String>();
            Err(line)
        }
        Err(err) => Err(err.to_string()),
    }
}

fn bwrap_required_error() -> RpcError {
    coded_error(
        NOT_READY,
        "bwrap_required",
        "bubblewrap (bwrap) is unavailable on the remote host; remote command execution fails closed",
    )
}

fn valid_env_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    (1..=128).contains(&bytes.len())
        && (bytes[0].is_ascii_alphabetic() || bytes[0] == b'_')
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || *b == b'_')
}

fn validate_command_inputs(
    root_canon: &Path,
    program: &str,
    args: &[String],
    cwd: Option<&str>,
    env: &BTreeMap<String, String>,
) -> Result<String, RpcError> {
    if program.is_empty()
        || program.len() > 512
        || program.chars().any(char::is_control)
        || program.contains('\0')
    {
        return Err(RpcError::invalid_params("invalid program name"));
    }
    if args.len() > MAX_ARGS
        || args
            .iter()
            .any(|a| a.len() > MAX_ARG_BYTES || a.contains('\0'))
    {
        return Err(RpcError::invalid_params("invalid command arguments"));
    }
    if env.len() > MAX_ENV_VARS {
        return Err(RpcError::invalid_params("too many environment variables"));
    }
    for (k, v) in env {
        if !valid_env_name(k)
            || k.starts_with("LD_")
            || k == "GIT_CONFIG_NOSYSTEM"
            || v.len() > MAX_ENV_VAL_BYTES
            || v.contains('\0')
        {
            return Err(RpcError::invalid_params(format!(
                "invalid environment variable '{k}'"
            )));
        }
    }

    let (rel_cwd, _) = normalize_rel_path(cwd.unwrap_or(""), true)?;
    let cwd_canon = resolve_existing_confined(root_canon, &rel_cwd)?;
    if !cwd_canon.is_dir() {
        return Err(RpcError::invalid_params("cwd is not a directory"));
    }
    let canon_rel = cwd_canon
        .strip_prefix(root_canon)
        .map_err(|_| RpcError::invalid_params("cwd escapes workspace root"))?;
    let canon_str = canon_rel.to_string_lossy();
    let sandbox_cwd = if canon_str.is_empty() {
        SANDBOX_WORKSPACE.to_string()
    } else {
        format!("{SANDBOX_WORKSPACE}/{canon_str}")
    };
    Ok(sandbox_cwd)
}

struct BwrapSpec<'a> {
    bwrap_bin: &'a Path,
    root_canon: &'a Path,
    sandbox_cwd: &'a str,
    program: &'a str,
    args: &'a [String],
    env: &'a BTreeMap<String, String>,
    read_only: bool,
    allow_network: bool,
}

const SENSITIVE_HOME_DIRS: &[&str] = &[
    ".ssh",
    ".gnupg",
    ".aws",
    ".azure",
    ".kube",
    ".docker",
    ".gcloud",
    ".config/gcloud",
    ".config/gh",
    ".password-store",
    ".local/share/keyrings",
    ".local/share/kwalletd",
    ".local/share/kcookiejar",
    ".mozilla",
    ".config/google-chrome",
    ".config/chromium",
    ".config/BraveSoftware",
    ".config/microsoft-edge",
    ".local/share/app.progressiveagent.desktop",
    ".local/state/progressive-agent",
    ".progressive-agent",
    ".progressive-agent-server",
    ".progressive_agent",
];

/// Pragmatic blacklist of sensitive files under host `$HOME`.
const SENSITIVE_HOME_FILES: &[&str] = &[
    ".netrc",
    ".git-credentials",
    ".npmrc",
    ".pypirc",
    ".cargo/credentials",
    ".cargo/credentials.toml",
    ".gem/credentials",
    ".docker/config.json",
    ".bash_history",
    ".zsh_history",
    ".python_history",
    ".config/hub",
    ".config/gh/hosts.yml",
    ".env",
];

/// Standard user-level toolchain bin directories appended as PATH fallbacks
/// when PA is launched from a non-login environment (desktop/systemd).
const USER_BIN_FALLBACKS: &[&str] = &[
    ".local/bin",
    ".cargo/bin",
    "bin",
    "go/bin",
    ".bun/bin",
    ".deno/bin",
    ".pyenv/shims",
    ".pyenv/bin",
    ".volta/bin",
    ".local/share/mise/shims",
    ".xmake",
    ".asdf/shims",
    ".asdf/bin",
    ".rbenv/shims",
    ".rbenv/bin",
    "miniconda3/bin",
    "miniforge3/bin",
    "mambaforge/bin",
    "anaconda3/bin",
    ".npm-global/bin",
];

fn compare_version_names(a: &str, b: &str) -> std::cmp::Ordering {
    let parse = |s: &str| {
        s.trim_start_matches('v')
            .split(['.', '-', '_'])
            .map(|part| part.parse::<u64>().ok())
            .collect::<Vec<_>>()
    };
    parse(a).cmp(&parse(b)).then_with(|| a.cmp(b))
}

fn latest_versioned_bin(versions_dir: &Path, sub_rel: &str) -> Option<PathBuf> {
    let entries = std::fs::read_dir(versions_dir).ok()?;
    let mut names: Vec<String> = Vec::new();
    for entry in entries.take(64).flatten() {
        if let Some(name) = entry.file_name().to_str()
            && !name.starts_with('.')
            && versions_dir.join(name).join(sub_rel).is_dir()
        {
            names.push(name.to_owned());
        }
    }
    names.sort_by(|a, b| compare_version_names(a, b));
    names
        .pop()
        .map(|name| versions_dir.join(name).join(sub_rel))
}

fn discover_versioned_home_bins(home: &ResolvedHostHome) -> Vec<PathBuf> {
    let mut bins = Vec::new();
    let nvm_versions = home.raw.join(".nvm/versions/node");
    if nvm_versions.is_dir() {
        let mut pushed = false;
        if let Ok(raw_alias) = std::fs::read_to_string(home.raw.join(".nvm/alias/default")) {
            let alias = raw_alias.trim();
            if !alias.is_empty()
                && !alias.contains('/')
                && !alias.contains('\\')
                && !alias.contains("..")
            {
                let direct = nvm_versions.join(alias).join("bin");
                if direct.is_dir() {
                    bins.push(direct);
                    pushed = true;
                } else {
                    let prefix = if alias.starts_with('v') {
                        alias.to_owned()
                    } else {
                        format!("v{alias}")
                    };
                    if let Ok(entries) = std::fs::read_dir(&nvm_versions) {
                        let mut matched: Vec<String> = entries
                            .take(64)
                            .flatten()
                            .filter_map(|e| e.file_name().to_str().map(str::to_owned))
                            .filter(|name| {
                                (name == &prefix
                                    || name
                                        .strip_prefix(&prefix)
                                        .is_some_and(|r| r.starts_with('.')))
                                    && nvm_versions.join(name).join("bin").is_dir()
                            })
                            .collect();
                        matched.sort_by(|a, b| compare_version_names(a, b));
                        if let Some(best) = matched.pop() {
                            bins.push(nvm_versions.join(best).join("bin"));
                            pushed = true;
                        }
                    }
                }
            }
        }
        if !pushed && let Some(latest) = latest_versioned_bin(&nvm_versions, "bin") {
            bins.push(latest);
        }
    }
    for fnm_root_rel in [".fnm", ".local/share/fnm"] {
        let fnm_root = home.raw.join(fnm_root_rel);
        let default_bin = fnm_root.join("aliases/default/bin");
        if default_bin.is_dir() {
            bins.push(default_bin);
        } else if let Some(latest) =
            latest_versioned_bin(&fnm_root.join("node-versions"), "installation/bin")
        {
            bins.push(latest);
        }
    }
    let sdkman_candidates = home.raw.join(".sdkman/candidates");
    if let Ok(entries) = std::fs::read_dir(&sdkman_candidates) {
        let mut dirs: Vec<PathBuf> = entries
            .take(32)
            .flatten()
            .filter_map(|e| {
                let name = e.file_name();
                let name = name.to_str()?;
                if name.starts_with('.') {
                    return None;
                }
                let bin = sdkman_candidates.join(name).join("current/bin");
                bin.is_dir().then_some(bin)
            })
            .collect();
        dirs.sort();
        bins.extend(dirs);
    }
    bins
}

struct ResolvedHostHome {
    raw: PathBuf,
    canon: PathBuf,
}

fn is_disallowed_home_path(path: &Path) -> bool {
    !path.is_absolute()
        || path == Path::new("/")
        || path == Path::new("/tmp")
        || path == Path::new("/var")
        || path.starts_with("/tmp/home")
        || [
            "/usr",
            "/bin",
            "/sbin",
            "/lib",
            "/lib64",
            "/lib32",
            "/etc",
            "/dev",
            "/proc",
            "/sys",
            "/run",
            "/opt",
            "/workspace",
        ]
        .iter()
        .map(Path::new)
        .any(|sys| path.starts_with(sys))
}

fn usable_host_home(raw: Option<&Path>) -> Option<ResolvedHostHome> {
    let raw = raw?;
    if is_disallowed_home_path(raw) || !raw.is_dir() {
        return None;
    }
    let canon = std::fs::canonicalize(raw).ok()?;
    if is_disallowed_home_path(&canon) || !canon.is_dir() {
        return None;
    }
    Some(ResolvedHostHome {
        raw: raw.to_path_buf(),
        canon,
    })
}

fn canonicalize_masks(extra_masks: &[PathBuf]) -> Vec<PathBuf> {
    let mut masks = Vec::with_capacity(extra_masks.len());
    for mask in extra_masks {
        let canon = std::fs::canonicalize(mask).unwrap_or_else(|_| mask.clone());
        if !masks.contains(&canon) {
            masks.push(canon);
        }
    }
    masks
}

fn is_under_mounted_ro_root(path: &Path, ro_roots: &[PathBuf]) -> bool {
    ro_roots
        .iter()
        .any(|root| path != root && path.starts_with(root))
}

fn mount_ro_tree(cmd: &mut Command, raw: &Path, canon: &Path) {
    cmd.arg("--ro-bind").arg(canon).arg(canon);
    if raw != canon
        && !raw.starts_with(canon)
        && !raw
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        cmd.arg("--symlink").arg(canon).arg(raw);
    }
}

fn apply_ro_blacklist_and_masks(
    cmd: &mut Command,
    host_home: Option<&ResolvedHostHome>,
    canonical_masks: &[PathBuf],
    mount_opt: Option<&Path>,
) {
    let mut ro_roots: Vec<PathBuf> = Vec::new();
    if let Ok(usr_local) = std::fs::canonicalize("/usr/local")
        && usr_local.is_dir()
    {
        ro_roots.push(usr_local);
    }
    if let Some(opt_canon) = mount_opt {
        mount_ro_tree(cmd, Path::new("/opt"), opt_canon);
        ro_roots.push(opt_canon.to_path_buf());
    }
    if let Some(home) = host_home {
        mount_ro_tree(cmd, &home.raw, &home.canon);
        ro_roots.push(home.canon.clone());
    }

    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(home) = host_home {
        for rel in SENSITIVE_HOME_DIRS {
            candidates.push(home.canon.join(rel));
        }
        for rel in SENSITIVE_HOME_FILES {
            candidates.push(home.canon.join(rel));
        }
    }
    candidates.extend(canonical_masks.iter().cloned());

    // Canonicalize every candidate against canonical mounted RO roots so
    // symlinked sensitive directories (e.g. ~/.docker -> ~/dotfiles/docker) and
    // external-symlink parents (e.g. ~/.cargo -> /data/cargo) never emit
    // invalid child mounts or bypass workspace/protected-path masking.
    let mut dir_masks: Vec<PathBuf> = Vec::new();
    let mut file_masks: Vec<PathBuf> = Vec::new();
    for candidate in candidates {
        let Ok(canon) = std::fs::canonicalize(&candidate) else {
            continue;
        };
        if !is_under_mounted_ro_root(&canon, &ro_roots) {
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

    // Mask shallowest directories first so children inside an already-masked
    // empty read-only tmpfs are skipped cleanly instead of hitting EROFS.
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
        cmd.arg("--tmpfs").arg(&dir).arg("--remount-ro").arg(&dir);
        applied_dirs.push(dir);
    }

    file_masks.sort();
    file_masks.dedup();
    for file in file_masks {
        if applied_dirs.iter().any(|parent| file.starts_with(parent)) {
            continue;
        }
        cmd.arg("--ro-bind").arg("/dev/null").arg(&file);
    }
}

fn build_sandbox_path(
    host_home: Option<&ResolvedHostHome>,
    host_path: Option<&std::ffi::OsStr>,
    canonical_masks: &[PathBuf],
    mount_opt: Option<&Path>,
) -> String {
    let sensitive_dir_canons: Vec<PathBuf> = host_home
        .into_iter()
        .flat_map(|home| {
            SENSITIVE_HOME_DIRS
                .iter()
                .filter_map(move |rel| std::fs::canonicalize(home.canon.join(rel)).ok())
        })
        .collect();
    let mut entries: Vec<String> = Vec::new();
    let mut push_if_valid = |dir: &Path| {
        if !dir.is_absolute() || !dir.is_dir() {
            return;
        }
        let Some(text) = dir.to_str() else {
            return;
        };
        if text.is_empty() || text.contains(':') || text.contains('\0') {
            return;
        }
        let Ok(canon) = std::fs::canonicalize(dir) else {
            return;
        };
        let mounted = dir.starts_with("/usr")
            || dir == Path::new("/bin")
            || dir == Path::new("/sbin")
            || mount_opt.is_some_and(|opt| dir.starts_with("/opt") || canon.starts_with(opt))
            || host_home.is_some_and(|home| {
                dir.starts_with(&home.raw)
                    || dir.starts_with(&home.canon)
                    || canon.starts_with(&home.canon)
            });
        if !mounted {
            return;
        }
        if canonical_masks.iter().any(|mask| canon.starts_with(mask)) {
            return;
        }
        if sensitive_dir_canons
            .iter()
            .any(|sens| canon.starts_with(sens))
        {
            return;
        }
        if !entries.iter().any(|existing| existing == text) {
            entries.push(text.to_owned());
        }
    };

    // Keep user and /opt toolchains ahead of system /usr/local/bin:/usr/bin:/bin
    // so user-level installs (e.g. ~/.local/bin/xmake) shadow older distro copies
    // even when PA was started from a minimal non-login PATH.
    if let Some(raw_path) = host_path {
        for dir in std::env::split_paths(raw_path) {
            if !matches!(dir.to_str(), Some("/usr/local/bin" | "/usr/bin" | "/bin")) {
                push_if_valid(&dir);
            }
        }
    }
    if let Some(home) = host_home {
        for rel in USER_BIN_FALLBACKS {
            push_if_valid(&home.raw.join(rel));
        }
        for dir in discover_versioned_home_bins(home) {
            push_if_valid(&dir);
        }
    }
    for base_bin in ["/usr/local/bin", "/usr/bin", "/bin"] {
        if !entries.iter().any(|e| e == base_bin) {
            entries.push(base_bin.into());
        }
    }
    entries.join(":")
}

fn build_bwrap_command(spec: BwrapSpec<'_>) -> Command {
    let host_home = std::env::var_os("HOME").map(PathBuf::from);
    let host_path = std::env::var_os("PATH");
    build_bwrap_command_with_host_env(spec, host_home.as_deref(), host_path.as_deref())
}

fn build_bwrap_command_with_host_env(
    spec: BwrapSpec<'_>,
    raw_home: Option<&Path>,
    host_path: Option<&std::ffi::OsStr>,
) -> Command {
    let BwrapSpec {
        bwrap_bin,
        root_canon,
        sandbox_cwd,
        program,
        args,
        env,
        read_only,
        allow_network,
    } = spec;
    let canonical_masks = canonicalize_masks(&[root_canon.to_path_buf()]);
    let host_home = usable_host_home(raw_home)
        .filter(|home| !canonical_masks.iter().any(|m| home.canon.starts_with(m)));
    let mount_opt = std::fs::canonicalize("/opt")
        .ok()
        .filter(|opt| opt.is_dir() && !canonical_masks.iter().any(|m| opt.starts_with(m)));
    let sandbox_path = build_sandbox_path(
        host_home.as_ref(),
        host_path,
        &canonical_masks,
        mount_opt.as_deref(),
    );
    let mut cmd = Command::new(bwrap_bin);
    cmd.env_clear().args([
        "--unshare-user",
        "--unshare-pid",
        "--unshare-ipc",
        "--unshare-uts",
        "--cap-drop",
        "ALL",
        "--die-with-parent",
        "--new-session",
        "--clearenv",
    ]);
    if !allow_network {
        cmd.arg("--unshare-net");
    }
    cmd.args(["--ro-bind", "/usr", "/usr"]);
    apply_usr_merge_mounts(&mut cmd);
    cmd.args([
        "--ro-bind-try",
        "/etc/alternatives",
        "/etc/alternatives",
        "--ro-bind-try",
        "/etc/ld.so.cache",
        "/etc/ld.so.cache",
        "--ro-bind-try",
        "/etc/ld.so.conf",
        "/etc/ld.so.conf",
        "--ro-bind-try",
        "/etc/ld.so.conf.d",
        "/etc/ld.so.conf.d",
        "--dev",
        "/dev",
        "--proc",
        "/proc",
        "--tmpfs",
        "/tmp",
        "--dir",
        "/tmp/home",
    ]);
    apply_ro_blacklist_and_masks(
        &mut cmd,
        host_home.as_ref(),
        &canonical_masks,
        mount_opt.as_deref(),
    );
    if allow_network {
        // Resolve /etc/resolv.conf symlinks (e.g. systemd-resolved under /run)
        // so DNS works without exposing /run inside the sandbox.
        if let Ok(canon) = std::fs::canonicalize("/etc/resolv.conf")
            && canon.is_file()
        {
            cmd.arg("--ro-bind-try").arg(canon).arg("/etc/resolv.conf");
        }
        cmd.args([
            "--ro-bind-try",
            "/etc/hosts",
            "/etc/hosts",
            "--ro-bind-try",
            "/etc/nsswitch.conf",
            "/etc/nsswitch.conf",
            "--ro-bind-try",
            "/etc/ssl",
            "/etc/ssl",
            "--ro-bind-try",
            "/etc/ca-certificates",
            "/etc/ca-certificates",
            "--ro-bind-try",
            "/etc/pki",
            "/etc/pki",
        ]);
    }
    cmd.arg(if read_only { "--ro-bind" } else { "--bind" })
        .arg(root_canon)
        .arg(SANDBOX_WORKSPACE)
        .arg("--chdir")
        .arg(sandbox_cwd)
        .arg("--setenv")
        .arg("PATH")
        .arg(&sandbox_path)
        .args([
            "--setenv",
            "HOME",
            "/tmp/home",
            "--setenv",
            "TMPDIR",
            "/tmp",
            "--setenv",
            "LANG",
            "C.UTF-8",
            "--setenv",
            "GIT_CONFIG_NOSYSTEM",
            "1",
        ]);
    if let Some(home) = host_home.as_ref() {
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
                && !canonical_masks.iter().any(|m| canon_dir.starts_with(m))
            {
                cmd.arg("--setenv").arg(env_name).arg(&canon_dir);
            }
        }
    }
    for (k, v) in env {
        cmd.arg("--setenv").arg(k).arg(v);
    }
    cmd.arg("--").arg(program).args(args);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    cmd
}

struct BoundedRing {
    buf: VecDeque<u8>,
    capacity: usize,
    base_offset: u64,
    total_written: u64,
}

impl BoundedRing {
    fn new(capacity: usize) -> Self {
        Self {
            buf: VecDeque::with_capacity(capacity.min(16 * 1024)),
            capacity,
            base_offset: 0,
            total_written: 0,
        }
    }

    fn push(&mut self, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        if data.len() >= self.capacity {
            let keep = &data[data.len() - self.capacity..];
            self.buf.clear();
            self.buf.extend(keep);
            self.total_written = self.total_written.saturating_add(data.len() as u64);
            self.base_offset = self.total_written.saturating_sub(self.buf.len() as u64);
            return;
        }
        let overflow = (self.buf.len() + data.len()).saturating_sub(self.capacity);
        if overflow > 0 {
            self.buf.drain(..overflow);
            self.base_offset = self.base_offset.saturating_add(overflow as u64);
        }
        self.buf.extend(data);
        self.total_written = self.total_written.saturating_add(data.len() as u64);
    }

    fn read_from(
        &self,
        requested_offset: u64,
        max_bytes: usize,
    ) -> (u64, u64, bool, Vec<u8>, bool) {
        let lossy = requested_offset < self.base_offset;
        let effective = requested_offset
            .max(self.base_offset)
            .min(self.total_written);
        let start_idx = (effective - self.base_offset) as usize;
        let avail = self.buf.len().saturating_sub(start_idx);
        let take = avail.min(max_bytes);
        let out: Vec<u8> = self
            .buf
            .iter()
            .skip(start_idx)
            .take(take)
            .copied()
            .collect();
        let next = effective.saturating_add(out.len() as u64);
        let has_more = next < self.total_written;
        (effective, next, lossy, out, has_more)
    }
}

struct JobEntry {
    ring: BoundedRing,
    state: String,
    reason: Option<String>,
    exit_code: Option<i32>,
    signal: Option<i32>,
    finished_at: Option<Instant>,
}

struct JobRecord {
    cancel: Arc<AtomicBool>,
    inner: Arc<Mutex<JobEntry>>,
}

pub struct ProcManager {
    bwrap_bin: Option<PathBuf>,
    active_execs: Mutex<HashMap<String, Arc<AtomicBool>>>,
    jobs: Mutex<HashMap<String, JobRecord>>,
}

impl ProcManager {
    pub fn new(bwrap_bin: Option<PathBuf>) -> Self {
        Self {
            bwrap_bin,
            active_execs: Mutex::new(HashMap::new()),
            jobs: Mutex::new(HashMap::new()),
        }
    }

    fn require_bwrap(&self) -> Result<&Path, RpcError> {
        self.bwrap_bin.as_deref().ok_or_else(bwrap_required_error)
    }

    pub fn shutdown(&self) {
        if let Ok(execs) = self.active_execs.lock() {
            for flag in execs.values() {
                flag.store(true, Ordering::Release);
            }
        }
        if let Ok(jobs) = self.jobs.lock() {
            for rec in jobs.values() {
                rec.cancel.store(true, Ordering::Release);
            }
        }
        // Brief grace window so reaper threads call child.kill() + child.wait().
        thread::sleep(Duration::from_millis(50));
    }

    pub fn exec(
        &self,
        root_canon: &Path,
        params: ProcExecParams,
    ) -> Result<ProcExecResult, RpcError> {
        let bwrap_bin = self.require_bwrap()?;
        let sandbox_cwd = validate_command_inputs(
            root_canon,
            &params.program,
            &params.args,
            params.cwd.as_deref(),
            &params.env,
        )?;
        let exec_id = match params.exec_id {
            Some(id) => {
                let trimmed = id.trim();
                if trimmed.is_empty()
                    || trimmed.len() > 128
                    || trimmed.chars().any(char::is_control)
                {
                    return Err(RpcError::invalid_params("invalid exec_id"));
                }
                trimmed.to_string()
            }
            None => Uuid::new_v4().to_string(),
        };
        let timeout_ms = params
            .timeout_ms
            .unwrap_or(DEFAULT_EXEC_TIMEOUT_MS)
            .clamp(MIN_EXEC_TIMEOUT_MS, MAX_EXEC_TIMEOUT_MS);
        let max_out = params
            .max_output_bytes
            .unwrap_or(DEFAULT_MAX_OUTPUT_BYTES)
            .clamp(MIN_OUTPUT_BYTES, MAX_OUTPUT_BYTES);

        let cancel_flag = Arc::new(AtomicBool::new(false));
        {
            let mut guard = self
                .active_execs
                .lock()
                .map_err(|_| coded_error(NOT_READY, "lock_poisoned", "proc lock poisoned"))?;
            if guard.contains_key(&exec_id) {
                return Err(coded_error(
                    CONFLICT,
                    "duplicate_exec_id",
                    "an execution with this exec_id is already running",
                ));
            }
            guard.insert(exec_id.clone(), Arc::clone(&cancel_flag));
        }

        struct ExecCleanup<'a> {
            mgr: &'a ProcManager,
            exec_id: String,
        }
        impl Drop for ExecCleanup<'_> {
            fn drop(&mut self) {
                if let Ok(mut guard) = self.mgr.active_execs.lock() {
                    guard.remove(&self.exec_id);
                }
            }
        }
        let _cleanup = ExecCleanup {
            mgr: self,
            exec_id: exec_id.clone(),
        };

        let mut cmd = build_bwrap_command(BwrapSpec {
            bwrap_bin,
            root_canon,
            sandbox_cwd: &sandbox_cwd,
            program: &params.program,
            args: &params.args,
            env: &params.env,
            read_only: params.read_only,
            allow_network: params.allow_network,
        });
        let started = Instant::now();
        let mut child = cmd.spawn().map_err(|err| {
            coded_error(
                NOT_READY,
                "bwrap_spawn_failed",
                format!("failed to spawn sandboxed command: {}", err.kind()),
            )
        })?;

        let stdout_pipe = child.stdout.take();
        let stderr_pipe = child.stderr.take();
        let out_handle = thread::spawn(move || read_bounded_stream(stdout_pipe, max_out));
        let err_handle = thread::spawn(move || read_bounded_stream(stderr_pipe, max_out));

        let deadline = started + Duration::from_millis(timeout_ms);
        let mut timed_out = false;
        let mut cancelled = false;
        let status = loop {
            match child.try_wait() {
                Ok(Some(st)) => break Some(st),
                Ok(None) => {
                    if cancel_flag.load(Ordering::Acquire) {
                        cancelled = true;
                        let _ = child.kill();
                        break child.wait().ok();
                    }
                    if Instant::now() >= deadline {
                        timed_out = true;
                        let _ = child.kill();
                        break child.wait().ok();
                    }
                    thread::sleep(POLL_INTERVAL);
                }
                Err(_) => {
                    let _ = child.kill();
                    break child.wait().ok();
                }
            }
        };

        let (stdout_bytes, stdout_truncated) = out_handle.join().unwrap_or_default();
        let (stderr_bytes, stderr_truncated) = err_handle.join().unwrap_or_default();
        let duration_ms = started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;
        let exit_code = status.and_then(|s| s.code());
        let signal = status.and_then(|s| s.signal());
        let effect = if params.read_only {
            RemoteEffect::None
        } else {
            RemoteEffect::Applied
        };

        Ok(ProcExecResult {
            exec_id,
            exit_code,
            signal,
            timed_out,
            cancelled,
            stdout: String::from_utf8_lossy(&stdout_bytes).into_owned(),
            stderr: String::from_utf8_lossy(&stderr_bytes).into_owned(),
            stdout_truncated,
            stderr_truncated,
            duration_ms,
            sandbox: "bwrap".to_string(),
            effect,
        })
    }

    pub fn cancel_exec(&self, params: ProcCancelParams) -> Result<ProcCancelResult, RpcError> {
        let _ = self.require_bwrap()?;
        let guard = self
            .active_execs
            .lock()
            .map_err(|_| coded_error(NOT_READY, "lock_poisoned", "proc lock poisoned"))?;
        let cancelled = if let Some(flag) = guard.get(&params.exec_id) {
            flag.store(true, Ordering::Release);
            true
        } else {
            false
        };
        Ok(ProcCancelResult {
            exec_id: params.exec_id,
            cancelled,
        })
    }

    pub fn start_job(
        &self,
        root_canon: &Path,
        params: JobStartParams,
    ) -> Result<JobStartResult, RpcError> {
        let bwrap_bin = self.require_bwrap()?;
        let timeout_ms = params.timeout_ms.unwrap_or(DEFAULT_JOB_TIMEOUT_MS);
        if !(1..=MAX_JOB_TIMEOUT_MS).contains(&timeout_ms) {
            return Err(RpcError::invalid_params("invalid job timeout_ms"));
        }
        let sandbox_cwd = validate_command_inputs(
            root_canon,
            &params.program,
            &params.args,
            params.cwd.as_deref(),
            &params.env,
        )?;

        let job_id = Uuid::new_v4().to_string();
        {
            let mut guard = self
                .jobs
                .lock()
                .map_err(|_| coded_error(NOT_READY, "lock_poisoned", "job lock poisoned"))?;
            if guard.len() >= MAX_JOBS {
                // Evict the oldest finished job if capacity is reached.
                let oldest_finished = guard
                    .iter()
                    .filter_map(|(id, rec)| {
                        rec.inner
                            .lock()
                            .ok()
                            .and_then(|e| e.finished_at.map(|t| (id.clone(), t)))
                    })
                    .min_by_key(|(_, t)| *t)
                    .map(|(id, _)| id);
                if let Some(evict_id) = oldest_finished {
                    guard.remove(&evict_id);
                } else {
                    return Err(coded_error(
                        CONFLICT,
                        "job_limit_reached",
                        "maximum concurrent remote background jobs reached",
                    ));
                }
            }
        }

        let mut cmd = build_bwrap_command(BwrapSpec {
            bwrap_bin,
            root_canon,
            sandbox_cwd: &sandbox_cwd,
            program: &params.program,
            args: &params.args,
            env: &params.env,
            read_only: params.read_only,
            allow_network: params.allow_network,
        });
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        let mut child = cmd.spawn().map_err(|err| {
            coded_error(
                NOT_READY,
                "bwrap_spawn_failed",
                format!("failed to spawn sandboxed job: {}", err.kind()),
            )
        })?;

        let cancel = Arc::new(AtomicBool::new(false));
        let inner = Arc::new(Mutex::new(JobEntry {
            ring: BoundedRing::new(JOB_RING_CAPACITY),
            state: "running".to_string(),
            reason: None,
            exit_code: None,
            signal: None,
            finished_at: None,
        }));

        let stdout_pipe = child.stdout.take();
        let stderr_pipe = child.stderr.take();
        let out_inner = Arc::clone(&inner);
        let out_thread = thread::spawn(move || pump_pipe_to_ring(stdout_pipe, out_inner));
        let err_inner = Arc::clone(&inner);
        let err_thread = thread::spawn(move || pump_pipe_to_ring(stderr_pipe, err_inner));

        let wait_cancel = Arc::clone(&cancel);
        let wait_inner = Arc::clone(&inner);
        thread::spawn(move || {
            let (status, state, reason) = loop {
                let (state, reason) = match child.try_wait() {
                    Ok(Some(st)) => break (Some(st), "exited", None),
                    Ok(None) if wait_cancel.load(Ordering::Acquire) => ("cancelled", None),
                    Ok(None) => {
                        let remaining = deadline.saturating_duration_since(Instant::now());
                        if !remaining.is_zero() {
                            thread::sleep(POLL_INTERVAL.min(remaining));
                            continue;
                        }
                        ("failed", Some("timeout"))
                    }
                    Err(_) => ("failed", Some("wait_failed")),
                };
                // bwrap owns the PID namespace. Stop it, reap it, and drain
                // both output streams before publishing a terminal state.
                let _ = child.kill();
                break match child.wait() {
                    Ok(st) => (Some(st), state, reason),
                    Err(_) => (None, "failed", Some("wait_failed")),
                };
            };
            let _ = out_thread.join();
            let _ = err_thread.join();
            if let Ok(mut entry) = wait_inner.lock() {
                entry.exit_code = status.and_then(|s| s.code());
                entry.signal = status.and_then(|s| s.signal());
                entry.state = state.to_owned();
                entry.reason = reason.map(str::to_owned);
                entry.finished_at = Some(Instant::now());
            }
        });

        let mut guard = self
            .jobs
            .lock()
            .map_err(|_| coded_error(NOT_READY, "lock_poisoned", "job lock poisoned"))?;
        guard.insert(job_id.clone(), JobRecord { cancel, inner });

        Ok(JobStartResult {
            job_id,
            state: "running".to_string(),
            sandbox: "bwrap".to_string(),
            effect: if params.read_only {
                RemoteEffect::None
            } else {
                RemoteEffect::Applied
            },
        })
    }

    pub fn read_job(&self, params: JobReadParams) -> Result<JobReadResult, RpcError> {
        let _ = self.require_bwrap()?;
        let max_bytes = params
            .max_bytes
            .unwrap_or(DEFAULT_JOB_READ_BYTES)
            .clamp(1, MAX_OUTPUT_BYTES);
        let inner = {
            let guard = self
                .jobs
                .lock()
                .map_err(|_| coded_error(NOT_READY, "lock_poisoned", "job lock poisoned"))?;
            guard
                .get(&params.job_id)
                .map(|r| Arc::clone(&r.inner))
                .ok_or_else(|| {
                    coded_error(NOT_FOUND, "job_not_found", "background job not found")
                })?
        };
        let entry = inner
            .lock()
            .map_err(|_| coded_error(NOT_READY, "lock_poisoned", "job entry lock poisoned"))?;
        let (offset, mut next_offset, lossy, mut bytes, mut has_more) =
            entry.ring.read_from(params.offset, max_bytes);
        if has_more
            && let Err(err) = std::str::from_utf8(&bytes)
            && err.error_len().is_none()
            && err.valid_up_to() > 0
        {
            let valid = err.valid_up_to();
            bytes.truncate(valid);
            next_offset = offset.saturating_add(valid as u64);
            has_more = true;
        }
        Ok(JobReadResult {
            job_id: params.job_id,
            state: entry.state.clone(),
            reason: entry.reason.clone(),
            exit_code: entry.exit_code,
            signal: entry.signal,
            offset,
            next_offset,
            lossy,
            output: String::from_utf8_lossy(&bytes).into_owned(),
            has_more,
        })
    }

    pub fn cancel_job(&self, params: JobCancelParams) -> Result<JobCancelResult, RpcError> {
        let _ = self.require_bwrap()?;
        let (cancel, inner) = {
            let guard = self
                .jobs
                .lock()
                .map_err(|_| coded_error(NOT_READY, "lock_poisoned", "job lock poisoned"))?;
            let rec = guard.get(&params.job_id).ok_or_else(|| {
                coded_error(NOT_FOUND, "job_not_found", "background job not found")
            })?;
            (Arc::clone(&rec.cancel), Arc::clone(&rec.inner))
        };
        cancel.store(true, Ordering::Release);
        // Wait briefly for reaper to observe cancellation and update state.
        let deadline = Instant::now() + Duration::from_secs(2);
        let state = loop {
            let cur = inner
                .lock()
                .map(|e| e.state.clone())
                .unwrap_or_else(|_| "cancelled".to_string());
            if cur != "running" || Instant::now() >= deadline {
                break cur;
            }
            thread::sleep(POLL_INTERVAL);
        };
        Ok(JobCancelResult {
            job_id: params.job_id,
            cancelled: state == "cancelled",
            state,
        })
    }
}

fn read_bounded_stream<R: Read>(pipe: Option<R>, cap: usize) -> (Vec<u8>, bool) {
    let Some(mut reader) = pipe else {
        return (Vec::new(), false);
    };
    const MARKER_RESERVE: usize = 64;
    let use_head_tail = cap >= 256;
    let body_budget = cap.saturating_sub(MARKER_RESERVE);
    let head_cap = body_budget * 2 / 5;
    let tail_cap = body_budget.saturating_sub(head_cap);

    let mut raw = Vec::new();
    let mut head = Vec::new();
    let mut tail: VecDeque<u8> = VecDeque::new();
    let mut truncated = false;
    let mut total_bytes: u64 = 0;
    let mut chunk = [0u8; 4096];
    let push_tail = |tail: &mut VecDeque<u8>, slice: &[u8], limit: usize| {
        if limit == 0 || slice.is_empty() {
            return;
        }
        if slice.len() >= limit {
            tail.clear();
            tail.extend(slice[slice.len() - limit..].iter().copied());
        } else {
            let overflow = tail.len().saturating_add(slice.len()).saturating_sub(limit);
            if overflow > 0 {
                tail.drain(..overflow);
            }
            tail.extend(slice.iter().copied());
        }
    };
    while let Ok(n) = reader.read(&mut chunk) {
        if n == 0 {
            break;
        }
        total_bytes = total_bytes.saturating_add(n as u64);
        let data = &chunk[..n];
        if !truncated {
            let room = cap.saturating_sub(raw.len());
            if data.len() <= room {
                raw.extend_from_slice(data);
                continue;
            }
            truncated = true;
            if !use_head_tail {
                raw.extend_from_slice(&data[..room]);
                continue;
            }
            // Transition once on overflow: keep 40% head + 60% rolling tail.
            let initial_head_len = raw.len().min(head_cap);
            head.extend_from_slice(&raw[..initial_head_len]);
            let rest_of_raw = &raw[initial_head_len..];
            push_tail(&mut tail, rest_of_raw, tail_cap);
            raw.clear();
            raw.shrink_to_fit();
            let head_need = head_cap.saturating_sub(head.len());
            let from_data = data.len().min(head_need);
            head.extend_from_slice(&data[..from_data]);
            push_tail(&mut tail, &data[from_data..], tail_cap);
        } else if use_head_tail {
            push_tail(&mut tail, data, tail_cap);
        }
    }
    if !truncated || !use_head_tail {
        return (raw, truncated);
    }
    // Trim only a trailing incomplete multi-byte UTF-8 sequence split at the
    // end of `head`, preserving valid output even after earlier non-UTF-8 bytes.
    let trailing_cont = head
        .iter()
        .rev()
        .take(3)
        .take_while(|&&b| (b & 0b1100_0000) == 0b1000_0000)
        .count();
    let check_start = head.len().saturating_sub(trailing_cont + 1);
    if let Err(err) = std::str::from_utf8(&head[check_start..])
        && err.error_len().is_none()
    {
        head.truncate(check_start + err.valid_up_to());
    }
    let mut tail_vec: Vec<u8> = tail.into_iter().collect();
    let skip_cont = tail_vec
        .iter()
        .take(3)
        .take_while(|&&b| (b & 0b1100_0000) == 0b1000_0000)
        .count();
    if skip_cont > 0 {
        tail_vec.drain(..skip_cont);
    }
    let omitted = total_bytes.saturating_sub((head.len() + tail_vec.len()) as u64);
    let marker = format!("\n... [{omitted} bytes omitted] ...\n");
    let mut out = Vec::with_capacity(head.len() + marker.len() + tail_vec.len());
    out.extend_from_slice(&head);
    out.extend_from_slice(marker.as_bytes());
    out.extend_from_slice(&tail_vec);
    (out, true)
}

fn pump_pipe_to_ring<R: Read>(pipe: Option<R>, inner: Arc<Mutex<JobEntry>>) {
    let Some(mut reader) = pipe else {
        return;
    };
    let mut chunk = [0u8; 4096];
    while let Ok(n) = reader.read(&mut chunk) {
        if n == 0 {
            break;
        }
        if let Ok(mut entry) = inner.lock() {
            entry.ring.push(&chunk[..n]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bwrap_hard_gate_fails_closed_when_unavailable() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let mgr = ProcManager::new(None);

        let err = mgr
            .exec(
                &root,
                ProcExecParams {
                    exec_id: None,
                    program: "/bin/sh".into(),
                    args: vec!["-c".into(), "echo hi".into()],
                    cwd: None,
                    env: BTreeMap::new(),
                    timeout_ms: Some(5_000),
                    max_output_bytes: None,
                    read_only: false,
                    allow_network: false,
                },
            )
            .unwrap_err();
        assert_eq!(err.data.unwrap()["code"], "bwrap_required");

        let job_err = mgr
            .start_job(
                &root,
                JobStartParams {
                    program: "/bin/sh".into(),
                    args: vec!["-c".into(), "echo hi".into()],
                    cwd: None,
                    env: BTreeMap::new(),
                    timeout_ms: None,
                    read_only: false,
                    allow_network: false,
                },
            )
            .unwrap_err();
        assert_eq!(job_err.data.unwrap()["code"], "bwrap_required");
    }

    #[test]
    fn bwrap_exec_and_job_isolate_workspace_and_enforce_read_only_and_timeout() {
        let Some(bwrap_bin) = probe_bwrap() else {
            return;
        };
        let tmp = tempfile::tempdir().unwrap();
        // Use the host's /tmp, hidden by the private /tmp even when TMPDIR is in HOME.
        let outside = tempfile::tempdir_in("/tmp").unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        fs::write(outside.path().join("host_secret.txt"), "do-not-read").unwrap();
        fs::create_dir_all(root.join("sub")).unwrap();

        let mgr = ProcManager::new(Some(bwrap_bin));
        // 1. Exec confined to /workspace/sub cannot read outside host path or /etc/passwd.
        let outside_path = outside.path().join("host_secret.txt");
        let res = mgr
            .exec(
                &root,
                ProcExecParams {
                    exec_id: Some("e-iso".into()),
                    program: "/bin/sh".into(),
                    args: vec![
                        "-c".into(),
                        format!(
                            "pwd && echo ok > wrote.txt && (cat '{}' 2>&1 || echo BLOCKED)",
                            outside_path.display()
                        ),
                    ],
                    cwd: Some("sub".into()),
                    env: BTreeMap::from([("PA_MARKER".into(), "hello".into())]),
                    timeout_ms: Some(10_000),
                    max_output_bytes: None,
                    read_only: false,
                    allow_network: false,
                },
            )
            .unwrap();
        assert_eq!(res.exit_code, Some(0));
        assert!(res.stdout.contains("/workspace/sub"));
        assert!(res.stdout.contains("BLOCKED"));
        assert!(!res.stdout.contains("do-not-read"));
        assert_eq!(
            fs::read_to_string(root.join("sub/wrote.txt")).unwrap(),
            "ok\n"
        );

        // 2. Read-only mount forbids workspace writes.
        let ro = mgr
            .exec(
                &root,
                ProcExecParams {
                    exec_id: None,
                    program: "/bin/sh".into(),
                    args: vec!["-c".into(), "echo nope > ro_fail.txt".into()],
                    cwd: None,
                    env: BTreeMap::new(),
                    timeout_ms: Some(10_000),
                    max_output_bytes: None,
                    read_only: true,
                    allow_network: false,
                },
            )
            .unwrap();
        assert_ne!(ro.exit_code, Some(0));
        assert!(!root.join("ro_fail.txt").exists());

        // 3. Timeout kills bwrap cleanly.
        let to = mgr
            .exec(
                &root,
                ProcExecParams {
                    exec_id: None,
                    program: "/bin/sh".into(),
                    args: vec!["-c".into(), "sleep 10".into()],
                    cwd: None,
                    env: BTreeMap::new(),
                    timeout_ms: Some(150),
                    max_output_bytes: None,
                    read_only: true,
                    allow_network: false,
                },
            )
            .unwrap();
        assert!(to.timed_out);

        // 4. Background job start + incremental read + cancel.
        let started = mgr
            .start_job(
                &root,
                JobStartParams {
                    program: "/bin/sh".into(),
                    args: vec!["-c".into(), "echo line1; sleep 10".into()],
                    cwd: None,
                    env: BTreeMap::new(),
                    timeout_ms: Some(5_000),
                    read_only: true,
                    allow_network: false,
                },
            )
            .unwrap();
        thread::sleep(Duration::from_millis(120));
        let r1 = mgr
            .read_job(JobReadParams {
                job_id: started.job_id.clone(),
                offset: 0,
                max_bytes: None,
            })
            .unwrap();
        assert!(r1.output.contains("line1"));
        assert_eq!(r1.state, "running");

        let cancelled = mgr
            .cancel_job(JobCancelParams {
                job_id: started.job_id.clone(),
            })
            .unwrap();
        assert!(cancelled.cancelled);
        assert_eq!(cancelled.state, "cancelled");
        let result = read_finished_job(&mgr, &started.job_id);
        assert_eq!(result.state, "cancelled");
        assert_eq!(result.reason, None);
    }

    fn read_finished_job(mgr: &ProcManager, job_id: &str) -> JobReadResult {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let result = mgr
                .read_job(JobReadParams {
                    job_id: job_id.to_owned(),
                    offset: 0,
                    max_bytes: None,
                })
                .unwrap();
            if result.state != "running" {
                return result;
            }
            assert!(Instant::now() < deadline, "job still running: {result:?}");
            thread::sleep(POLL_INTERVAL);
        }
    }

    #[test]
    fn bwrap_job_timeout_reaps_descendants_and_preserves_output() {
        let Some(bwrap_bin) = probe_bwrap() else {
            return;
        };
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let mgr = ProcManager::new(Some(bwrap_bin));
        let mut params = JobStartParams {
            program: "/bin/sh".into(),
            args: vec!["-c".into(), "echo done".into()],
            cwd: None,
            env: BTreeMap::new(),
            timeout_ms: None,
            read_only: true,
            allow_network: false,
        };
        let normal = mgr.start_job(&root, params.clone()).unwrap();
        let result = read_finished_job(&mgr, &normal.job_id);
        assert_eq!(result.state, "exited");
        assert_eq!(result.reason, None);
        assert_eq!(result.exit_code, Some(0));
        assert_eq!(result.output, "done\n");

        for timeout in [0, MAX_JOB_TIMEOUT_MS + 1] {
            params.timeout_ms = Some(timeout);
            assert!(mgr.start_job(&root, params.clone()).is_err());
        }

        // The child inherits both pipes. If it survives the timeout, neither
        // output pump can finish before the 5s test deadline.
        let limit_ms = 750;
        params.timeout_ms = Some(limit_ms);
        params.args = vec![
            "-c".into(),
            "readlink /proc/self/ns/net; sleep 30 & echo started >&2; wait".into(),
        ];
        let before = Instant::now();
        let started = mgr.start_job(&root, params).unwrap();
        let result = read_finished_job(&mgr, &started.job_id);
        assert!(before.elapsed() >= Duration::from_millis(limit_ms));
        assert_eq!(result.state, "failed");
        assert_eq!(result.reason.as_deref(), Some("timeout"));
        assert_eq!(result.signal, Some(libc::SIGKILL));
        assert!(result.output.contains("started"));
        assert!(result.output.contains("net:["));
        let host_net = fs::read_link("/proc/self/ns/net").unwrap();
        assert!(!result.output.contains(host_net.to_str().unwrap()));
        let late = mgr
            .cancel_job(JobCancelParams {
                job_id: started.job_id.clone(),
            })
            .unwrap();
        assert!(!late.cancelled);
        assert_eq!(read_finished_job(&mgr, &started.job_id), result);
    }

    #[test]
    fn bwrap_exposes_user_toolchains_ro_and_masks_sensitive_blacklist_and_workspace_home_alias() {
        use std::os::unix::fs::PermissionsExt;

        let Some(bwrap_bin) = probe_bwrap() else {
            return;
        };
        let fake_home = tempfile::tempdir().unwrap();
        let home = fs::canonicalize(fake_home.path()).unwrap();
        fs::create_dir_all(home.join(".local/bin")).unwrap();
        let tool = home.join(".local/bin/demo-remote-tool");
        fs::write(
            &tool,
            "#!/bin/sh
echo remote-tool-ok
",
        )
        .unwrap();
        fs::set_permissions(&tool, fs::Permissions::from_mode(0o755)).unwrap();
        fs::create_dir_all(home.join(".ssh")).unwrap();
        fs::write(home.join(".ssh/id_ed25519"), "REMOTE-KEY").unwrap();
        fs::create_dir_all(home.join(".progressive-agent")).unwrap();
        fs::write(home.join(".progressive-agent/token"), "LOCAL-PA").unwrap();
        fs::create_dir_all(home.join(".progressive-agent-server/helper")).unwrap();
        fs::write(
            home.join(".progressive-agent-server/helper/pa-helper"),
            "REMOTE-HELPER",
        )
        .unwrap();
        fs::create_dir_all(home.join(".cargo")).unwrap();
        fs::write(home.join(".cargo/config.toml"), "REMOTE-CARGO-CFG").unwrap();
        fs::write(home.join(".cargo/credentials.toml"), "REMOTE-CARGO-TOKEN").unwrap();
        fs::write(home.join(".netrc"), "REMOTE-NETRC").unwrap();
        let ws = home.join("project");
        fs::create_dir_all(&ws).unwrap();
        fs::write(ws.join("hello.txt"), "hi").unwrap();

        let script = format!(
            r#"
set -e
[ "$HOME" = "/tmp/home" ]
touch "$HOME/writable"
[ "$(demo-remote-tool)" = "remote-tool-ok" ]
[ "$(cat /workspace/hello.txt)" = "hi" ]
if touch "{home}/ro-test" 2>/dev/null; then exit 11; fi
[ -z "$(ls -A "{home}/.ssh")" ]
[ -z "$(ls -A "{home}/.progressive-agent")" ]
[ -z "$(ls -A "{home}/.progressive-agent-server")" ]
[ "$CARGO_HOME" = "{home}/.cargo" ]
[ "$(cat "{home}/.cargo/config.toml")" = "REMOTE-CARGO-CFG" ]
[ ! -s "{home}/.cargo/credentials.toml" ]
[ ! -s "{home}/.netrc" ]
[ -z "$(ls -A "{ws}")" ]
echo REMOTE_OK
"#,
            home = home.display(),
            ws = ws.display(),
        );
        let out = build_bwrap_command_with_host_env(
            BwrapSpec {
                bwrap_bin: &bwrap_bin,
                root_canon: &ws,
                sandbox_cwd: SANDBOX_WORKSPACE,
                program: "/bin/sh",
                args: &["-c".into(), script],
                env: &BTreeMap::new(),
                read_only: true,
                allow_network: false,
            },
            Some(&home),
            Some(std::ffi::OsStr::new("/usr/bin:/bin")),
        )
        .output()
        .unwrap();
        assert!(
            out.status.success(),
            "stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(String::from_utf8_lossy(&out.stdout).contains("REMOTE_OK"));
    }

    #[test]
    fn read_bounded_stream_preserves_head_and_tail_when_overflowing() {
        let head = b"BUILD_START\n";
        let middle = "中".repeat(1200);
        let tail = b"\nERROR: test failed\n";
        let mut payload = Vec::new();
        payload.extend_from_slice(head);
        payload.extend_from_slice(middle.as_bytes());
        payload.extend_from_slice(tail);

        let (exact, truncated_exact) =
            read_bounded_stream(Some(std::io::Cursor::new(&payload)), payload.len());
        assert!(!truncated_exact);
        assert_eq!(exact, payload);

        let (clipped, truncated) = read_bounded_stream(Some(std::io::Cursor::new(&payload)), 512);
        assert!(truncated);
        assert!(clipped.len() <= 512, "len {} > 512", clipped.len());
        let text = String::from_utf8_lossy(&clipped);
        assert!(text.starts_with("BUILD_START\n"));
        assert!(text.contains("bytes omitted"));
        assert!(text.ends_with("\nERROR: test failed\n"));

        // An early invalid non-UTF-8 byte must not wipe the rest of `head`.
        let mut with_bad_byte = b"PRE\xffPOST_HEAD_OK\n".to_vec();
        with_bad_byte.extend_from_slice(&vec![b'x'; 2000]);
        with_bad_byte.extend_from_slice(b"\nTAIL_OK\n");
        let (clipped2, trunc2) =
            read_bounded_stream(Some(std::io::Cursor::new(&with_bad_byte)), 512);
        assert!(trunc2);
        let text2 = String::from_utf8_lossy(&clipped2);
        assert!(text2.contains("POST_HEAD_OK"), "head wiped: {text2}");
        assert!(text2.ends_with("\nTAIL_OK\n"));
    }
}
